//! Safety incident integration tests (real Postgres; see `common`).
//!
//! The invariant everything rests on: **one incident per ride**, opened once
//! per paging round no matter how many times or how concurrently the rider
//! presses the button.

mod common;

use api::queries::safety::{
    ConfigUpdate, OncallInput, OncallPatch, QueueFilter, SafetyQueries,
};
use api::safety::{
    AgentAction, IncidentOutcome, IncidentSource, IncidentStatus, TriggerEffect,
};
use common::{
    connect, seed_driver, seed_ride_request, seed_rider, seed_vehicle,
};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

const ADMIN: &str = "3f2b8c1e-5d4a-4f6b-9c7d-2e1a0b9c8d7f";

/// A rider, a driver with a car, and an in-progress ride between them.
async fn live_ride(db: &Database) -> (String, String, String) {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    seed_vehicle(db, &driver, "car").await;
    let ride = seed_ride_request(db, &rider, &driver, 640, "Inprogress").await;
    (rider, driver, ride)
}

async fn trigger(
    db: &Database,
    ride_id: &str,
    source: IncidentSource,
) -> (String, IncidentStatus, TriggerEffect, i32) {
    let ride = db.ride_for_incident(ride_id).await.unwrap().unwrap();
    let r =
        db.record_trigger(&ride, ride.snapshot(), source, None).await.unwrap();
    (
        r.incident.id.clone(),
        r.incident.status().unwrap(),
        r.effect,
        r.incident.reopen_count,
    )
}

async fn false_alarms(db: &Database, rider: &str) -> i32 {
    db.profile_contact(rider).await.unwrap().unwrap().safety_false_alarm_count
}

async fn events(db: &Database, id: &str) -> Vec<String> {
    db.incident_events(id).await.unwrap().into_iter().map(|e| e.kind).collect()
}

#[tokio::test]
async fn snapshot_names_the_car_without_phone_numbers() {
    let db = connect().await;
    let (rider, _driver, ride_id) = live_ride(&db).await;

    let ride = db.ride_for_incident(&ride_id).await.unwrap().unwrap();
    assert_eq!(ride.customer_id, rider);
    let snap = ride.snapshot();
    assert_eq!(snap.ride_status, "Inprogress");
    assert!(snap.plate.as_deref().is_some_and(|p| p.starts_with("P-")));
    assert_eq!(snap.vehicle_make.as_deref(), Some("Toyota"));
    assert!(snap.pickup.is_some() && snap.dropoff.is_some());

    let json = serde_json::to_string(&snap).unwrap();
    assert!(!json.contains("phone"), "snapshot must not carry phones");
}

#[tokio::test]
async fn sheet_open_watches_then_alert_opens_once() {
    let db = connect().await;
    let (_rider, _driver, ride) = live_ride(&db).await;

    let (id, status, effect, _) =
        trigger(&db, &ride, IncidentSource::SheetOpened).await;
    assert_eq!(status, IncidentStatus::Watching);
    assert_eq!(effect, TriggerEffect::Recorded);

    let (id2, status, effect, round) =
        trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;
    assert_eq!(id2, id, "same ride, same incident");
    assert_eq!(status, IncidentStatus::Open);
    assert_eq!(effect, TriggerEffect::Opened { reopened: false });
    assert_eq!(round, 0);

    // A repeat press is recorded, never re-paged.
    let (_, status, effect, round) =
        trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;
    assert_eq!(status, IncidentStatus::Open);
    assert_eq!(effect, TriggerEffect::Recorded);
    assert_eq!(round, 0);

    assert_eq!(events(&db, &id).await, ["trigger", "trigger", "trigger"]);
    let open = db.escalation_candidates(Some(&id)).await.unwrap();
    assert_eq!(open.len(), 1, "an open incident is due for paging");
}

/// The race the UNIQUE (ride_id) + row lock exist for: a burst of first
/// presses must produce one incident and exactly one paging trigger.
#[tokio::test]
async fn concurrent_first_alerts_open_exactly_once() {
    let db = connect().await;
    let (_rider, _driver, ride_id) = live_ride(&db).await;
    let ride = db.ride_for_incident(&ride_id).await.unwrap().unwrap();

    let results = futures::future::join_all((0..20).map(|_| {
        let (db, ride) = (db.clone(), ride.clone());
        async move {
            db.record_trigger(
                &ride,
                ride.snapshot(),
                IncidentSource::AlertSafetyTeam,
                None,
            )
            .await
            .unwrap()
        }
    }))
    .await;

    let ids: std::collections::HashSet<_> =
        results.iter().map(|r| r.incident.id.clone()).collect();
    assert_eq!(ids.len(), 1, "one incident per ride");
    let opened = results
        .iter()
        .filter(|r| matches!(r.effect, TriggerEffect::Opened { .. }))
        .count();
    assert_eq!(opened, 1, "exactly one press pages");
}

#[tokio::test]
async fn alert_after_resolve_reopens_a_new_round() {
    let db = connect().await;
    let (rider, _driver, ride) = live_ride(&db).await;
    let (id, ..) = trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;

    let (from, row) = db.ack_incident(&id, ADMIN, Some("Amina")).await.unwrap();
    assert_eq!(from, IncidentStatus::Open);
    assert_eq!(row.status().unwrap(), IncidentStatus::Acknowledged);
    assert_eq!(row.assigned_name.as_deref(), Some("Amina"));

    db.resolve_incident(
        &id,
        ADMIN,
        IncidentOutcome::RiderSafe,
        "Called, fine",
        None,
    )
    .await
    .unwrap();

    let (id2, status, effect, round) =
        trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;
    assert_eq!(id2, id);
    assert_eq!(status, IncidentStatus::Open);
    assert_eq!(effect, TriggerEffect::Opened { reopened: true });
    assert_eq!(round, 1, "a re-open is a new paging round");

    // The re-opened incident is unassigned and has no outcome until handled
    // again (the CHECK enforces outcome <=> resolved).
    let row = db.incident(&id).await.unwrap().unwrap();
    assert!(row.outcome.is_none() && row.assigned_admin.is_none());
    assert!(row.acknowledged_at.is_none() && row.resolved_at.is_none());

    // A paged event recorded in round 0 does not count for round 1.
    db.insert_event(
        &id,
        "system",
        None,
        "paged",
        serde_json::json!({ "tier": 1, "round": 0 }),
    )
    .await
    .unwrap();
    assert!(db.paged_tiers(&id, 1).await.unwrap().is_empty());
    assert_eq!(db.paged_tiers(&id, 0).await.unwrap(), vec![1]);

    assert_eq!(false_alarms(&db, &rider).await, 0);
}

#[tokio::test]
async fn transitions_are_enforced() {
    let db = connect().await;
    let (_rider, _driver, ride) = live_ride(&db).await;
    let (id, ..) = trigger(&db, &ride, IncidentSource::SheetOpened).await;

    // A watching incident was never raised: nothing to acknowledge or close.
    assert!(matches!(
        db.ack_incident(&id, ADMIN, None).await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        db.resolve_incident(&id, ADMIN, IncidentOutcome::Other, "x", None)
            .await,
        Err(AppError::Conflict(_))
    ));

    trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;

    // Acting on an unacknowledged incident takes it.
    let row = db
        .action_incident(
            &id,
            ADMIN,
            AgentAction::CalledPolice,
            Some("OB/12/2026"),
        )
        .await
        .unwrap();
    assert_eq!(row.status().unwrap(), IncidentStatus::InProgress);
    assert_eq!(row.assigned_admin.as_deref(), Some(ADMIN));
    assert_eq!(row.police_reference.as_deref(), Some("OB/12/2026"));
    assert!(row.acknowledged_at.is_some());
    assert!(db.escalation_candidates(Some(&id)).await.unwrap().is_empty());

    db.note_incident(&id, ADMIN, "Rider calm, police en route").await.unwrap();
    assert!(matches!(
        db.note_incident(&id, ADMIN, "   ").await,
        Err(AppError::ValidationError(_))
    ));

    db.resolve_incident(
        &id,
        ADMIN,
        IncidentOutcome::PoliceInvolved,
        "Handed over",
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        db.resolve_incident(&id, ADMIN, IncidentOutcome::Other, "again", None)
            .await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        events(&db, &id).await,
        ["trigger", "trigger", "action", "note", "resolved"]
    );
}

#[tokio::test]
async fn rider_safe_is_owner_only_and_never_closes() {
    let db = connect().await;
    let (rider, _driver, ride) = live_ride(&db).await;
    let stranger = seed_rider(&db).await;
    let (id, ..) = trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;

    assert!(db.mark_rider_safe(&id, &stranger).await.unwrap().is_none());
    assert!(db.rider_incident(&id, &stranger).await.unwrap().is_none());

    let (row, changed) =
        db.mark_rider_safe(&id, &rider).await.unwrap().unwrap();
    assert!(changed);
    assert_eq!(row.status().unwrap(), IncidentStatus::RiderSafe);
    // Still on the queue for an agent to review, and out of escalation.
    assert!(db.escalation_candidates(Some(&id)).await.unwrap().is_empty());
    let live = db.list_incidents(QueueFilter::Live, false, 500).await.unwrap();
    assert!(live.iter().any(|i| i.id == id));

    let (_, changed) = db.mark_rider_safe(&id, &rider).await.unwrap().unwrap();
    assert!(!changed, "already safe");
}

#[tokio::test]
async fn false_alarm_counts_but_drills_and_other_outcomes_do_not() {
    let db = connect().await;
    let (rider, driver, ride) = live_ride(&db).await;
    let (id, ..) = trigger(&db, &ride, IncidentSource::AlertSafetyTeam).await;
    db.resolve_incident(
        &id,
        ADMIN,
        IncidentOutcome::FalseAlarm,
        "Pocket press",
        None,
    )
    .await
    .unwrap();
    assert_eq!(false_alarms(&db, &rider).await, 1);

    let ride2 =
        seed_ride_request(&db, &rider, &driver, 300, "Inprogress").await;
    let (id2, ..) = trigger(&db, &ride2, IncidentSource::AlertSafetyTeam).await;
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE safety_incidents SET is_drill = TRUE WHERE id = $1",
            vec![id2.clone().into()],
        ))
        .await
        .unwrap();
    // Drills are never paged...
    assert!(db.escalation_candidates(Some(&id2)).await.unwrap().is_empty());
    db.resolve_incident(
        &id2,
        ADMIN,
        IncidentOutcome::FalseAlarm,
        "Drill",
        None,
    )
    .await
    .unwrap();
    // ...and never count against the rider.
    assert_eq!(false_alarms(&db, &rider).await, 1);
}

#[tokio::test]
async fn finished_rides_only_accept_alerts_for_a_while() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 500, "Completed").await;
    let ride = db.ride_for_incident(&ride_id).await.unwrap().unwrap();
    assert!(ride.accepts_alerts(7200), "just finished");

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_requests SET updated_at = NOW() - INTERVAL '3 hours' \
             WHERE id = $1",
            vec![ride_id.clone().into()],
        ))
        .await
        .unwrap();
    let ride = db.ride_for_incident(&ride_id).await.unwrap().unwrap();
    assert!(!ride.accepts_alerts(7200));
}

#[tokio::test]
async fn oncall_validates_phone_and_tier() {
    let db = connect().await;
    let bad = db
        .create_oncall(OncallInput {
            name: "Test".into(),
            phone: "0712345678".into(),
            tier: 1,
            active: true,
        })
        .await;
    assert!(matches!(bad, Err(AppError::ValidationError(_))));

    // Inactive from the start so a parallel paging test never texts it.
    let row = db
        .create_oncall(OncallInput {
            name: "Integration Test".into(),
            phone: "+254 700 000 001".into(),
            tier: 2,
            active: false,
        })
        .await
        .unwrap();
    assert_eq!(row.phone, "+254700000001");

    assert!(matches!(
        db.update_oncall(
            row.id,
            OncallPatch {
                name: None,
                phone: None,
                tier: Some(4),
                active: None
            }
        )
        .await,
        Err(AppError::ValidationError(_))
    ));
    let row = db
        .update_oncall(
            row.id,
            OncallPatch {
                name: Some("Renamed".into()),
                phone: None,
                tier: None,
                active: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(row.name, "Renamed");
    assert!(!row.active);
}

#[tokio::test]
async fn config_rejects_inverted_timings_without_changing_anything() {
    let db = connect().await;
    let before = db.safety_config().await.unwrap();
    let err = db
        .update_safety_config(
            ConfigUpdate {
                enabled: None,
                emergency_number: None,
                support_line: None,
                escalate_tier2_after_s: Some(300),
                escalate_tier3_after_s: Some(200),
            },
            ADMIN,
        )
        .await;
    assert!(matches!(err, Err(AppError::ValidationError(_))), "{err:?}");
    let after = db.safety_config().await.unwrap();
    assert_eq!(after.escalate_tier2_after_s, before.escalate_tier2_after_s);
    assert_eq!(after.updated_at, before.updated_at);
}
