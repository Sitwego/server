//! Ride completion is guarded by its owner and its state.
//!
//! Before `complete_ride` existed, `end_ride` flipped any ride to `Completed`
//! for any caller and stamped `trip_end_time = now()` on every call. A repeat
//! after the nightly accrual moved the ride past the billing watermark, so the
//! same trip was billed twice; a canceled ride could be turned billable.

mod common;

use api::queries::ride::RideQueries;
use api::types::RideId;
use common::{connect, seed_driver, seed_ride, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

/// `(ride.status, ride.trip_end_time, ride_requests.request_status)`.
async fn ride_state(
    db: &Database,
    ride_id: &str,
) -> (String, Option<String>, String) {
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT r.status::text AS status,
                   r.trip_end_time::text AS trip_end_time,
                   q.request_status::text AS request_status
            FROM ride r JOIN ride_requests q ON q.id = r.id
            WHERE r.id = $1
            "#,
            vec![ride_id.into()],
        ))
        .await
        .expect("query ride state")
        .expect("ride exists");
    (
        row.try_get("", "status").unwrap(),
        row.try_get("", "trip_end_time").unwrap(),
        row.try_get("", "request_status").unwrap(),
    )
}

async fn seed_trip(db: &Database, status: &str) -> (String, String) {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    let ride_id = seed_ride_request(db, &rider, &driver, 500, status).await;
    seed_ride(db, &ride_id, &rider, &driver, 500, status).await;
    (ride_id, driver)
}

#[tokio::test]
async fn the_rides_own_driver_completes_an_in_progress_ride() {
    let db = connect().await;
    let (ride_id, driver) = seed_trip(&db, "Inprogress").await;

    let moved =
        db.complete_ride(&RideId(ride_id.clone()), &driver).await.unwrap();

    assert!(moved);
    let (status, ended, request_status) = ride_state(&db, &ride_id).await;
    assert_eq!(status, "Completed");
    assert!(ended.is_some());
    assert_eq!(request_status, "Completed");
}

#[tokio::test]
async fn another_driver_cannot_complete_the_ride() {
    let db = connect().await;
    let (ride_id, _driver) = seed_trip(&db, "Inprogress").await;
    let intruder = seed_driver(&db).await;

    let moved =
        db.complete_ride(&RideId(ride_id.clone()), &intruder).await.unwrap();

    assert!(!moved);
    let (status, ended, request_status) = ride_state(&db, &ride_id).await;
    assert_eq!(status, "Inprogress");
    assert_eq!(ended, None);
    assert_eq!(request_status, "Inprogress");
}

/// The re-billing bug: a second completion must not move `trip_end_time`.
#[tokio::test]
async fn completing_again_leaves_the_end_time_where_it_was() {
    let db = connect().await;
    let (ride_id, driver) = seed_trip(&db, "Inprogress").await;
    let ride = RideId(ride_id.clone());

    assert!(db.complete_ride(&ride, &driver).await.unwrap());
    let (_, first_end, _) = ride_state(&db, &ride_id).await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    assert!(!db.complete_ride(&ride, &driver).await.unwrap());
    let (status, second_end, _) = ride_state(&db, &ride_id).await;
    assert_eq!(status, "Completed");
    assert_eq!(first_end, second_end);
}

#[tokio::test]
async fn a_canceled_ride_cannot_be_turned_into_a_completed_one() {
    let db = connect().await;
    let (ride_id, driver) = seed_trip(&db, "Canceled").await;

    let moved =
        db.complete_ride(&RideId(ride_id.clone()), &driver).await.unwrap();

    assert!(!moved);
    let (status, _, request_status) = ride_state(&db, &ride_id).await;
    assert_eq!(status, "Canceled");
    assert_eq!(request_status, "Canceled");
}

#[tokio::test]
async fn a_ride_not_yet_started_cannot_be_completed() {
    let db = connect().await;
    let (ride_id, driver) = seed_trip(&db, "Accepted").await;

    let moved =
        db.complete_ride(&RideId(ride_id.clone()), &driver).await.unwrap();

    assert!(!moved);
    assert_eq!(ride_state(&db, &ride_id).await.0, "Accepted");
}

/// Two end-ride calls racing (an app retry on a slow network) complete once.
#[tokio::test]
async fn concurrent_completions_apply_exactly_once() {
    let db = connect().await;
    let (ride_id, driver) = seed_trip(&db, "Inprogress").await;
    let ride = RideId(ride_id.clone());

    let attempts = (0..8).map(|_| db.complete_ride(&ride, &driver));
    let moved = futures::future::join_all(attempts)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .filter(|moved| *moved)
        .count();

    assert_eq!(moved, 1);
}
