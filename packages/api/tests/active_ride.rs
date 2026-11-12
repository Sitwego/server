//! `find_active_ride` backs `GET /api/rides/active`, which an app calls when it
//! has lost track of the ride it is on: a lost accept response, a rider who
//! closed the screen after a 409, an app restart.

mod common;

use api::queries::ride::{ACTIVE_RIDE_MAX_IDLE_HOURS, RideQueries};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

async fn set_updated_hours_ago(db: &Database, ride_id: &str, hours: i64) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_requests \
             SET updated_at = NOW() - make_interval(hours => $1) WHERE id = $2",
            vec![(hours as i32).into(), ride_id.into()],
        ))
        .await
        .expect("age ride request");
}

async fn active_id(db: &Database, user_id: &str) -> Option<String> {
    db.find_active_ride(user_id)
        .await
        .expect("find active ride")
        .map(|ride| ride.id)
}

#[tokio::test]
async fn both_the_driver_and_the_rider_find_their_ride() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;

    assert_eq!(active_id(&db, &driver).await.as_deref(), Some(id.as_str()));
    assert_eq!(active_id(&db, &rider).await.as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn every_status_between_accept_and_the_end_counts() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    for status in ["Accepted", "Arrived", "Waitingforrider", "Inprogress"] {
        let rider = seed_rider(&db).await;
        let id = seed_ride_request(&db, &rider, &driver, 500, status).await;
        assert_eq!(
            active_id(&db, &rider).await.as_deref(),
            Some(id.as_str()),
            "{status} should count as active"
        );
    }
}

#[tokio::test]
async fn offers_and_finished_rides_do_not_count() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    // `New` is an offer: its driver_id is only the current candidate.
    for status in ["New", "Canceled", "Completed"] {
        let rider = seed_rider(&db).await;
        seed_ride_request(&db, &rider, &driver, 500, status).await;
        assert_eq!(active_id(&db, &rider).await, None, "{status} counted");
    }
    assert_eq!(active_id(&db, &driver).await, None);
}

#[tokio::test]
async fn a_ride_left_untouched_too_long_is_treated_as_abandoned() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "Inprogress").await;

    set_updated_hours_ago(&db, &id, ACTIVE_RIDE_MAX_IDLE_HOURS - 1).await;
    assert_eq!(active_id(&db, &driver).await.as_deref(), Some(id.as_str()));

    set_updated_hours_ago(&db, &id, ACTIVE_RIDE_MAX_IDLE_HOURS + 1).await;
    assert_eq!(active_id(&db, &driver).await, None);
}

#[tokio::test]
async fn the_most_recently_updated_ride_wins() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    // One account that is the driver on one ride and the rider on another.
    let both = seed_driver(&db).await;
    let as_driver =
        seed_ride_request(&db, &rider, &both, 500, "Accepted").await;
    let other_driver = seed_driver(&db).await;
    let as_rider =
        seed_ride_request(&db, &both, &other_driver, 500, "Accepted").await;

    set_updated_hours_ago(&db, &as_driver, 2).await;
    set_updated_hours_ago(&db, &as_rider, 1).await;
    assert_eq!(
        active_id(&db, &both).await.as_deref(),
        Some(as_rider.as_str())
    );

    set_updated_hours_ago(&db, &as_rider, 3).await;
    assert_eq!(
        active_id(&db, &both).await.as_deref(),
        Some(as_driver.as_str())
    );
}
