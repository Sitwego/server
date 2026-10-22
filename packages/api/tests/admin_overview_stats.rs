//! The online-driver and active-subscription counts behind the admin overview.
//!
//! Presence is read from Redis keys derived from a timestamp, so each online
//! test evaluates at its own randomised instant decades ahead. The location
//! buckets for that instant can only hold what the test wrote, and the pool
//! keys are unique to the test, so these assertions are exact. On-trip rides
//! left in the shared database by other tests or earlier runs are still found
//! by `on_trip_driver_ids`, but their last pings are nowhere near the pinned
//! instant, so the freshness check excludes them — which is itself part of
//! what is being tested.
//!
//! The subscription count covers the whole table, so those tests measure a
//! difference around their own writes, as `admin_driver_counts.rs` does.

mod common;

use std::sync::Arc;

use api::cache::keys::{driver_location_info_key, on_driver_location_key};
use api::cache::read_writer::set_driver_location_info;
use api::dispatch::dispatch::DriverPoolManager;
use api::dispatch::presence::{
    Availability, OnlineDriver, count_online_drivers, online_drivers,
};
use api::helper::create_bucket_key;
use api::queries::admin::drivers::AdminDrivers;
use api::queries::bussines::SubscriptionsPlans;
use api::schemas::docs::VehicleClass;
use api::types::{DriverId, DriverLocation, TimeStamp, VehicleCategory};
use chrono::{DateTime, Duration, Utc};
use common::{
    connect, connect_redis, seed_driver, seed_ride_request, seed_rider,
    seed_vehicle,
};
use db_store::Database;
use fred::prelude::{GeoInterface, KeysInterface, SortedSetsInterface};
use fred::types::geo::{GeoPosition, GeoValue};
use redis_store::RedisConnectionPool;
use redis_store::r_types::{GeoPoint, Latitude, Longitude};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use utils::gen_strings::ulid_string;

/// Fixture keys outlive a failed test by no more than this.
const FIXTURE_TTL_SECS: i64 = 600;

struct Presence {
    redis: Arc<RedisConnectionPool>,
    db: Arc<Database>,
    pool: DriverPoolManager,
    now: DateTime<Utc>,
}

impl Presence {
    async fn new() -> Self {
        let redis = connect_redis().await;
        let tag = ulid_string();
        let pool = DriverPoolManager::new(
            redis.clone(),
            format!("{{test-{tag}}}:pool").as_str(),
            format!("{{test-{tag}}}:inflight").as_str(),
            format!("{{test-{tag}}}:request").as_str(),
        )
        .await
        .expect("pool manager");
        let now = Utc::now()
            + Duration::days(365 * 50)
            + Duration::seconds(i64::from(rand::random::<u32>()));
        Self {
            redis,
            db: connect().await,
            pool,
            now,
        }
    }

    async fn count(&self) -> u64 {
        count_online_drivers(&self.redis, &self.pool, &self.db, self.now)
            .await
            .expect("count online drivers")
    }

    /// A location ping as an idle driver: into the geo bucket for `at`, the
    /// way the drainer writes it.
    async fn ping_idle(
        &self,
        driver: &str,
        category: VehicleCategory,
        at: DateTime<Utc>,
    ) {
        let key = on_driver_location_key(
            &create_bucket_key(30, TimeStamp(at)),
            &category,
        );
        let _: () = self
            .redis
            .pool
            .geoadd(
                &key,
                None,
                false,
                GeoValue {
                    coordinates: GeoPosition {
                        longitude: 36.817223,
                        latitude: -1.286389,
                    },
                    member: driver.into(),
                },
            )
            .await
            .expect("geoadd");
        let _: () = self
            .redis
            .pool
            .expire(&key, FIXTURE_TTL_SECS, None)
            .await
            .expect("expire");
    }

    /// A location ping as a driver on a ride: only the per-driver record.
    async fn ping_on_trip(&self, driver: &str, at: DateTime<Utc>) {
        self.record_fix(driver, Some(at)).await;
    }

    /// The per-driver last-location record, as the location endpoint writes
    /// it. `received_at: None` is a record written before the field existed.
    async fn record_fix(
        &self,
        driver: &str,
        received_at: Option<DateTime<Utc>>,
    ) {
        let position = DriverLocation {
            timestamp: TimeStamp(received_at.unwrap_or(self.now)),
            location: GeoPoint {
                lat: Latitude(-1.286389),
                lon: Longitude(36.817223),
            },
            distance: None,
            driver_id: DriverId(driver.to_string()),
            vehicle_category: VehicleCategory::Swift,
            received_at,
            accuracy_m: Some(8.0),
            heading: Some(90.0),
        };
        set_driver_location_info(
            &self.redis,
            driver_location_info_key(DriverId(driver.to_string())),
            &position,
            &None,
            &None,
            &None,
            &FIXTURE_TTL_SECS,
        )
        .await
        .expect("set location info");
    }

    async fn online(&self) -> Vec<OnlineDriver> {
        online_drivers(&self.redis, &self.pool, &self.db, self.now)
            .await
            .expect("online drivers")
    }

    async fn go_online(&self, driver: &str) {
        self.pool.add_driver(driver, 1.0).await.expect("add to pool");
    }

    async fn hold_offer(&self, driver: &str) {
        let _: () = self
            .redis
            .pool
            .zadd(
                &self.pool.inflight_key,
                None,
                None,
                false,
                false,
                (1.0, driver),
            )
            .await
            .expect("zadd inflight");
    }

    async fn start_trip(&self, driver: &str, status: &str) {
        let rider = seed_rider(&self.db).await;
        seed_ride_request(&self.db, &rider, driver, 100, status).await;
    }
}

#[tokio::test]
async fn an_online_driver_pinging_for_several_categories_counts_once() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.go_online(&driver).await;
    p.ping_idle(&driver, VehicleCategory::Swift, p.now).await;
    p.ping_idle(&driver, VehicleCategory::Comfort, p.now).await;
    p.ping_idle(
        &driver,
        VehicleCategory::Swift,
        p.now - Duration::seconds(30),
    )
    .await;

    assert_eq!(p.count().await, 1);
}

#[tokio::test]
async fn a_driver_holding_an_offer_is_online() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.hold_offer(&driver).await;
    p.ping_idle(&driver, VehicleCategory::Bike, p.now).await;

    assert_eq!(p.count().await, 1);
}

#[tokio::test]
async fn pinging_without_going_online_is_not_online() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.ping_idle(&driver, VehicleCategory::Swift, p.now).await;

    assert_eq!(p.count().await, 0);
}

#[tokio::test]
async fn only_the_last_four_buckets_count_as_recent() {
    let p = Presence::new().await;
    let oldest_recent = seed_driver(&p.db).await;
    let gone_quiet = seed_driver(&p.db).await;
    for driver in [&oldest_recent, &gone_quiet] {
        p.go_online(driver).await;
    }
    p.ping_idle(
        &oldest_recent,
        VehicleCategory::Swift,
        p.now - Duration::seconds(90),
    )
    .await;
    p.ping_idle(
        &gone_quiet,
        VehicleCategory::Swift,
        p.now - Duration::seconds(150),
    )
    .await;

    assert_eq!(
        p.count().await,
        1,
        "a pool member whose app stopped pinging must drop out"
    );
}

#[tokio::test]
async fn a_driver_on_a_trip_is_online_while_still_pinging() {
    let p = Presence::new().await;
    let pinging = seed_driver(&p.db).await;
    let silent = seed_driver(&p.db).await;
    p.start_trip(&pinging, "Inprogress").await;
    p.start_trip(&silent, "Accepted").await;
    p.ping_on_trip(&pinging, p.now - Duration::seconds(10)).await;
    p.ping_on_trip(&silent, p.now - Duration::seconds(121)).await;

    assert_eq!(
        p.count().await,
        1,
        "a ride stuck in an active status must not keep its driver online"
    );
}

#[tokio::test]
async fn an_on_trip_ping_far_ahead_of_now_is_not_fresh() {
    let p = Presence::new().await;
    let skewed = seed_driver(&p.db).await;
    p.start_trip(&skewed, "Waitingforrider").await;
    p.ping_on_trip(&skewed, p.now + Duration::seconds(121)).await;

    assert_eq!(p.count().await, 0);
}

#[tokio::test]
async fn a_finished_ride_does_not_make_its_driver_online() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.start_trip(&driver, "Completed").await;
    p.ping_on_trip(&driver, p.now).await;

    assert_eq!(p.count().await, 0);
}

#[tokio::test]
async fn a_driver_just_after_accepting_counts_once() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.go_online(&driver).await;
    p.ping_idle(
        &driver,
        VehicleCategory::Swift,
        p.now - Duration::seconds(20),
    )
    .await;
    p.start_trip(&driver, "Arrived").await;
    p.ping_on_trip(&driver, p.now).await;

    assert_eq!(p.count().await, 1);
}

#[tokio::test]
async fn each_online_driver_is_labelled_with_what_they_are_doing() {
    let p = Presence::new().await;
    let waiting = seed_driver(&p.db).await;
    let offered = seed_driver(&p.db).await;
    let driving = seed_driver(&p.db).await;
    p.go_online(&waiting).await;
    p.hold_offer(&offered).await;
    // Still in the pool just after accepting: the ride decides.
    p.go_online(&driving).await;
    for driver in [&waiting, &offered, &driving] {
        p.ping_idle(driver, VehicleCategory::Swift, p.now).await;
    }
    p.start_trip(&driving, "Inprogress").await;
    p.ping_on_trip(&driving, p.now).await;

    let mut seen: Vec<(String, Availability)> = p
        .online()
        .await
        .into_iter()
        .map(|d| (d.driver_id, d.availability))
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (waiting, Availability::Available),
        (offered, Availability::OfferPending),
        (driving, Availability::OnTrip),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn an_idle_driver_carries_their_last_fix() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.go_online(&driver).await;
    p.ping_idle(&driver, VehicleCategory::Swift, p.now).await;
    p.record_fix(&driver, Some(p.now - Duration::seconds(4))).await;
    let without_fix = seed_driver(&p.db).await;
    p.go_online(&without_fix).await;
    p.ping_idle(&without_fix, VehicleCategory::Bike, p.now).await;

    let online = p.online().await;
    let fix = online
        .iter()
        .find(|d| d.driver_id == driver)
        .and_then(|d| d.location.clone())
        .expect("fix for the pinging driver");
    assert_eq!(fix.received_at, Some(p.now - Duration::seconds(4)));
    assert_eq!(fix.accuracy_m, Some(8.0));
    assert!(
        online
            .iter()
            .any(|d| d.driver_id == without_fix && d.location.is_none()),
        "an online driver with no cached fix is still online"
    );
}

#[tokio::test]
async fn an_on_trip_fix_without_a_server_time_does_not_prove_presence() {
    let p = Presence::new().await;
    let driver = seed_driver(&p.db).await;
    p.start_trip(&driver, "Inprogress").await;
    p.record_fix(&driver, None).await;

    assert_eq!(p.count().await, 0);
}

#[tokio::test]
async fn live_details_use_the_newest_vehicle_and_only_an_approved_photo() {
    let db = connect().await;
    let approved = seed_driver(&db).await;
    let pending = seed_driver(&db).await;
    seed_vehicle(&db, &approved, "Taxi").await;
    seed_vehicle(&db, &approved, "boda").await;
    for (driver, status) in [(&approved, "APPROVED"), (&pending, "PENDING")] {
        db.conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE driver SET photo_id = 'photo', \
                 photo_review_status = $2::document_review_status WHERE id = $1",
                vec![driver.as_str().into(), status.into()],
            ))
            .await
            .expect("set photo");
    }

    let ids = vec![
        approved.clone(),
        pending.clone(),
        "NO-SUCH-DRIVER".to_string(),
    ];
    let details = db.live_driver_details(&ids).await.expect("details");

    assert_eq!(details.len(), 2, "an unknown id is left out");
    let a = details.iter().find(|d| d.id == approved).unwrap();
    assert!(a.has_photo);
    assert_eq!(a.vehicle_class, Some(VehicleClass::Bike));
    assert_eq!(
        a.plate_number.as_deref(),
        Some(&*format!("P-{}", &approved[..8]))
    );
    let p = details.iter().find(|d| d.id == pending).unwrap();
    assert!(!p.has_photo);
    assert_eq!(p.vehicle_class, None);
}

/// Serialises the subscription tests so each one's before/after reads bracket
/// only its own writes.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

async fn seed_subscription(
    db: &Database,
    is_plan_active: Option<bool>,
    on_free_trial: bool,
    plan_end_date: &str,
) {
    let driver = seed_driver(db).await;
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO subscriptions \
                 (id, driver_id, is_plan_active, is_on_free_trial, plan_end_date) \
             VALUES ($1, $2, $3, $4, NOW() + $5::interval)",
            vec![
                ulid_string().into(),
                driver.into(),
                is_plan_active.into(),
                on_free_trial.into(),
                plan_end_date.into(),
            ],
        ))
        .await
        .expect("seed subscription");
}

#[tokio::test]
async fn unsuspended_subscriptions_count_whether_trial_or_lapsed() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let db = connect().await;
    let before = db.active_subscription_count().await.expect("count");

    seed_subscription(&db, Some(true), true, "14 days").await;
    // Unpaid past its end date but never suspended: billing still accrues on
    // it, so it is still an active subscription.
    seed_subscription(&db, Some(true), false, "-3 days").await;

    let after = db.active_subscription_count().await.expect("count");
    assert_eq!(after - before, 2);
}

#[tokio::test]
async fn suspended_and_undecided_subscriptions_do_not_count() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let db = connect().await;
    let before = db.active_subscription_count().await.expect("count");

    seed_subscription(&db, Some(false), false, "7 days").await;
    seed_subscription(&db, None, false, "7 days").await;

    let after = db.active_subscription_count().await.expect("count");
    assert_eq!(after, before);
}
