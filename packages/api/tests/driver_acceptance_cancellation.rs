//! The counters behind a driver's acceptance and cancellation rates move once
//! per offer and once per ride, however often a request is repeated.

mod common;

use api::queries::driver_stats::{
    DriverStatsQueries, acceptance_rate, cancellation_rate,
};
use api::queries::drivers::DriverQueries;
use api::queries::rating::{CreateRateData, DriverRating, DriverRatingSummary};
use api::queries::ride::RideQueries;
use api::types::{CustomerId, DriverId, RideId};
use common::{
    connect, seed_driver, seed_ride, seed_ride_request, seed_rider,
    seed_rider_with_identity,
};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use utils::gen_strings::ulid_string;

/// A driver with a stats row, as registration leaves them.
async fn seed_driver_with_stats(db: &Database) -> String {
    let driver = seed_driver(db).await;
    db.create_driver_stats_tx(driver.clone())
        .await
        .expect("create driver stats");
    driver
}

/// `(offers_received, offers_accepted, accepted_rides_cancelled)`.
async fn counters(db: &Database, driver_id: &str) -> (i32, i32, i32) {
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT offers_received, offers_accepted, accepted_rides_cancelled \
             FROM driver_stats WHERE driver_id = $1",
            vec![driver_id.into()],
        ))
        .await
        .expect("query driver stats")
        .expect("driver stats exist");
    (
        row.try_get("", "offers_received").unwrap(),
        row.try_get("", "offers_accepted").unwrap(),
        row.try_get("", "accepted_rides_cancelled").unwrap(),
    )
}

#[tokio::test]
async fn an_accept_is_counted_once_however_often_it_is_sent() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id);

    assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());
    assert!(!db.accept_ride_request(&ride_id, &driver).await.unwrap());
    assert!(!db.accept_ride_request(&ride_id, &driver).await.unwrap());

    assert_eq!(counters(&db, &driver).await, (1, 1, 0));
}

#[tokio::test]
async fn an_accept_that_claims_nothing_is_not_counted() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;
    let other = seed_driver_with_stats(&db).await;
    let open = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let closed = seed_ride_request(&db, &rider, &driver, 500, "Canceled").await;

    // Not the driver holding the offer, and an offer already withdrawn.
    assert!(!db.accept_ride_request(&RideId(open), &other).await.unwrap());
    assert!(!db.accept_ride_request(&RideId(closed), &driver).await.unwrap());

    assert_eq!(counters(&db, &other).await, (0, 0, 0));
    assert_eq!(counters(&db, &driver).await, (0, 0, 0));
}

#[tokio::test]
async fn a_declined_or_expired_offer_counts_as_received_only() {
    let db = connect().await;
    let driver = seed_driver_with_stats(&db).await;

    db.update_driver_stats_offers_received(driver.clone(), &1).await.unwrap();

    assert_eq!(counters(&db, &driver).await, (1, 0, 0));
}

#[tokio::test]
async fn a_drivers_cancel_of_an_accepted_ride_is_counted_once() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
    let ride_id = RideId(id);
    assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());

    assert!(
        db.cancel_ride_request(&ride_id, "vehicle issue", None, "driver")
            .await
            .unwrap()
    );
    // The app retrying a cancel that already went through.
    assert!(
        !db.cancel_ride_request(&ride_id, "vehicle issue", None, "driver")
            .await
            .unwrap()
    );

    assert_eq!(counters(&db, &driver).await, (1, 1, 1));
}

#[tokio::test]
async fn concurrent_driver_cancels_are_counted_once() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
    let ride_id = RideId(id);

    let attempts = (0..8).map(|_| {
        let db = db.clone();
        let ride_id = ride_id.clone();
        tokio::spawn(async move {
            db.cancel_ride_request(&ride_id, "vehicle issue", None, "driver")
                .await
                .unwrap()
        })
    });
    let mut won = 0;
    for attempt in attempts.collect::<Vec<_>>() {
        if attempt.await.unwrap() {
            won += 1;
        }
    }

    assert_eq!(won, 1);
    assert_eq!(counters(&db, &driver).await.2, 1);
}

#[tokio::test]
async fn rider_and_admin_cancels_do_not_count_against_the_driver() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;

    for by in ["customer", "admin"] {
        let id = seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
        assert!(
            db.cancel_ride_request(&RideId(id), "changed plans", None, by)
                .await
                .unwrap()
        );
    }

    assert_eq!(counters(&db, &driver).await.2, 0);
}

#[tokio::test]
async fn a_cancel_before_the_ride_was_accepted_is_not_counted() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;
    let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;

    assert!(
        db.cancel_ride_request(&RideId(id), "not for me", None, "driver")
            .await
            .unwrap()
    );

    assert_eq!(counters(&db, &driver).await, (0, 0, 0));
}

#[tokio::test]
async fn the_profile_carries_the_counters_the_rates_are_made_from() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;

    // Four offers: one declined, three accepted, one of those cancelled.
    db.update_driver_stats_offers_received(driver.clone(), &1).await.unwrap();
    for i in 0..3 {
        let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
        let ride_id = RideId(id);
        assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());
        if i == 0 {
            assert!(
                db.cancel_ride_request(&ride_id, "flat tyre", None, "driver")
                    .await
                    .unwrap()
            );
        }
    }

    let (profile, _) = db
        .get_driver_simple_profile(&DriverId(driver))
        .await
        .unwrap()
        .expect("driver profile");
    let accepted = profile.offers_accepted.unwrap();
    let ar = acceptance_rate(accepted, profile.offers_received.unwrap());
    let cr =
        cancellation_rate(profile.accepted_rides_cancelled.unwrap(), accepted);

    assert_eq!(ar, Some(75.0));
    assert_eq!(cr.map(|r| (r * 100.0).round() / 100.0), Some(33.33));
}

/// A completed ride that its rider rated `stars`, with `comment`.
async fn seed_review(db: &Database, driver: &str, stars: i32, comment: &str) {
    let phone_hash = format!("phone-{}", ulid_string());
    let rider = seed_rider_with_identity(db, Some(&phone_hash), None).await;
    let id = seed_ride_request(db, &rider, driver, 500, "Completed").await;
    seed_ride(db, &id, &rider, driver, 500, "Completed").await;
    db.rate_driver_for_ride(CreateRateData {
        ride_id: RideId(id),
        driver_id: DriverId(driver.to_string()),
        customer_id: CustomerId(rider),
        rating_value: stars,
        punctuality: None,
        driving_behavior: None,
        safety_compliance: None,
        vehicle_cleanliness: None,
        feedback_details: Some(comment.to_string()),
        was_offered_assistance: None,
        attachment_id: None,
    })
    .await
    .expect("rate driver");
}

#[tokio::test]
async fn performance_reports_both_rates_and_the_rating_overview() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver_with_stats(&db).await;

    // Four offers: one declined, three accepted, one of those cancelled.
    db.update_driver_stats_offers_received(driver.clone(), &1).await.unwrap();
    for i in 0..3 {
        let id = seed_ride_request(&db, &rider, &driver, 500, "New").await;
        let ride_id = RideId(id);
        assert!(db.accept_ride_request(&ride_id, &driver).await.unwrap());
        if i == 0 {
            assert!(
                db.cancel_ride_request(&ride_id, "flat tyre", None, "driver")
                    .await
                    .unwrap()
            );
        }
    }
    seed_review(&db, &driver, 5, "great").await;
    seed_review(&db, &driver, 2, "late").await;

    let performance = db
        .get_driver_performance(&driver)
        .await
        .unwrap()
        .expect("driver exists");

    assert_eq!(performance.acceptance_rate, Some(75.0));
    assert_eq!(performance.cancellation_rate, Some(33.33));
    assert_eq!(performance.offers_received, 4);
    assert_eq!(performance.offers_accepted, 3);
    assert_eq!(performance.accepted_rides_cancelled, 1);
    assert_eq!(performance.rating.total_reviews, 2);
    assert_eq!(performance.rating.recommend_percent, 50);
}

#[tokio::test]
async fn a_driver_with_no_offers_has_no_rates() {
    let db = connect().await;
    let driver = seed_driver_with_stats(&db).await;

    let performance = db
        .get_driver_performance(&driver)
        .await
        .unwrap()
        .expect("driver exists");

    assert_eq!(performance.acceptance_rate, None);
    assert_eq!(performance.cancellation_rate, None);
    assert_eq!(performance.rating.total_reviews, 0);
}

#[tokio::test]
async fn performance_is_not_found_for_someone_who_is_not_a_driver() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    assert!(db.get_driver_performance(&rider).await.unwrap().is_none());
}

#[tokio::test]
async fn reviews_are_paged_newest_first() {
    let db = connect().await;
    let driver = seed_driver_with_stats(&db).await;
    for comment in ["first", "second", "third"] {
        seed_review(&db, &driver, 5, comment).await;
    }

    let page = db.get_driver_reviews(&driver, 2, 0).await.unwrap();
    let comments: Vec<_> =
        page.reviews.iter().map(|r| r.comment.as_str()).collect();
    assert_eq!(comments, ["third", "second"]);
    assert!(page.has_more);
    assert_eq!(page.reviews[0].rider_name, "Test R.");

    let page = db.get_driver_reviews(&driver, 2, 2).await.unwrap();
    let comments: Vec<_> =
        page.reviews.iter().map(|r| r.comment.as_str()).collect();
    assert_eq!(comments, ["first"]);
    assert!(!page.has_more);
}
