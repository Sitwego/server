//! A rider's cancel and a driver's accept can only have one winner.
//!
//! Before these guards, accept wrote `Accepted` over anything, and the next
//! offer reset a closed row to `New`, so a cancelled ride could come back with
//! a driver heading to a rider who had already left.

mod common;

use api::queries::ride::{RideQueries, SEARCH_CANCEL_REASON};
use api::schemas::ride_request;
use api::types::RideId;
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

/// `(request_status, driver_id, cancel_reason)`.
async fn row(db: &Database, ride_id: &str) -> (String, String, Option<String>) {
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT request_status::text AS status, driver_id, cancel_reason \
             FROM ride_requests WHERE id = $1",
            vec![ride_id.into()],
        ))
        .await
        .expect("query ride request")
        .expect("ride request exists");
    (
        row.try_get("", "status").unwrap(),
        row.try_get("", "driver_id").unwrap(),
        row.try_get("", "cancel_reason").unwrap(),
    )
}

async fn location_ids(db: &Database, ride_id: &str) -> (String, String) {
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT from_location_id, to_location_id \
             FROM ride_requests WHERE id = $1",
            vec![ride_id.into()],
        ))
        .await
        .expect("query locations")
        .expect("ride request exists");
    (
        row.try_get("", "from_location_id").unwrap(),
        row.try_get("", "to_location_id").unwrap(),
    )
}

/// Dispatch offering an existing request to `driver_id`.
async fn offer(db: &Database, ride_id: &str, driver_id: &str) -> bool {
    let (from, to) = location_ids(db, ride_id).await;
    let customer_id = seed_rider(db).await;
    let model = ride_request::Model {
        id: ride_id.to_string(),
        driver_id: driver_id.to_string(),
        customer_id,
        ..Default::default()
    };
    db.create_ride_request(model, from, to, "0000".to_string(), Vec::new())
        .await
        .expect("create ride request")
}

#[tokio::test]
async fn only_the_driver_holding_an_open_offer_can_claim_it() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let other = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id.clone());

    assert!(!db.accept_ride_request(&ride_id, &other).await.unwrap());
    assert_eq!(row(&db, &id).await.0, "New");

    assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());
    assert_eq!(row(&db, &id).await.0, "Accepted");

    // Already claimed, so a repeat does not count as winning again.
    assert!(!db.accept_ride_request(&ride_id, &driver).await.unwrap());
}

#[tokio::test]
async fn a_cancelled_request_cannot_be_accepted() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id.clone());

    assert!(db.cancel_search_request(&ride_id).await.unwrap());
    assert!(!db.accept_ride_request(&ride_id, &driver).await.unwrap());

    let (status, _, reason) = row(&db, &id).await;
    assert_eq!(status, "Canceled");
    assert_eq!(reason.as_deref(), Some(SEARCH_CANCEL_REASON));
}

#[tokio::test]
async fn abandoning_a_search_cannot_cancel_a_claimed_ride() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id.clone());

    assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());
    assert!(!db.cancel_search_request(&ride_id).await.unwrap());
    assert_eq!(row(&db, &id).await.0, "Accepted");
}

#[tokio::test]
async fn accept_and_cancel_at_the_same_moment_have_exactly_one_winner() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;

    for _ in 0..50 {
        let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
        let ride_id = RideId(id.clone());
        let (accepted, cancelled) = tokio::join!(
            db.accept_ride_request(&ride_id, &driver),
            db.cancel_search_request(&ride_id),
        );
        let (accepted, cancelled) = (accepted.unwrap(), cancelled.unwrap());

        assert_ne!(accepted, cancelled, "exactly one side must win");
        let expected = if accepted { "Accepted" } else { "Canceled" };
        assert_eq!(row(&db, &id).await.0, expected);
    }
}

#[tokio::test]
async fn an_offer_moves_an_open_request_to_the_next_driver() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let first = seed_driver(&db).await;
    let second = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &first, 500, "New").await;

    assert!(offer(&db, &id, &second).await);

    let (status, driver, _) = row(&db, &id).await;
    assert_eq!(status, "New");
    assert_eq!(driver, second);
}

#[tokio::test]
async fn an_offer_cannot_reopen_or_take_over_a_closed_request() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let first = seed_driver(&db).await;
    let second = seed_driver(&db).await;

    for status in ["Canceled", "Accepted", "Completed"] {
        let id = seed_ride_request(&db, &rider, &first, 500, status).await;

        assert!(!offer(&db, &id, &second).await, "{status} was overwritten");

        let (after, driver, _) = row(&db, &id).await;
        assert_eq!(after, status);
        assert_eq!(driver, first);
    }
}

#[tokio::test]
async fn only_its_rider_can_reopen_an_abandoned_search() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let stranger = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id.clone());
    assert!(db.cancel_search_request(&ride_id).await.unwrap());

    assert!(!db.reopen_cancelled_search(&ride_id, &stranger).await.unwrap());
    assert_eq!(row(&db, &id).await.0, "Canceled");

    assert!(db.reopen_cancelled_search(&ride_id, &rider).await.unwrap());
    let (status, _, reason) = row(&db, &id).await;
    assert_eq!(status, "New");
    assert_eq!(reason, None);
}

#[tokio::test]
async fn a_ride_cancelled_any_other_way_stays_closed() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
    let ride_id = RideId(id.clone());
    assert!(
        db.cancel_ride_request(&ride_id, "changed my mind", None, "customer")
            .await
            .unwrap()
    );

    assert!(!db.reopen_cancelled_search(&ride_id, &rider).await.unwrap());
    assert_eq!(row(&db, &id).await.0, "Canceled");
}
