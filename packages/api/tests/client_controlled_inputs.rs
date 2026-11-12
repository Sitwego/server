//! The server's own answers for values the apps used to supply: whether a
//! ride is billable (H1), the fare a booking is priced at (H3), and when the
//! driver arrived — the clock the waiting charge is bounded by (H4).

mod common;

use api::online_time::Activity;
use api::queries::bussines::SubscriptionsPlans;
use api::queries::get_fair_estimates::GetFairEstimates;
use api::queries::online_tracking::{At, OnlineTrackingQueries};
use api::types::VehicleCategory;
use chrono::{Duration, SubsecRound, Utc};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Iterable, Statement};
use utils::gen_strings::ulid_string;

/// A subscription with the given trial state. `trial_end_days` is relative to
/// now; `None` stores NULL.
async fn seed_sub(
    db: &Database,
    on_trial: bool,
    trial_end_days: Option<i64>,
) -> String {
    let driver = seed_driver(db).await;
    let end = trial_end_days.map(|d| Utc::now() + Duration::days(d));
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO subscriptions
                (id, driver_id, amount_due, is_plan_active, is_on_free_trial,
                 free_trial_end_date)
            VALUES ($1, $2, 0, TRUE, $3, $4)
            "#,
            [
                ulid_string().into(),
                driver.clone().into(),
                on_trial.into(),
                end.into(),
            ],
        ))
        .await
        .expect("seed subscription");
    driver
}

async fn trial_now(db: &Database, driver: &str) -> bool {
    db.driver_subscription(driver)
        .await
        .unwrap()
        .is_some_and(|sub| sub.on_free_trial_at(Utc::now().into()))
}

#[tokio::test]
async fn a_driver_inside_their_trial_rides_free() {
    let db = connect().await;
    let driver = seed_sub(&db, true, Some(3)).await;
    assert!(trial_now(&db, &driver).await);
}

/// The leak the client flag allowed: rides after the trial marked free.
#[tokio::test]
async fn a_lapsed_trial_is_billable() {
    let db = connect().await;
    let driver = seed_sub(&db, true, Some(-1)).await;
    assert!(!trial_now(&db, &driver).await);
}

#[tokio::test]
async fn a_driver_not_on_trial_is_billable() {
    let db = connect().await;
    let driver = seed_sub(&db, false, None).await;
    assert!(!trial_now(&db, &driver).await);
}

/// Matches the accrual job's long-standing reading of a NULL end date.
#[tokio::test]
async fn an_open_ended_trial_counts_as_a_trial() {
    let db = connect().await;
    let driver = seed_sub(&db, true, None).await;
    assert!(trial_now(&db, &driver).await);
}

#[tokio::test]
async fn a_driver_without_a_subscription_is_not_on_trial() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    assert!(db.driver_subscription(&driver).await.unwrap().is_none());
    assert!(!trial_now(&db, &driver).await);
}

/// `send_ride_request` prices the rider's chosen category alone and takes
/// the first estimate, so pricing one category must yield exactly that one.
#[tokio::test]
async fn a_single_category_estimate_is_for_that_category() {
    let db = connect().await;
    for category in VehicleCategory::iter() {
        let estimates =
            db.get_fair_estimate(&[category], 7.5, 0, false, 18).await.unwrap();
        assert!(estimates.len() <= 1, "{category}: {estimates:?}");
        if let Some(estimate) = estimates.first() {
            assert_eq!(estimate.category, category.to_string());
            assert!(estimate.final_fare > 0.0);
        }
    }
}

#[tokio::test]
async fn the_server_records_when_the_driver_arrived() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let rider = seed_rider(&db).await;
    let ride = seed_ride_request(&db, &rider, &driver, 300, "Accepted").await;
    let t0 = Utc::now().trunc_subsecs(0) - Duration::minutes(20);

    assert_eq!(db.tracking_arrived_at(&driver, &ride).await.unwrap(), None);

    db.tracking_go_online(&driver, At::observed(t0)).await.unwrap();
    db.tracking_ride_progress(
        &driver,
        &ride,
        Activity::ToPickup,
        At::observed(t0 + Duration::minutes(1)),
    )
    .await
    .unwrap();
    db.tracking_ride_progress(
        &driver,
        &ride,
        Activity::WaitingAtPickup,
        At::observed(t0 + Duration::minutes(6)),
    )
    .await
    .unwrap();

    let arrived = db.tracking_arrived_at(&driver, &ride).await.unwrap();
    assert_eq!(arrived, Some(t0 + Duration::minutes(6)));

    // Another driver's view of the same ride has no arrival.
    let other = seed_driver(&db).await;
    assert_eq!(db.tracking_arrived_at(&other, &ride).await.unwrap(), None);
}

/// Rows with NULLs where the ORM model expects values (no plan, no payment
/// authorisation, no trial flag) must still be readable: a decode failure
/// here would stop the driver starting rides and paying.
#[tokio::test]
async fn a_subscription_with_null_columns_is_still_readable() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO subscriptions (id, driver_id, is_on_free_trial) \
             VALUES ($1, $2, NULL)",
            [ulid_string().into(), driver.clone().into()],
        ))
        .await
        .expect("seed sparse subscription");

    let sub = db.driver_subscription(&driver).await.unwrap().unwrap();
    assert!(!sub.is_on_free_trial);
    assert!(!trial_now(&db, &driver).await);
}
