//! Share my trip storage against a real Postgres (`TEST_DATABASE_URL`).

mod common;

use api::queries::trip_shares::{self as store, CreateOutcome};
use api::safety::share::{new_token, token_hash};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

const HOURS_4: i64 = 4 * 60 * 60;

async fn exec(db: &Database, sql: &str, values: Vec<sea_orm::Value>) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .unwrap();
}

struct Trip {
    ride: String,
    driver: String,
}

async fn trip(db: &Database, status: &str) -> Trip {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    let ride = seed_ride_request(db, &rider, &driver, 300, status).await;
    Trip { ride, driver }
}

/// A fresh link on the driver's current trip: (share id, token hash).
async fn share(db: &Database, t: &Trip) -> (String, String) {
    let hash = token_hash(&new_token()).unwrap();
    match store::create(db, &t.driver, None, &hash, HOURS_4, 5).await.unwrap() {
        CreateOutcome::Created { id, .. } => (id, hash),
        other => panic!("not created: {other:?}"),
    }
}

async fn set_status(db: &Database, ride: &str, status: &str) {
    exec(
        db,
        "UPDATE ride_requests SET request_status = $2::ride_request_status WHERE id = $1",
        vec![ride.into(), status.into()],
    )
    .await;
}

#[tokio::test]
async fn a_link_is_made_only_for_the_drivers_own_live_trip() {
    let db = connect().await;
    let live = trip(&db, "Accepted").await;
    let (_, hash) = share(&db, &live).await;
    assert!(store::open(&db, &hash).await.unwrap().is_some());

    // A finished trip, and somebody else's trip, cannot be shared.
    let done = trip(&db, "Completed").await;
    let h = token_hash(&new_token()).unwrap();
    assert_eq!(
        store::create(&db, &done.driver, None, &h, HOURS_4, 5).await.unwrap(),
        CreateOutcome::NoLiveTrip
    );
    let other = trip(&db, "Inprogress").await;
    assert_eq!(
        store::create(&db, &other.driver, Some(&live.ride), &h, HOURS_4, 5)
            .await
            .unwrap(),
        CreateOutcome::NoLiveTrip
    );
}

#[tokio::test]
async fn the_expiry_is_set_by_the_server_and_capped() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let h = token_hash(&new_token()).unwrap();
    let CreateOutcome::Created { expires_at, .. } =
        store::create(&db, &t.driver, None, &h, HOURS_4, 5).await.unwrap()
    else {
        panic!()
    };
    let left = (expires_at - chrono::Utc::now()).num_seconds();
    assert!((HOURS_4 - 60..=HOURS_4).contains(&left), "{left}");

    // Past its expiry the link answers nothing, like an unknown one.
    exec(
        &db,
        "UPDATE trip_shares SET created_at = NOW() - INTERVAL '5 hours', \
         expires_at = NOW() - INTERVAL '1 hour' WHERE token_hash = $1",
        vec![h.clone().into()],
    )
    .await;
    assert!(store::open(&db, &h).await.unwrap().is_none());
    assert!(store::live_for_driver(&db, &t.driver).await.unwrap().is_empty());
}

#[tokio::test]
async fn at_most_the_limit_of_live_links_per_trip() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    for _ in 0..2 {
        let h = token_hash(&new_token()).unwrap();
        assert!(matches!(
            store::create(&db, &t.driver, None, &h, HOURS_4, 2).await.unwrap(),
            CreateOutcome::Created { .. }
        ));
    }
    let h = token_hash(&new_token()).unwrap();
    assert_eq!(
        store::create(&db, &t.driver, None, &h, HOURS_4, 2).await.unwrap(),
        CreateOutcome::TooMany
    );
    // Stopping one makes room.
    let first = store::live_for_driver(&db, &t.driver).await.unwrap()[0]
        .share_id
        .clone();
    assert!(store::revoke_by_driver(&db, &t.driver, &first).await.unwrap());
    assert!(matches!(
        store::create(&db, &t.driver, None, &h, HOURS_4, 2).await.unwrap(),
        CreateOutcome::Created { .. }
    ));
}

#[tokio::test]
async fn only_the_driver_can_stop_a_link_and_then_it_is_dead() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let stranger = trip(&db, "Inprogress").await;
    let (id, hash) = share(&db, &t).await;

    assert!(
        !store::revoke_by_driver(&db, &stranger.driver, &id).await.unwrap()
    );
    assert!(!store::belongs_to(&db, &stranger.driver, &id).await.unwrap());
    assert!(store::open(&db, &hash).await.unwrap().is_some());

    assert!(store::revoke_by_driver(&db, &t.driver, &id).await.unwrap());
    assert!(store::open(&db, &hash).await.unwrap().is_none());
    // Stopping again finds nothing live, but the link is still theirs.
    assert!(!store::revoke_by_driver(&db, &t.driver, &id).await.unwrap());
    assert!(store::belongs_to(&db, &t.driver, &id).await.unwrap());
}

#[tokio::test]
async fn completion_or_cancellation_ends_every_link_on_the_trip() {
    let db = connect().await;
    for end in ["Completed", "Canceled"] {
        let t = trip(&db, "Inprogress").await;
        let (_, a) = share(&db, &t).await;
        let (_, b) = share(&db, &t).await;
        set_status(&db, &t.ride, end).await;
        // The first view after the end revokes both links.
        assert!(store::open(&db, &a).await.unwrap().is_none(), "{end}");
        assert!(store::open(&db, &b).await.unwrap().is_none(), "{end}");
        set_status(&db, &t.ride, "Inprogress").await;
        assert!(
            store::open(&db, &b).await.unwrap().is_none(),
            "revoked for good"
        );
    }
}

#[tokio::test]
async fn a_trip_handed_to_another_driver_ends_the_link() {
    let db = connect().await;
    let t = trip(&db, "Accepted").await;
    let (_, hash) = share(&db, &t).await;
    let other = seed_driver(&db).await;
    exec(
        &db,
        "UPDATE ride_requests SET driver_id = $2 WHERE id = $1",
        vec![t.ride.clone().into(), other.into()],
    )
    .await;
    assert!(store::open(&db, &hash).await.unwrap().is_none());
}

#[tokio::test]
async fn the_sweep_revokes_ended_trips_and_deletes_old_links() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let (_, live) = share(&db, &t).await;
    let ended = trip(&db, "Inprogress").await;
    share(&db, &ended).await;
    set_status(&db, &ended.ride, "Completed").await;

    assert!(store::revoke_ended(&db, None).await.unwrap() >= 1);
    assert!(
        store::live_for_driver(&db, &ended.driver).await.unwrap().is_empty()
    );
    assert_eq!(
        store::live_for_driver(&db, &t.driver).await.unwrap().len(),
        1
    );

    exec(
        &db,
        "UPDATE trip_shares SET created_at = NOW() - INTERVAL '31 days', \
         expires_at = NOW() - INTERVAL '30 days' WHERE driver_id = $1",
        vec![ended.driver.clone().into()],
    )
    .await;
    assert!(store::delete_older_than(&db, 30).await.unwrap() >= 1);
    assert!(store::open(&db, &live).await.unwrap().is_some());
}

#[tokio::test]
async fn views_are_counted_and_the_driver_list_never_holds_the_token() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let (id, hash) = share(&db, &t).await;
    store::open(&db, &hash).await.unwrap();
    store::open(&db, &hash).await.unwrap();
    let rows = store::live_for_driver(&db, &t.driver).await.unwrap();
    assert_eq!((rows[0].share_id.as_str(), rows[0].views), (id.as_str(), 2));
    assert!(rows[0].last_viewed_at.is_some());
    let json = serde_json::to_string(&rows).unwrap();
    assert!(!json.contains(&hash) && !json.contains("token"));
}
