//! A confirmed request with no driver online, through the real dispatch
//! worker. Needs a migrated Postgres (`TEST_DATABASE_URL`) and a Redis
//! (`TEST_REDIS_PORT`).
//!
//! The tests share one Redis, where a driver's ping outlives its test, so each
//! picks a random spot: two landing within dispatch's 20 km are very unlikely.

mod common;

use std::sync::Arc;
use std::time::Duration;

use api::APIContext;
use api::api::ride_request::{
    DispatchJob, RequestDriver, RequestRideData, RiderDataInfo,
};
use api::cache::keys::{notification_key, on_driver_location_key};
use api::cache::read_writer::drain_driver_locations;
use api::config::config::Config;
use api::dispatch::state_machine::{
    AcceptOutcome, AcceptReply, DispatchEvent, DriverResponse,
};
use api::helper::create_bucket_key;
use api::queries::driver_stats::DriverStatsQueries;
use api::queries::ride_funnel::RideFunnelQueries;
use api::types::{DriverLocationMap, TimeStamp, VehicleCategory};
use chrono::Utc;
use common::{seed_driver, seed_rider, test_database_url};
use fred::interfaces::StreamsInterface;
use fred::types::geo::{GeoPosition, GeoValue};
use redis_store::r_types::{GeoPoint, Latitude, Longitude, Radius};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tokio::time::{Instant, sleep};
use utils::gen_strings::{cal_hash, ulid_string};

/// How long a driver takes to notice, open the app and go online. Longer than
/// the 2s dispatch waits before its first pass.
const DRIVER_ARRIVES_AFTER: Duration = Duration::from_secs(5);

/// The default wait, `DISPATCH_SUPPLY_WAIT_SECS`.
const PILOT_WAIT: Duration = Duration::from_secs(120);

fn test_config() -> Config {
    let redis_port =
        std::env::var("TEST_REDIS_PORT").unwrap_or_else(|_| "6379".into());
    let database_url = test_database_url();
    let vars = [
        ("DATABASE_URL", database_url.as_str()),
        ("DATABASE_MAX_CONNECTIONS", "10"),
        ("ORIGIN", "http://localhost"),
        ("APP_ENV", "test"),
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", redis_port.as_str()),
        ("REDIS_POOL_SIZE", "5"),
        ("REDIS_PARTITION", "0"),
        ("RECONNECT_MAX_ATTEMPTS", "3"),
        ("RECONNECT_DELAY", "100"),
        ("EXP_TTL", "600"),
        ("DEFAULT_TTL", "600"),
        ("DEFAULT_HASH_TTL", "600"),
        ("STREAM_READ_COUNT", "10"),
        ("PORT", "0"),
        ("KMS_KEY_ID", "test"),
        ("BUCKET", "test"),
        ("JWT_SECRETE_KEY", "test"),
        ("AWS_REGION", "test"),
        ("AWS_ACCESS_KEY_ID", "test"),
        ("AWS_SECRET_ACCESS_KEY", "test"),
        // Nothing listens here: no test may send a real push or message.
        ("GORUSH_URL", "http://127.0.0.1:9"),
        ("TWILIO_ACCOUNT_SID", "test"),
        ("TWILIO_AUTH_TOKEN", "test"),
        ("TWILIO_VERIFY_SERVICE_SID", "test"),
        ("OTP_API_KEY", "test"),
    ];
    envy::from_iter(vars.map(|(k, v)| (k.to_string(), v.to_string())))
        .expect("test config")
}

async fn context() -> Arc<APIContext> {
    static ROUTES: std::sync::Once = std::sync::Once::new();
    // SAFETY: every test sets the same value before its context exists, and
    // nothing else in this binary writes the environment. The address refuses
    // connections; an offer goes out without an ETA then.
    ROUTES.call_once(|| unsafe {
        std::env::set_var("ROUTES_API_URL", "http://127.0.0.1:9");
    });
    let (tx, _) = tokio::sync::mpsc::channel(10);
    let (r_tx, _) = tokio::sync::mpsc::channel(10);
    let (stats_tx, _) = tokio::sync::mpsc::channel(10);
    APIContext::new(test_config(), tx, r_tx, stats_tx)
        .await
        .expect("test context")
}

fn point(lat: f64, lon: f64) -> GeoPoint {
    GeoPoint {
        lat: Latitude(lat),
        lon: Longitude(lon),
    }
}

fn somewhere() -> GeoPoint {
    let h = cal_hash(&ulid_string()) as u64;
    point(
        (h % 12_000) as f64 / 100.0 - 60.0,
        (h / 12_000 % 34_000) as f64 / 100.0 - 170.0,
    )
}

fn place(geo_point: GeoPoint) -> RequestRideData {
    RequestRideData {
        geo_point,
        street: None,
        city: None,
        road: None,
        country: None,
        building: None,
        floor: None,
        door: None,
        area_code: None,
        ward: None,
        place_id: None,
        instructions: None,
        extras: None,
    }
}

/// A confirmed Boda request handed to dispatch the way `/send-ride-request`
/// does, waiting `supply_wait` for a driver. Returns the ride id.
async fn request_boda(
    ctx: &Arc<APIContext>,
    pickup: GeoPoint,
    supply_wait: Duration,
) -> String {
    let rider = seed_rider(&ctx.db).await;
    let ride_id = ulid_string();
    let dropoff = point(pickup.lat.0 + 0.03, pickup.lon.0);
    let response_rx = ctx
        .dispatch_api_manager
        .register_ride_request(ride_id.clone(), rider.clone())
        .expect("register");
    ctx.db
        .record_booking_attempt(&ride_id, &rider, None, Some("Bike"))
        .await
        .expect("record attempt");
    ctx.dispatcher_queue
        .enqueue_dispatch(DispatchJob {
            request_id: ride_id.clone(),
            rider_id: rider.clone(),
            request: RequestDriver {
                from: place(pickup),
                to: place(dropoff),
                stops: Vec::new(),
                fare: 150,
                dx: 3.3,
                duration: 10,
                vehicle_type: Some(vec![VehicleCategory::Bike]),
                radius: Radius(2000.0),
                rider_profile: RiderDataInfo {
                    id: rider,
                    first_name: "Test".into(),
                    last_name: "Rider".into(),
                    rating: None,
                    total_rating_score: None,
                    email: String::new(),
                    phone_number: String::new(),
                    mobile_country_code: None,
                },
                promotion: None,
            },
            ride_search_result: Some((vec![], 3.3, 600, pickup, dropoff)),
            response_rx,
            supply_wait,
        })
        .await
        .expect("enqueue");
    ride_id
}

/// A Boda driver goes online about 300 m from the pickup: in the pool, with
/// one location ping stored.
async fn boda_goes_online(ctx: &Arc<APIContext>, pickup: GeoPoint) -> String {
    let driver = seed_driver(&ctx.db).await;
    ctx.db.create_driver_stats_tx(driver.clone()).await.expect("stats");
    // Dispatch can't offer a ride to a driver with no photo.
    ctx.db
        .conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE driver SET photo_id = 'photo' WHERE id = $1",
            vec![driver.clone().into()],
        ))
        .await
        .expect("photo");
    ctx.driver_pool_manager.add_driver(&driver, 5.0).await.expect("add driver");
    let key = on_driver_location_key(
        &create_bucket_key(30, TimeStamp(Utc::now())),
        &VehicleCategory::Bike,
    );
    let pings = DriverLocationMap::default();
    pings.insert(
        key,
        vec![GeoValue {
            member: driver.clone().into(),
            coordinates: GeoPosition {
                latitude: pickup.lat.0 + 0.0027,
                longitude: pickup.lon.0,
            },
        }],
    );
    drain_driver_locations(&ctx.redis, &pings, &120).await.expect("ping");
    driver
}

fn searching(ctx: &APIContext, ride_id: &str) -> bool {
    ctx.dispatch_api_manager.rider_of(ride_id).is_some()
}

/// Wait until the search is over, or `within` passes. Returns whether it ended.
async fn search_ends(
    ctx: &APIContext,
    ride_id: &str,
    within: Duration,
) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if !searching(ctx, ride_id) {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Ride offers sent to this driver's phone.
async fn offers_sent(ctx: &APIContext, driver: &str) -> u64 {
    let key = notification_key(driver, (cal_hash(driver) % 128) as u64);
    ctx.redis.pool.xlen(key).await.expect("xlen")
}

async fn offered(ctx: &APIContext, driver: &str, within: Duration) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if offers_sent(ctx, driver).await > 0 {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

async fn accept(
    ctx: &APIContext,
    ride_id: &str,
    driver: &str,
) -> AcceptOutcome {
    let (reply, answer) = AcceptReply::channel();
    respond(ctx, ride_id, driver, true, reply);
    tokio::time::timeout(Duration::from_secs(10), answer)
        .await
        .expect("dispatch answers the accept")
        .expect("dispatch keeps the reply")
}

fn respond(
    ctx: &APIContext,
    ride_id: &str,
    driver: &str,
    accepted: bool,
    reply: AcceptReply,
) {
    ctx.dispatch_api_manager
        .send_driver_response(
            ride_id,
            DispatchEvent::DriverResponse(DriverResponse {
                driver_id: driver.to_string(),
                accepted,
                response_time_ms: 0,
                reply,
            }),
        )
        .expect("the search is still running");
}

async fn text(ctx: &APIContext, sql: &str, id: &str) -> Option<String> {
    ctx.db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            vec![id.into()],
        ))
        .await
        .expect(sql)
        .and_then(|row| row.try_get::<Option<String>>("", "v").expect(sql))
}

/// The pilot. A rider requests a Boda, nobody is online, and a driver who
/// comes online while the rider is still waiting gets that same request.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_who_comes_online_during_the_search_gets_that_request() {
    let ctx = context().await;
    let pickup = somewhere();
    let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;

    sleep(DRIVER_ARRIVES_AFTER).await;
    assert!(
        searching(&ctx, &ride_id),
        "the search ended before any driver could come online"
    );

    let driver = boda_goes_online(&ctx, pickup).await;
    assert!(offered(&ctx, &driver, Duration::from_secs(10)).await);
    assert_eq!(accept(&ctx, &ride_id, &driver).await, AcceptOutcome::Won);
    assert!(search_ends(&ctx, &ride_id, Duration::from_secs(5)).await);

    assert_eq!(
        text(
            &ctx,
            "SELECT request_status::text || ':' || driver_id AS v \
             FROM ride_requests WHERE id = $1",
            &ride_id
        )
        .await,
        Some(format!("Accepted:{driver}"))
    );
    assert_eq!(offers_sent(&ctx, &driver).await, 1);
}

/// How the ride's booking attempt ended, as the funnel report sees it.
const ATTEMPT_END: &str = "SELECT end_state || ':' || COALESCE(end_detail, '') \
     AS v FROM ride_booking_attempts WHERE ride_id = $1";

#[test]
fn the_wait_is_off_by_default_and_capped() {
    let mut config = test_config();
    assert_eq!(config.dispatch_supply_wait(), Duration::ZERO);
    config.dispatch_supply_wait_enabled = true;
    assert_eq!(config.dispatch_supply_wait(), PILOT_WAIT);
    config.dispatch_supply_wait_secs = 3_600;
    assert_eq!(config.dispatch_supply_wait(), Duration::from_secs(240));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_wait_an_unserved_search_ends_at_once() {
    let ctx = context().await;
    let ride_id = request_boda(&ctx, somewhere(), Duration::ZERO).await;

    assert!(search_ends(&ctx, &ride_id, DRIVER_ARRIVES_AFTER).await);
    assert_eq!(
        text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
        Some("no_acceptance:no_drivers")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_ends_when_nobody_comes_online() {
    let ctx = context().await;
    let wait = Duration::from_secs(9);
    let started = Instant::now();
    let ride_id = request_boda(&ctx, somewhere(), wait).await;

    assert!(search_ends(&ctx, &ride_id, Duration::from_secs(15)).await);
    let lasted = started.elapsed();
    assert!(lasted > Duration::from_secs(5), "gave up after {lasted:?}");
    assert!(lasted < wait + Duration::from_secs(2), "ran for {lasted:?}");
    assert_eq!(
        text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
        Some("no_acceptance:no_drivers")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_ends_the_wait_and_nobody_is_offered_the_ride() {
    let ctx = context().await;
    let pickup = somewhere();
    let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
    sleep(DRIVER_ARRIVES_AFTER).await;

    ctx.dispatch_api_manager
        .send_driver_response(&ride_id, DispatchEvent::CancelRequest)
        .expect("the search is still running");
    assert!(search_ends(&ctx, &ride_id, Duration::from_secs(1)).await);

    let driver = boda_goes_online(&ctx, pickup).await;
    assert!(!offered(&ctx, &driver, Duration::from_secs(5)).await);
    assert_eq!(
        text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
        Some("cancelled_before_acceptance:")
    );
}

/// Waiting must not turn one decline into a string of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_driver_who_declined_is_not_asked_again_but_the_next_one_is() {
    let ctx = context().await;
    let pickup = somewhere();
    let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
    let first = boda_goes_online(&ctx, pickup).await;
    assert!(offered(&ctx, &first, Duration::from_secs(10)).await);
    respond(&ctx, &ride_id, &first, false, AcceptReply::channel().0);

    // Past the 5s cooldown, so only the memory of the decline holds it back.
    sleep(Duration::from_secs(12)).await;
    assert!(searching(&ctx, &ride_id));
    assert_eq!(offers_sent(&ctx, &first).await, 1);

    let second = boda_goes_online(&ctx, pickup).await;
    assert!(offered(&ctx, &second, Duration::from_secs(10)).await);
    assert_eq!(accept(&ctx, &ride_id, &second).await, AcceptOutcome::Won);
    assert_eq!(offers_sent(&ctx, &first).await, 1);
    assert_eq!(
        text(
            &ctx,
            "SELECT offers_received::text AS v FROM driver_stats \
             WHERE driver_id = $1",
            &first
        )
        .await
        .as_deref(),
        Some("1")
    );
}
