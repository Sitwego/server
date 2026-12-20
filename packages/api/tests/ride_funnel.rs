//! Ride funnel: searches, booking attempts and their milestones, and the
//! report built from them. Needs a migrated Postgres (`TEST_DATABASE_URL`).
//!
//! Every test uses its own rider and filters the report to that rider, so
//! tests can share one database.

mod common;

use api::api::ride_request::DispatchApiManager;
use api::online_time::{local_date, local_midnight};
use api::queries::ride::RideQueries;
use api::queries::ride_funnel::{RideFunnelQueries, SearchRecorded};
use api::ride_funnel::report::{FunnelQuery, FunnelReport, funnel_report};
use api::ride_funnel::{AttemptEnd, PickupArea, SearchOutcome};
use api::types::RideId;
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
use common::{connect, seed_driver, seed_ride, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement, Value};
use utils::gen_strings::ulid_string;

const LUSIGETI: PickupArea = PickupArea {
    lat: -1.28,
    lon: 36.6,
};

fn new_search_id() -> String {
    format!("srch-{}", ulid_string())
}

async fn report(
    db: &Database,
    rider: &str,
    from: NaiveDate,
    to: NaiveDate,
    as_of: Option<DateTime<Utc>>,
) -> FunnelReport {
    funnel_report(
        db,
        &FunnelQuery {
            from: Some(from),
            to: Some(to),
            rider_id: Some(rider.to_owned()),
            as_of,
        },
        Utc::now(),
    )
    .await
    .expect("funnel report")
}

async fn today_report(db: &Database, rider: &str) -> FunnelReport {
    let today = local_date(Utc::now());
    report(db, rider, today, today, None).await
}

/// A search that returned `options` priced categories.
async fn searched(db: &Database, rider: &str, options: i32) -> String {
    let id = new_search_id();
    assert_eq!(
        db.record_search(&id, rider).await.unwrap(),
        SearchRecorded::New
    );
    db.finish_search(
        &id,
        rider,
        SearchOutcome::of_estimates(options as usize),
        Some(options),
        (options == 0).then_some(LUSIGETI),
    )
    .await
    .unwrap();
    id
}

/// A ride id with an open offer to `driver`, as dispatch leaves it.
async fn offered(db: &Database, rider: &str, driver: &str) -> String {
    seed_ride_request(db, rider, driver, 500, "New").await
}

async fn book(db: &Database, ride_id: &str, rider: &str, search: Option<&str>) {
    db.record_booking_attempt(ride_id, rider, search, Some("Swift"))
        .await
        .expect("record booking attempt");
}

/// Retries a serialization failure (40001). Accept and cancel run
/// SERIALIZABLE and upsert `driver_stats`; with these tests running in
/// parallel that upsert conflicts across unrelated drivers, which also makes
/// `driver_acceptance_cancellation` flaky on the base commit. These tests are
/// about the funnel, not that race, so they retry like a client would.
async fn retry_40001<T, F, Fut>(what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = utils::Result<T>>,
{
    for _ in 0..20 {
        match f().await {
            Ok(v) => return v,
            Err(e) if format!("{e:?}").contains("40001") => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await
            }
            Err(e) => panic!("{what}: {e:?}"),
        }
    }
    panic!("{what}: still conflicting after 20 tries")
}

async fn accept(db: &Database, ride_id: &str, driver: &str) -> bool {
    let id = RideId(ride_id.to_owned());
    retry_40001("accept", || db.accept_ride_request(&id, driver)).await
}

async fn cancel(db: &Database, ride_id: &str, reason: &str, by: &str) -> bool {
    let id = RideId(ride_id.to_owned());
    retry_40001("cancel", || db.cancel_ride_request(&id, reason, None, by))
        .await
}

/// Accepted -> picked up -> completed, the way the ride routes do it.
async fn complete(db: &Database, ride_id: &str, rider: &str, driver: &str) {
    exec(
        db,
        "UPDATE ride_requests SET request_status = 'Inprogress' WHERE id = $1",
        vec![ride_id.into()],
    )
    .await;
    seed_ride(db, ride_id, rider, driver, 500, "Inprogress").await;
    assert!(
        db.complete_ride(&RideId(ride_id.to_owned()), driver)
            .await
            .expect("complete")
    );
}

async fn exec(db: &Database, sql: &str, values: Vec<Value>) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect(sql);
}

async fn attempt_row(
    db: &Database,
    ride_id: &str,
) -> (Option<String>, bool, Option<String>, Option<String>) {
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT search_id, accepted_at IS NOT NULL AS accepted, \
                    end_state, cancelled_by \
             FROM ride_booking_attempts WHERE ride_id = $1 \
             ORDER BY requested_at DESC, id DESC LIMIT 1",
            vec![ride_id.into()],
        ))
        .await
        .unwrap()
        .expect("attempt row");
    (
        row.try_get("", "search_id").unwrap(),
        row.try_get("", "accepted").unwrap(),
        row.try_get("", "end_state").unwrap(),
        row.try_get("", "cancelled_by").unwrap(),
    )
}

#[tokio::test]
async fn the_normal_flow_reaches_every_stage() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;

    let search = searched(&db, &rider, 3).await;
    let ride = offered(&db, &rider, &driver).await;
    book(&db, &ride, &rider, Some(&search)).await;
    assert!(accept(&db, &ride, &driver).await);
    complete(&db, &ride, &rider, &driver).await;

    let r = today_report(&db, &rider).await;
    assert_eq!(
        (
            r.stages.searched,
            r.stages.requested,
            r.stages.accepted,
            r.stages.completed
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(r.rates.overall, Some(100.0));
    assert_eq!(r.booking_attempts.total, 1);
    assert_eq!(r.booking_attempts.completed, 1);
    assert_eq!(r.timezone, "Africa/Nairobi");
}

#[tokio::test]
async fn concurrent_retries_count_one_search() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let id = new_search_id();

    let calls = (0..24).map(|_| {
        let db = db.clone();
        let (id, rider) = (id.clone(), rider.clone());
        tokio::spawn(async move { db.record_search(&id, &rider).await })
    });
    let results: Vec<SearchRecorded> = futures::future::join_all(calls)
        .await
        .into_iter()
        .map(|r| r.unwrap().unwrap())
        .collect();

    let new = results.iter().filter(|r| **r == SearchRecorded::New).count();
    assert_eq!(new, 1, "exactly one call counts the search");
    assert!(
        results
            .iter()
            .all(|r| matches!(r, SearchRecorded::New | SearchRecorded::Repeat))
    );

    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT calls FROM ride_searches WHERE id = $1",
            vec![id.clone().into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get::<i32>("", "calls").unwrap(), 24);
    assert_eq!(today_report(&db, &rider).await.stages.searched, 1);
}

#[tokio::test]
async fn a_resend_while_the_search_runs_is_refused_before_it_is_recorded() {
    // send_ride_request records the attempt only after registration, and a
    // second registration of a running ride id is refused (409).
    let manager = DispatchApiManager::new();
    let _rx = manager
        .register_ride_request("ride-x".into(), "rider-x".into())
        .unwrap();
    assert!(
        manager
            .register_ride_request("ride-x".into(), "rider-x".into())
            .is_err()
    );
}

#[tokio::test]
async fn one_search_covers_every_vehicle_category() {
    // One estimate prices Cab, Tuk Tuk and Boda together; the app shows them
    // all from one response. Re-renders resend the same search id.
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let search = searched(&db, &rider, 3).await;
    for _ in 0..3 {
        assert_eq!(
            db.record_search(&search, &rider).await.unwrap(),
            SearchRecorded::Repeat
        );
    }
    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.searched, 1);
    assert_eq!(r.searches_without_request.options_returned, 1);
}

#[tokio::test]
async fn no_availability_is_a_search_and_only_ranks_up() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let empty = searched(&db, &rider, 0).await;

    // A later failure does not hide that the search worked.
    db.finish_search(&empty, &rider, SearchOutcome::Error, None, None)
        .await
        .unwrap();

    // A failed search whose retry found options counts as options.
    let retried = new_search_id();
    db.record_search(&retried, &rider).await.unwrap();
    db.finish_search(&retried, &rider, SearchOutcome::Error, None, None)
        .await
        .unwrap();
    db.record_search(&retried, &rider).await.unwrap();
    db.finish_search(
        &retried,
        &rider,
        SearchOutcome::OptionsReturned,
        Some(2),
        None,
    )
    .await
    .unwrap();

    // Counted at the first call; never reported back (handler died).
    let lost = new_search_id();
    db.record_search(&lost, &rider).await.unwrap();

    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.searched, 3);
    assert_eq!(r.searches_without_request.no_availability, 1);
    assert_eq!(r.searches_without_request.options_returned, 1);
    assert_eq!(r.searches_without_request.error_or_unknown, 1);
    assert_eq!(r.rates.search_to_request, Some(0.0));
    assert_eq!(r.rates.request_to_acceptance, None);
}

#[tokio::test]
async fn a_fresh_search_for_the_same_route_counts_again() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    searched(&db, &rider, 2).await;
    searched(&db, &rider, 2).await;
    assert_eq!(today_report(&db, &rider).await.stages.searched, 2);
}

#[tokio::test]
async fn several_bookings_count_their_search_once_per_stage() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let search = searched(&db, &rider, 3).await;
    let ride = offered(&db, &rider, &driver).await;

    // First attempt: no driver. The rider resends under the same ride id.
    book(&db, &ride, &rider, Some(&search)).await;
    db.end_attempt_unaccepted(
        &ride,
        AttemptEnd::NoAcceptance,
        Some("no_drivers"),
        None,
    )
    .await
    .unwrap();
    // Second attempt: the rider cancels the search.
    book(&db, &ride, &rider, Some(&search)).await;
    db.end_attempt_unaccepted(
        &ride,
        AttemptEnd::CancelledBeforeAcceptance,
        Some("rider_cancelled_search"),
        Some("customer"),
    )
    .await
    .unwrap();
    // Third attempt: accepted and completed.
    exec(
        &db,
        "UPDATE ride_requests SET request_status = 'New' WHERE id = $1",
        vec![ride.clone().into()],
    )
    .await;
    book(&db, &ride, &rider, Some(&search)).await;
    assert!(accept(&db, &ride, &driver).await);
    complete(&db, &ride, &rider, &driver).await;

    let r = today_report(&db, &rider).await;
    assert_eq!(
        (
            r.stages.searched,
            r.stages.requested,
            r.stages.accepted,
            r.stages.completed
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(r.requests_without_completion.total(), 0);

    let a = &r.booking_attempts;
    assert_eq!(a.not_completed.unit, "booking_attempts");
    assert_eq!(a.total, 3);
    assert_eq!(a.completed, 1);
    assert_eq!(a.not_completed.dispatch_ended_without_acceptance, 1);
    assert_eq!(a.not_completed.cancelled_before_acceptance.customer, 1);
    assert!(
        a.end_details
            .iter()
            .any(|d| d.detail == "no_drivers" && d.attempts == 1)
    );
}

#[tokio::test]
async fn a_cancel_after_acceptance_keeps_the_acceptance() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let search = searched(&db, &rider, 1).await;
    let ride = offered(&db, &rider, &driver).await;
    book(&db, &ride, &rider, Some(&search)).await;
    assert!(accept(&db, &ride, &driver).await);

    assert!(cancel(&db, &ride, "car broke down", "driver").await);
    // Dispatch has since ended; its fill-in must not overwrite the cancel.
    db.end_attempt_unaccepted(
        &ride,
        AttemptEnd::CancelledBeforeAcceptance,
        None,
        None,
    )
    .await
    .unwrap();

    let (_, accepted, end, by) = attempt_row(&db, &ride).await;
    assert!(accepted);
    assert_eq!(end.as_deref(), Some("cancelled_after_acceptance"));
    assert_eq!(by.as_deref(), Some("driver"));

    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.accepted, 1);
    assert_eq!(r.stages.completed, 0);
    assert_eq!(r.rates.acceptance_to_completion, Some(0.0));
    let after = &r.requests_without_completion.cancelled_after_acceptance;
    assert_eq!((after.total, after.driver), (1, 1));
    assert!(
        r.booking_attempts
            .end_details
            .iter()
            .any(|d| d.detail == "car broke down")
    );
}

#[tokio::test]
async fn a_cancel_before_acceptance_names_who_cancelled() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let search = searched(&db, &rider, 1).await;
    let ride = offered(&db, &rider, &driver).await;
    book(&db, &ride, &rider, Some(&search)).await;

    assert!(cancel(&db, &ride, "changed mind", "customer").await);
    // An accept that lost the race claims nothing and records nothing.
    assert!(!accept(&db, &ride, &driver).await);

    let (_, accepted, end, by) = attempt_row(&db, &ride).await;
    assert!(!accepted);
    assert_eq!(end.as_deref(), Some("cancelled_before_acceptance"));
    assert_eq!(by.as_deref(), Some("customer"));
    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.accepted, 0);
    assert_eq!(
        r.requests_without_completion.cancelled_before_acceptance.customer,
        1
    );
}

#[tokio::test]
async fn a_ride_completed_after_midnight_counts_for_the_day_it_was_searched() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let search = searched(&db, &rider, 2).await;
    let ride = offered(&db, &rider, &driver).await;
    book(&db, &ride, &rider, Some(&search)).await;
    assert!(accept(&db, &ride, &driver).await);
    complete(&db, &ride, &rider, &driver).await;

    // Move it to 1 November, Nairobi: searched 23:50, booked 23:52,
    // accepted 23:58, completed 00:20 on the 2nd.
    let day = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
    let at = |d: NaiveDate, h, m| {
        local_midnight(d)
            + (d.and_time(NaiveTime::from_hms_opt(h, m, 0).unwrap())
                - d.and_time(NaiveTime::MIN))
    };
    let next = day.succ_opt().unwrap();
    exec(
        &db,
        "UPDATE ride_searches SET created_at = $2 WHERE id = $1",
        vec![search.clone().into(), at(day, 23, 50).into()],
    )
    .await;
    exec(
        &db,
        "UPDATE ride_booking_attempts SET requested_at = $2, \
             accepted_at = $3, ended_at = $4 WHERE ride_id = $1",
        vec![
            ride.clone().into(),
            at(day, 23, 52).into(),
            at(day, 23, 58).into(),
            at(next, 0, 20).into(),
        ],
    )
    .await;

    let r = report(&db, &rider, day, day, None).await;
    assert_eq!(
        r.window_start,
        Utc.with_ymd_and_hms(2026, 10, 31, 21, 0, 0).unwrap()
    );
    assert_eq!(
        r.window_end,
        Utc.with_ymd_and_hms(2026, 11, 1, 21, 0, 0).unwrap()
    );
    assert_eq!((r.stages.searched, r.stages.completed), (1, 1));
    // Recording began after this day, and the report says so.
    assert!(r.coverage.window_starts_before_tracking);

    // At 00:10 the ride was accepted but not yet completed.
    let r = report(&db, &rider, day, day, Some(at(next, 0, 10))).await;
    assert_eq!((r.stages.accepted, r.stages.completed), (1, 0));
    assert_eq!(r.requests_without_completion.in_progress, 1);
    assert_eq!(r.cutoff, at(next, 0, 10));

    // The cohort is picked by search time: the 2nd has no searches.
    let r = report(&db, &rider, next, next, None).await;
    assert_eq!(r.stages.searched, 0);
}

#[tokio::test]
async fn open_bookings_are_pending_then_unresolved() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;

    let fresh = searched(&db, &rider, 1).await;
    let fresh_ride = offered(&db, &rider, &driver).await;
    book(&db, &fresh_ride, &rider, Some(&fresh)).await;

    let stale = searched(&db, &rider, 1).await;
    let stale_ride = offered(&db, &rider, &driver).await;
    book(&db, &stale_ride, &rider, Some(&stale)).await;
    exec(
        &db,
        "UPDATE ride_booking_attempts \
         SET requested_at = NOW() - INTERVAL '1 hour' WHERE ride_id = $1",
        vec![stale_ride.into()],
    )
    .await;
    exec(
        &db,
        "UPDATE ride_searches \
         SET created_at = NOW() - INTERVAL '61 minutes' WHERE id = $1",
        vec![stale.into()],
    )
    .await;

    let r = report(
        &db,
        &rider,
        local_date(Utc::now() - chrono::Duration::hours(2)),
        local_date(Utc::now()),
        None,
    )
    .await;
    assert_eq!(r.stages.requested, 2);
    assert_eq!(r.requests_without_completion.pending_dispatch, 1);
    assert_eq!(r.requests_without_completion.dispatch_unresolved, 1);
}

#[tokio::test]
async fn older_clients_book_unlinked_and_are_disclosed() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let other = seed_rider(&db).await;
    let driver = seed_driver(&db).await;

    // No search id at all.
    let ride = offered(&db, &rider, &driver).await;
    book(&db, &ride, &rider, None).await;
    assert_eq!(attempt_row(&db, &ride).await.0, None);

    // Someone else's search id is not linked either.
    let theirs = searched(&db, &other, 1).await;
    let ride2 = offered(&db, &rider, &driver).await;
    book(&db, &ride2, &rider, Some(&theirs)).await;
    assert_eq!(attempt_row(&db, &ride2).await.0, None);
    // ...and cannot be counted as this rider's search.
    assert_eq!(
        db.record_search(&theirs, &rider).await.unwrap(),
        SearchRecorded::NotOwned
    );

    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.searched, 0);
    assert_eq!(r.stages.requested, 0);
    assert_eq!(r.coverage.unattributed_booking_attempts, 2);
}

#[tokio::test]
async fn an_empty_report_has_no_rates() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let r = today_report(&db, &rider).await;
    assert_eq!(r.stages.searched, 0);
    assert_eq!(r.rates.search_to_request, None);
    assert_eq!(r.rates.request_to_acceptance, None);
    assert_eq!(r.rates.acceptance_to_completion, None);
    assert_eq!(r.rates.overall, None);
    assert_eq!(r.booking_attempts.total, 0);

    // The JSON the admin BFF reads (`FunnelReport` in server/routers/reports.ts).
    let json = serde_json::to_value(&r).unwrap();
    assert!(json["rates"]["search_to_request"].is_null());
    assert!(json["rates"]["overall"].is_null());
    assert_eq!(json["timezone"], "Africa/Nairobi");
    assert_eq!(json["searches_without_request"]["unit"], "searches");
    assert_eq!(json["requests_without_completion"]["unit"], "searches");
    assert_eq!(json["booking_attempts"]["unit"], "booking_attempts");
    assert_eq!(json["booking_attempts"]["total"], 0);
    assert!(
        json["booking_attempts"]["cancelled_after_acceptance"]["driver"]
            .is_number()
    );
    assert!(json["coverage"]["tracking_started_at"].is_string());
    let text = serde_json::to_string(&r).unwrap();
    assert_eq!(
        text.matches("\"unit\"").count(),
        3,
        "no duplicate keys: {text}"
    );
}

#[tokio::test]
async fn a_booking_whose_dispatch_never_started_is_forgotten() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let search = searched(&db, &rider, 1).await;
    let attempt = db
        .record_booking_attempt(&ulid_string(), &rider, Some(&search), None)
        .await
        .unwrap();
    assert_eq!(attempt.search_id.as_deref(), Some(search.as_str()));
    db.discard_booking_attempt(attempt.id).await.unwrap();
    assert_eq!(today_report(&db, &rider).await.stages.requested, 0);
}

#[tokio::test]
async fn only_a_search_that_showed_no_vehicles_keeps_its_area() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let area = async |id: &str| -> Option<String> {
        db.conn()
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT unserved_lat || ',' || unserved_lon AS area \
                 FROM ride_searches WHERE id = $1",
                vec![id.into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "area")
            .unwrap()
    };

    let served = searched(&db, &rider, 3).await;
    assert_eq!(area(&served).await, None);

    let unserved = searched(&db, &rider, 0).await;
    assert_eq!(area(&unserved).await.as_deref(), Some("-1.28,36.60"));

    // The rider's retry found a vehicle, so the area wasn't unserved after all.
    db.finish_search(
        &unserved,
        &rider,
        SearchOutcome::OptionsReturned,
        Some(1),
        None,
    )
    .await
    .unwrap();
    assert_eq!(area(&unserved).await, None);
}
