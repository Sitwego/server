//! Driver safety case integration tests (real Postgres; see `common`).
//!
//! The invariants: one receipt per submission however often it arrives, one
//! open SOS per driver, nobody reaches a case that is not theirs, and only a
//! person acknowledging stops an urgent case from paging.

mod common;

use api::jobs::safety_retention;
use api::queries::safety::{
    DriverSettingsUpdate, EmergencyNumber, SafetyQueries, Timeline,
};
use api::queries::safety_cases::{
    self as store, CaseFilter, Fix, Receipt, Sealed, Submission,
};
use api::queries::safety_metrics;
use api::safety::AgentAction;
use api::safety::cases::{
    CaseOutcome, CaseStatus, ReportCategory, Severity, TriggerTime,
};
use chrono::{Duration, Utc};
use common::{
    connect, seed_driver, seed_ride_request, seed_rider, seed_vehicle,
};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use uuid::Uuid;

const ADMIN: &str = "3f2b8c1e-5d4a-4f6b-9c7d-2e1a0b9c8d7f";

fn sealed(text: &str) -> Sealed {
    Sealed {
        ciphertext: text.as_bytes().to_vec(),
        nonce: vec![0; 12],
        encrypted_key: vec![1],
    }
}

fn submission(driver: &str, id: Uuid, waited_s: i64) -> Submission<'_> {
    Submission {
        reporter_id: driver,
        submission_id: id,
        trigger: TriggerTime {
            at: (Utc::now() - Duration::seconds(waited_s)).fixed_offset(),
            delayed: waited_s > 120,
        },
        location: None,
        attempts: 1,
    }
}

async fn driver(db: &Database) -> String {
    let id = seed_driver(db).await;
    seed_vehicle(db, &id, "boda").await;
    id
}

async fn sos_with(db: &Database, sub: Submission<'_>) -> Receipt {
    let snapshot = store::driver_snapshot(db, sub.reporter_id, None)
        .await
        .unwrap()
        .unwrap();
    store::submit_sos(db, sub, None, false, &snapshot).await.unwrap()
}

async fn sos(db: &Database, driver: &str) -> Receipt {
    sos_with(db, submission(driver, Uuid::new_v4(), 0)).await
}

async fn report(
    db: &Database,
    driver: &str,
    severity: Severity,
    ride: Option<&str>,
) -> Receipt {
    let snapshot =
        store::driver_snapshot(db, driver, None).await.unwrap().unwrap();
    store::submit_report(
        db,
        submission(driver, Uuid::new_v4(), 0),
        ReportCategory::Harassment,
        severity,
        ride,
        &snapshot,
        Some(sealed("what happened")),
    )
    .await
    .unwrap()
}

async fn kinds(db: &Database, id: &str) -> Vec<String> {
    store::events(db, id).await.unwrap().into_iter().map(|e| e.kind).collect()
}

async fn run(db: &Database, sql: &str, id: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            vec![id.into()],
        ))
        .await
        .unwrap();
}

async fn pages(db: &Database, id: &str) -> bool {
    !store::urgent_unacknowledged(db, Some(id)).await.unwrap().is_empty()
}

#[tokio::test]
async fn an_sos_needs_neither_a_trip_nor_a_position() {
    let db = connect().await;
    let driver = driver(&db).await;
    let r = sos(&db, &driver).await;
    assert!(r.opened && !r.duplicate);
    assert_eq!(r.case.status().unwrap(), CaseStatus::New);
    assert!(r.case.is_critical());
    assert!(r.case.ride_id.is_none());
    assert!(r.case.reference.starts_with("SW-"));
    assert!(store::locations(&db, &r.case.id, 10).await.unwrap().is_empty());
    assert!(pages(&db, &r.case.id).await);
}

#[tokio::test]
async fn the_same_submission_gets_the_same_receipt() {
    let db = connect().await;
    let driver = driver(&db).await;
    let id = Uuid::new_v4();
    let first = sos_with(&db, submission(&driver, id, 0)).await;
    for _ in 0..3 {
        let again = sos_with(&db, submission(&driver, id, 0)).await;
        assert!(again.duplicate && !again.opened);
        assert_eq!(again.case.id, first.case.id);
        assert_eq!(again.case.received_at, first.case.received_at);
    }
    assert_eq!(kinds(&db, &first.case.id).await, ["sos"]);

    // Still the same receipt once the case is closed: a replay from a phone
    // that never saw the reply must not open a second emergency.
    store::resolve(
        &db,
        &first.case.id,
        ADMIN,
        CaseOutcome::DriverSafe,
        sealed("ok"),
        None,
    )
    .await
    .unwrap();
    let replay = sos_with(&db, submission(&driver, id, 9_000)).await;
    assert!(replay.duplicate);
    assert_eq!(replay.case.id, first.case.id);
}

#[tokio::test]
async fn a_burst_of_presses_is_one_case_paged_once() {
    let db = connect().await;
    let driver = driver(&db).await;
    let presses = (0..20).map(|_| {
        let (db, driver) = (db.clone(), driver.clone());
        async move { sos(&db, &driver).await }
    });
    let receipts = futures::future::join_all(presses).await;
    let ids: std::collections::HashSet<_> =
        receipts.iter().map(|r| r.case.id.clone()).collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(receipts.iter().filter(|r| r.opened).count(), 1);

    // And one submission arriving twenty times at once is written once.
    let other = self::driver(&db).await;
    let id = Uuid::new_v4();
    let retries = (0..20).map(|_| {
        let (db, other) = (db.clone(), other.clone());
        async move { sos_with(&db, submission(&other, id, 0)).await }
    });
    let receipts = futures::future::join_all(retries).await;
    assert_eq!(receipts.iter().filter(|r| !r.duplicate).count(), 1);
    assert_eq!(kinds(&db, &receipts[0].case.id).await, ["sos"]);
}

/// A submission id is only ever looked up under the caller's own account.
#[tokio::test]
async fn another_drivers_submission_id_reaches_nothing() {
    let db = connect().await;
    let (a, b) = (driver(&db).await, driver(&db).await);
    let id = Uuid::new_v4();
    let first = sos_with(&db, submission(&a, id, 0)).await;
    let second = sos_with(&db, submission(&b, id, 0)).await;
    assert!(!second.duplicate);
    assert_ne!(first.case.id, second.case.id);
}

#[tokio::test]
async fn a_case_is_invisible_to_everyone_but_its_driver() {
    let db = connect().await;
    let (owner, stranger) = (driver(&db).await, driver(&db).await);
    let id = sos(&db, &owner).await.case.id;
    let fix = Fix {
        lat: -1.28,
        lng: 36.82,
        accuracy_m: None,
        sampled_at: None,
    };
    assert!(store::my_case(&db, &stranger, &id).await.unwrap().is_none());
    assert!(store::my_cases(&db, &stranger).await.unwrap().is_empty());
    assert!(
        store::mark_safe(&db, &stranger, &id, None).await.unwrap().is_none()
    );
    assert!(!store::add_location(&db, &stranger, &id, &fix).await.unwrap());
    let details = store::add_details(
        &db,
        submission(&stranger, Uuid::new_v4(), 0),
        &id,
        sealed("x"),
    )
    .await
    .unwrap();
    assert!(details.is_none());
    assert_eq!(kinds(&db, &id).await, ["sos"], "and leaves no trace");
}

#[tokio::test]
async fn only_drivers_and_only_their_own_trips() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let (mine, other) = (driver(&db).await, driver(&db).await);
    // A rider's token is just as valid; being a driver is checked.
    assert!(store::driver_snapshot(&db, &rider, None).await.unwrap().is_none());

    let ride = seed_ride_request(&db, &rider, &mine, 300, "Inprogress").await;
    assert!(store::driver_ride(&db, &mine, &ride).await.unwrap().is_some());
    assert!(store::driver_ride(&db, &other, &ride).await.unwrap().is_none());
    assert!(store::driver_ride(&db, &rider, &ride).await.unwrap().is_none());
    assert_eq!(
        store::current_ride(&db, &mine).await.unwrap().unwrap().ride_id,
        ride
    );
    assert!(store::current_ride(&db, &other).await.unwrap().is_none());

    // Cancelled trips are reportable: they never reach earnings history.
    let gone = seed_ride_request(&db, &rider, &mine, 300, "Canceled").await;
    let trips = store::recent_trips(&db, &mine, 30).await.unwrap();
    assert!(trips.iter().any(|t| t.ride_id == gone));
    assert!(store::recent_trips(&db, &other, 30).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_stuck_trip_is_not_the_current_one() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let d = driver(&db).await;
    let ride = seed_ride_request(&db, &rider, &d, 300, "Inprogress").await;
    run(
        &db,
        "UPDATE ride_requests SET updated_at = NOW() - INTERVAL '2 days' \
         WHERE id = $1",
        &ride,
    )
    .await;
    assert!(store::current_ride(&db, &d).await.unwrap().is_none());
}

#[tokio::test]
async fn a_snapshot_has_names_and_places_but_no_numbers_or_coordinates() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let d = driver(&db).await;
    let ride_id = seed_ride_request(&db, &rider, &d, 300, "Inprogress").await;
    let ride = store::driver_ride(&db, &d, &ride_id).await.unwrap();
    let snapshot =
        store::driver_snapshot(&db, &d, ride.as_ref()).await.unwrap().unwrap();
    let json = serde_json::to_value(&snapshot).unwrap();
    assert!(snapshot.plate.is_some());
    assert_eq!(snapshot.ride_status.as_deref(), Some("Inprogress"));
    // The whole list, so adding a field means deciding about it here.
    let keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "driver_name",
            "dropoff",
            "pickup",
            "plate",
            "ride_status",
            "rider_name",
            "vehicle",
            "vehicle_type"
        ]
    );
}

#[tokio::test]
async fn im_safe_keeps_paging_until_a_person_acknowledges() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos(&db, &d).await.case.id;
    let case = store::mark_safe(&db, &d, &id, None).await.unwrap().unwrap();
    assert!(case.driver_safe_at.is_some());
    assert_eq!(case.status().unwrap(), CaseStatus::New, "never closes it");
    let urgent = store::urgent_unacknowledged(&db, Some(&id)).await.unwrap();
    assert!(urgent[0].driver_says_safe);

    store::ack(&db, &id, ADMIN, Some("Amina")).await.unwrap();
    assert!(!pages(&db, &id).await);

    // Pressed again after "I'm safe": a new round, with nobody assigned.
    let again = sos(&db, &d).await;
    assert!(again.opened);
    assert_eq!(again.case.id, id);
    assert_eq!(again.case.reopen_count, 1);
    assert!(again.case.assigned_admin.is_none());
    assert!(again.case.driver_safe_at.is_none());
    assert!(pages(&db, &id).await);
}

#[tokio::test]
async fn pressing_again_while_someone_is_on_it_only_records() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos(&db, &d).await.case.id;
    store::ack(&db, &id, ADMIN, None).await.unwrap();
    let again = sos(&db, &d).await;
    assert!(!again.opened && !again.duplicate);
    assert_eq!(again.case.status().unwrap(), CaseStatus::Acknowledged);
    assert!(!pages(&db, &id).await);
    assert_eq!(kinds(&db, &id).await, ["sos", "ack", "sos"]);
}

#[tokio::test]
async fn presses_past_the_limit_get_a_receipt_and_add_nothing() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos(&db, &d).await.case.id;
    run(
        &db,
        "INSERT INTO safety_submissions \
            (reporter_id, submission_id, case_id, kind, triggered_at) \
         SELECT reporter_id, gen_random_uuid(), id, 'sos', NOW() \
         FROM safety_cases, generate_series(1, 100) WHERE id = $1",
        &id,
    )
    .await;
    let r = sos(&db, &d).await;
    assert!(r.duplicate);
    assert_eq!(r.case.id, id);
    assert_eq!(kinds(&db, &id).await, ["sos"]);
}

#[tokio::test]
async fn a_case_goes_from_intake_to_resolution() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos(&db, &d).await.case.id;

    // Handing it to someone is not them taking it.
    let row = store::assign(&db, &id, ADMIN, "other-admin", Some("Otieno"))
        .await
        .unwrap();
    assert_eq!(row.status().unwrap(), CaseStatus::New);
    assert!(pages(&db, &id).await);

    let (from, row) =
        store::ack(&db, &id, "other-admin", Some("Otieno")).await.unwrap();
    assert_eq!(from, CaseStatus::New);
    assert_eq!(row.assigned_admin.as_deref(), Some("other-admin"));

    store::investigate(&db, &id, "other-admin").await.unwrap();
    store::note(&db, &id, "other-admin", sealed("called")).await.unwrap();
    let (_, row) = store::action(
        &db,
        &id,
        "other-admin",
        AgentAction::CalledPolice,
        Some("OB/12/2026"),
    )
    .await
    .unwrap();
    assert_eq!(row.police_reference.as_deref(), Some("OB/12/2026"));
    assert_eq!(row.status().unwrap(), CaseStatus::Investigating);

    let row = store::resolve(
        &db,
        &id,
        "other-admin",
        CaseOutcome::PoliceInvolved,
        sealed("handed over"),
        None,
    )
    .await
    .unwrap();
    assert_eq!(row.status().unwrap(), CaseStatus::Resolved);
    assert!(row.resolved_at.is_some());

    // Closed means closed, until it is re-opened.
    for err in [
        store::ack(&db, &id, ADMIN, None).await.err(),
        store::investigate(&db, &id, ADMIN).await.err(),
        store::assign(&db, &id, ADMIN, "x", None).await.err(),
        store::escalate(&db, &id, ADMIN, "why").await.err(),
    ] {
        assert!(matches!(err, Some(AppError::Conflict(_))), "{err:?}");
    }
    let row = store::reopen(&db, &id, ADMIN).await.unwrap();
    assert_eq!(row.status().unwrap(), CaseStatus::New);
    assert_eq!(row.reopen_count, 1);
    assert!(row.outcome.is_none() && row.acknowledged_at.is_none());
    assert!(pages(&db, &id).await);

    assert_eq!(
        kinds(&db, &id).await,
        [
            "sos",
            "assigned",
            "ack",
            "investigating",
            "note",
            "action",
            "resolved",
            "reopened"
        ]
    );
    // The timeline carries no free text.
    for e in store::events(&db, &id).await.unwrap() {
        let data = e.data.unwrap_or_default().to_string();
        assert!(!data.contains("called") || e.kind == "action", "{data}");
        assert!(!data.contains("handed over"));
    }
    let purposes: Vec<_> = store::statements(&db, &id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.purpose)
        .collect();
    assert_eq!(purposes, ["note", "resolution"]);
}

#[tokio::test]
async fn escalation_never_moves_the_status() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = report(&db, &d, Severity::High, None).await.case.id;
    store::ack(&db, &id, ADMIN, None).await.unwrap();
    for level in [1, 2, 3, 3] {
        let row =
            store::escalate(&db, &id, ADMIN, "needs a manager").await.unwrap();
        assert_eq!(row.escalation_level, level);
        assert_eq!(row.status().unwrap(), CaseStatus::Acknowledged);
    }
    assert!(matches!(
        store::escalate(&db, &id, ADMIN, "  ").await,
        Err(AppError::ValidationError(_))
    ));
    // The clock never lowers it, and records each step once.
    assert!(!store::escalate_to(&db, &id, 2, "late").await.unwrap());
}

#[tokio::test]
async fn an_unacknowledged_report_is_overdue_once() {
    let db = connect().await;
    let d = driver(&db).await;
    let high = report(&db, &d, Severity::High, None).await.case.id;
    let standard = report(&db, &d, Severity::Standard, None).await.case.id;
    let overdue = async || {
        let ids: Vec<_> = store::overdue(&db, 3600, 86_400)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        (ids.contains(&high), ids.contains(&standard))
    };
    assert_eq!(overdue().await, (false, false));
    for id in [&high, &standard] {
        run(
            &db,
            "UPDATE safety_cases SET opened_at = NOW() - INTERVAL '2 hours' \
             WHERE id = $1",
            id,
        )
        .await;
    }
    assert_eq!(overdue().await, (true, false));
    assert!(store::escalate_to(&db, &high, 1, "late").await.unwrap());
    assert!(!store::escalate_to(&db, &high, 1, "late").await.unwrap());
    assert_eq!(overdue().await, (false, false));
    assert!(!pages(&db, &high).await, "not an emergency");
}

#[tokio::test]
async fn an_urgent_report_pages_like_an_sos() {
    let db = connect().await;
    let d = driver(&db).await;
    let r = report(&db, &d, Severity::Critical, None).await;
    assert!(r.opened);
    assert!(pages(&db, &r.case.id).await);
    // It does not stop the driver from sending an SOS as well.
    assert_ne!(sos(&db, &d).await.case.id, r.case.id);
}

#[tokio::test]
async fn a_late_sos_says_how_late() {
    let db = connect().await;
    let d = driver(&db).await;
    let r = sos_with(&db, submission(&d, Uuid::new_v4(), 5400)).await;
    assert!(r.case.delayed);
    assert!((5390..5410).contains(&r.case.waited_s()));
    let urgent =
        store::urgent_unacknowledged(&db, Some(&r.case.id)).await.unwrap();
    assert!((5390..5410).contains(&urgent[0].waited_s));
    assert!(urgent[0].open_for_s < 60, "the ladder starts at receipt");
}

async fn urgent(db: &Database, id: &str) -> store::UrgentCase {
    store::urgent_unacknowledged(db, Some(id)).await.unwrap().remove(0)
}

const THREE_HOURS: i64 = 3 * 3600;

async fn age(db: &Database, id: &str) {
    run(
        db,
        "UPDATE safety_cases SET opened_at = NOW() - INTERVAL '1 hour' \
         WHERE id = $1",
        id,
    )
    .await;
}

#[tokio::test]
async fn a_press_now_is_live_even_on_a_case_that_came_in_hours_late() {
    let db = connect().await;
    let d = driver(&db).await;
    let late = sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS)).await;
    let id = late.case.id;
    assert!(urgent(&db, &id).await.waited_s > 7200);
    age(&db, &id).await;

    // As late as the first one: nothing new.
    let same =
        sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS + 60)).await;
    assert!(!same.opened);

    let now = sos(&db, &d).await;
    assert!(now.opened, "pages at once");
    assert_eq!(now.case.id, id);
    let u = urgent(&db, &id).await;
    assert!(u.waited_s < 60, "paged as live");
    assert!(u.open_for_s < 60, "one tier at a time, from now");
    assert_eq!(u.reopen_count, 0);

    age(&db, &id).await;
    assert!(!sos(&db, &d).await.opened, "once is enough");
    assert!(urgent(&db, &id).await.open_for_s > 60);

    // An older press arriving later does not make it late again.
    sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS)).await;
    assert!(urgent(&db, &id).await.waited_s < 60);
}

#[tokio::test]
async fn a_late_case_pages_after_safe_and_a_new_press() {
    let db = connect().await;
    let d = driver(&db).await;
    let r = sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS)).await;
    store::mark_safe(&db, &d, &r.case.id, None).await.unwrap();
    assert!(sos(&db, &d).await.opened);
    assert!(urgent(&db, &r.case.id).await.waited_s < 60);
}

#[tokio::test]
async fn a_live_press_keeps_the_ladder_of_a_case_already_paging() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos_with(&db, submission(&d, Uuid::new_v4(), 3600)).await.case.id;
    run(
        &db,
        "INSERT INTO safety_case_events (case_id, actor_type, kind, data) \
         VALUES ($1, 'system', 'paged', '{\"tier\": 1, \"round\": 0}')",
        &id,
    )
    .await;
    age(&db, &id).await;
    assert!(sos(&db, &d).await.opened);
    let u = urgent(&db, &id).await;
    assert!(u.waited_s < 60);
    assert!(u.open_for_s > 60, "tiers already rung are not stood down");
}

#[tokio::test]
async fn a_live_press_on_an_acknowledged_late_case_only_records() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS))
        .await
        .case
        .id;
    store::ack(&db, &id, ADMIN, None).await.unwrap();
    assert!(!sos(&db, &d).await.opened);
    assert!(!pages(&db, &id).await);
}

#[tokio::test]
async fn a_live_press_counts_even_past_the_press_limit() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS))
        .await
        .case
        .id;
    run(
        &db,
        "INSERT INTO safety_submissions (reporter_id, submission_id, \
            case_id, kind, triggered_at) \
         SELECT reporter_id, gen_random_uuid(), id, 'sos', \
            NOW() - INTERVAL '3 hours' \
         FROM safety_cases, generate_series(1, 100) WHERE id = $1",
        &id,
    )
    .await;
    assert!(sos(&db, &d).await.opened);
    assert!(sos(&db, &d).await.duplicate);
}

#[tokio::test]
async fn details_do_not_make_a_late_report_live() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos_with(&db, submission(&d, Uuid::new_v4(), THREE_HOURS))
        .await
        .case
        .id;
    let sub = submission(&d, Uuid::new_v4(), 0);
    store::add_details(&db, sub, &id, sealed("x")).await.unwrap();
    assert!(urgent(&db, &id).await.waited_s > 7200);
}

#[tokio::test]
async fn a_safe_that_answers_an_older_press_is_ignored() {
    let db = connect().await;
    let d = driver(&db).await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let id = sos_with(&db, submission(&d, first, 0)).await.case.id;
    sos_with(&db, submission(&d, second, 0)).await;
    let safe = async |answers| {
        store::mark_safe(&db, &d, &id, answers)
            .await
            .unwrap()
            .unwrap()
            .driver_safe_at
    };
    assert!(safe(Some(first)).await.is_none());
    assert!(!kinds(&db, &id).await.contains(&"driver_safe".to_string()));

    // An old press that arrived after the newest is not a newer press.
    sos_with(&db, submission(&d, Uuid::new_v4(), 3600)).await;
    assert!(safe(Some(second)).await.is_some());

    // Once a newer SOS has cleared it, it stays cleared.
    let third = Uuid::new_v4();
    sos_with(&db, submission(&d, third, 0)).await;
    assert!(safe(Some(second)).await.is_none());
    assert!(safe(Some(third)).await.is_some());
}

#[tokio::test]
async fn a_slow_request_does_not_make_an_earlier_press_look_newer() {
    let db = connect().await;
    let d = driver(&db).await;
    // The first press's time carries the delay of its request, so it reads
    // as later than the second's.
    let id = sos(&db, &d).await.case.id;
    let second = Uuid::new_v4();
    sos_with(&db, submission(&d, second, 5)).await;
    let case = store::mark_safe(&db, &d, &id, Some(second)).await.unwrap();
    assert!(case.unwrap().driver_safe_at.is_some());
}

#[tokio::test]
async fn a_case_that_was_never_late_is_not_paged_again_by_a_press() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos_with(&db, submission(&d, Uuid::new_v4(), 100)).await.case.id;
    age(&db, &id).await;
    assert!(!sos(&db, &d).await.opened);
    assert!(urgent(&db, &id).await.open_for_s > 60);
}

#[tokio::test]
async fn a_safe_with_no_id_or_an_unknown_one_is_taken() {
    let db = connect().await;
    for answers in [None, Some(Uuid::new_v4())] {
        let d = driver(&db).await;
        let id = sos(&db, &d).await.case.id;
        sos(&db, &d).await;
        let case = store::mark_safe(&db, &d, &id, answers).await.unwrap();
        assert!(case.unwrap().driver_safe_at.is_some());
    }
}

#[tokio::test]
async fn details_reach_a_closed_case_and_bring_it_back_for_review() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = report(&db, &d, Severity::Standard, None).await.case.id;
    store::resolve(
        &db,
        &id,
        ADMIN,
        CaseOutcome::NoAction,
        sealed("nothing to add"),
        None,
    )
    .await
    .unwrap();
    let live = async || {
        store::list(
            &db,
            &CaseFilter {
                live: true,
                limit: 500,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.case.id == id)
    };
    assert!(live().await.is_none());

    let sub = Uuid::new_v4();
    for expect_duplicate in [false, true] {
        let r = store::add_details(
            &db,
            submission(&d, sub, 0),
            &id,
            sealed("one more thing"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r.duplicate, expect_duplicate);
        assert_eq!(r.case.status().unwrap(), CaseStatus::Resolved);
    }
    assert!(live().await.unwrap().has_new_details);
    assert_eq!(store::statements(&db, &id).await.unwrap().len(), 3);
}

#[tokio::test]
async fn a_fix_of_unknown_age_never_looks_current() {
    let db = connect().await;
    let d = driver(&db).await;
    let old = (Utc::now() - Duration::hours(3)).fixed_offset();
    let fix = |sampled_at| Fix {
        lat: -1.28,
        lng: 36.82,
        accuracy_m: Some(9.0),
        sampled_at,
    };
    let mut sub = submission(&d, Uuid::new_v4(), 0);
    sub.location = Some(fix(Some(old)));
    let id = sos_with(&db, sub).await.case.id;
    let rows = store::locations(&db, &id, 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!((rows[0].sampled_at.unwrap() - old).num_seconds().abs() < 1);
    assert!((rows[0].received_at - old).num_minutes() > 170);

    store::add_location(&db, &d, &id, &fix(None)).await.unwrap();
    let rows = store::locations(&db, &id, 10).await.unwrap();
    assert!(rows[0].sampled_at.is_none());

    // Positions stop with the case.
    store::resolve(
        &db,
        &id,
        ADMIN,
        CaseOutcome::DriverSafe,
        sealed("ok"),
        None,
    )
    .await
    .unwrap();
    assert!(store::add_location(&db, &d, &id, &fix(None)).await.unwrap());
    assert_eq!(store::locations(&db, &id, 10).await.unwrap().len(), 2);
}

#[tokio::test]
async fn an_old_sos_cannot_re_open_beside_a_newer_one() {
    let db = connect().await;
    let d = driver(&db).await;
    let old = sos(&db, &d).await.case.id;
    store::resolve(
        &db,
        &old,
        ADMIN,
        CaseOutcome::DriverSafe,
        sealed("ok"),
        None,
    )
    .await
    .unwrap();
    let new = sos(&db, &d).await.case;
    assert_ne!(new.id, old);
    match store::reopen(&db, &old, ADMIN).await {
        Err(AppError::Conflict(msg)) => assert!(msg.contains(&new.reference)),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn paging_history_and_stalls_work_on_the_case_timeline() {
    let db = connect().await;
    let d = driver(&db).await;
    let id = sos(&db, &d).await.case.id;
    let t = Timeline::DriverCase;
    db.insert_system_event(
        t,
        &id,
        "paged",
        serde_json::json!({ "tier": 1, "round": 0, "recipients": [] }),
    )
    .await
    .unwrap();
    let page = db
        .unchecked_pages(t, 600)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.incident_id == id)
        .unwrap();
    let outcome = serde_json::json!({
        "page_event_id": page.event_id, "tier": 1, "round": 0,
    });
    assert!(db.record_page_outcome(t, &page, false, outcome).await.unwrap());
    let history = db.tier_history(t, &id, 0).await.unwrap();
    assert!(history[0].unreached);
    // The rider's timeline knows nothing of it.
    assert!(
        db.tier_history(Timeline::RiderIncident, &id, 0)
            .await
            .unwrap()
            .is_empty()
    );

    store::ack(&db, &id, ADMIN, None).await.unwrap();
    run(
        &db,
        "UPDATE safety_case_events \
         SET created_at = created_at - INTERVAL '20 minutes' \
         WHERE case_id = $1",
        &id,
    )
    .await;
    let stalled = store::stalled(&db, 600).await.unwrap();
    assert!(stalled.iter().any(|s| s.id == id && s.reminders == 0));
    store::note(&db, &id, ADMIN, sealed("on it")).await.unwrap();
    let stalled = store::stalled(&db, 600).await.unwrap();
    assert!(stalled.iter().all(|s| s.id != id));
}

#[tokio::test]
async fn retention_spares_open_and_held_cases() {
    let db = connect().await;
    let d = driver(&db).await;
    let make = async || {
        let mut sub = submission(&d, Uuid::new_v4(), 0);
        sub.location = Some(Fix {
            lat: -1.28,
            lng: 36.82,
            accuracy_m: None,
            sampled_at: None,
        });
        let id = sos_with(&db, sub).await.case.id;
        store::resolve(
            &db,
            &id,
            ADMIN,
            CaseOutcome::Other,
            sealed("done"),
            None,
        )
        .await
        .unwrap();
        id
    };
    let age = async |id: &str, days: &str| {
        run(
            &db,
            &format!(
                "UPDATE safety_cases \
                 SET resolved_at = NOW() - INTERVAL '{days} days' WHERE id = $1"
            ),
            id,
        )
        .await;
    };
    let (recent, old, ancient, held) =
        (make().await, make().await, make().await, make().await);
    let open = sos(&db, &d).await.case.id;
    age(&old, "91").await;
    age(&ancient, "731").await;
    age(&held, "900").await;
    store::set_hold(&db, &held, ADMIN, true).await.unwrap();

    safety_retention::run_once(&db, 90, 730).await.unwrap();

    let fixes =
        async |id: &str| store::locations(&db, id, 10).await.unwrap().len();
    let there = async |id: &str| store::get(&db, id).await.unwrap().is_some();
    assert!(there(&recent).await && fixes(&recent).await == 1);
    assert!(there(&old).await && fixes(&old).await == 0);
    assert!(!there(&ancient).await);
    assert!(there(&held).await && fixes(&held).await == 1);
    assert!(there(&open).await);
}

#[tokio::test]
async fn driver_settings_validate_and_track_number_checks() {
    let db = connect().await;
    let set = async |u: DriverSettingsUpdate| {
        db.update_driver_settings(u, ADMIN).await
    };
    let before = db.safety_config().await.unwrap();

    let hours = serde_json::from_value(
        serde_json::json!({ "mon": [["22:00", "06:00"]] }),
    )
    .unwrap();
    assert!(matches!(
        set(DriverSettingsUpdate {
            staffed_hours: Some(hours),
            ..Default::default()
        })
        .await,
        Err(AppError::ValidationError(_))
    ));
    for bad in [
        DriverSettingsUpdate {
            emergency_numbers: Some(vec![]),
            ..Default::default()
        },
        DriverSettingsUpdate {
            emergency_numbers: Some(vec![EmergencyNumber {
                label: "Police".into(),
                number: "nine".into(),
            }]),
            ..Default::default()
        },
        DriverSettingsUpdate {
            location_retention_days: Some(0),
            ..Default::default()
        },
    ] {
        assert!(matches!(set(bad).await, Err(AppError::ValidationError(_))));
    }

    // Verified, then changed: a number nobody has rung is not verified.
    let numbers = |n: &str| {
        Some(vec![EmergencyNumber {
            label: "Police".into(),
            number: n.into(),
        }])
    };
    let row = set(DriverSettingsUpdate {
        emergency_numbers: numbers("999"),
        numbers_verified: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(row.numbers_verified_at.is_some());
    let row = set(DriverSettingsUpdate {
        page_out_of_hours: Some(true),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(row.numbers_verified_at.is_some(), "unrelated change");
    let row = set(DriverSettingsUpdate {
        emergency_numbers: numbers("112"),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(row.numbers_verified_at.is_none());
    assert_eq!(row.emergency_numbers()[0].number, "112");
    // The rider's settings are untouched by any of it.
    assert_eq!(row.enabled, before.enabled);
    assert_eq!(row.emergency_number, before.emergency_number);
}

#[tokio::test]
async fn metrics_keep_off_trip_cases_out_of_the_rate() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let from = Utc::now().fixed_offset();
    let before = safety_metrics::metrics(&db, from, from + Duration::hours(1))
        .await
        .unwrap();

    let d = driver(&db).await;
    let ride = seed_ride_request(&db, &rider, &d, 300, "Completed").await;
    report(&db, &d, Severity::High, Some(&ride)).await;
    let off = sos(&db, &d).await.case.id;
    store::ack(&db, &off, ADMIN, None).await.unwrap();

    let m = safety_metrics::metrics(&db, from, from + Duration::hours(1))
        .await
        .unwrap();
    // Other tests run beside this one, so only growth is certain.
    assert!(m.cases.trip_linked > before.cases.trip_linked);
    assert!(m.cases.off_trip > before.cases.off_trip);
    assert_eq!(m.cases.received, m.cases.trip_linked + m.cases.off_trip);
    assert!(m.cases.critical_ack_s_median.is_some());
    match m.trip_linked_per_1000_started_trips {
        None => assert_eq!(m.started_trips, 0),
        Some(rate) => {
            let expect =
                m.cases.trip_linked as f64 * 1000.0 / m.started_trips as f64;
            assert!((rate - expect).abs() < 1e-9);
        }
    }
}
