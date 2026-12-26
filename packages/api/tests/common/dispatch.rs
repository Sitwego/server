// Each binary uses only some of these.
#![allow(dead_code)]

//! Rides through the real dispatch worker. Needs a migrated Postgres
//! (`TEST_DATABASE_URL`) and a Redis (`TEST_REDIS_PORT`).
//!
//! The tests share one Redis, where a driver's ping outlives its test, so each
//! picks a random spot: two landing within dispatch's 20 km are very unlikely.

use std::sync::Arc;
use std::time::Duration;

use api::APIContext;
use api::api::ride_request::{
    DispatchJob, RequestDriver, RequestRideData, RiderDataInfo,
};
use api::cache::keys::{notification_key, on_driver_location_key};
use api::cache::read_writer::drain_driver_locations;
use api::dispatch::state_machine::{
    AcceptOutcome, AcceptReply, DispatchEvent, DriverResponse,
};
use api::helper::create_bucket_key;
use api::queries::driver_stats::DriverStatsQueries;
use api::queries::ride_funnel::RideFunnelQueries;
use api::types::{DriverLocationMap, TimeStamp, VehicleCategory};
use chrono::Utc;
use fred::interfaces::StreamsInterface;
use fred::types::geo::{GeoPosition, GeoValue};
use redis_store::r_types::{GeoPoint, Latitude, Longitude, Radius};
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tokio::time::{Instant, sleep};
use utils::gen_strings::{cal_hash, ulid_string};

use crate::common::{seed_driver, seed_rider};

pub fn point(lat: f64, lon: f64) -> GeoPoint {
    GeoPoint {
        lat: Latitude(lat),
        lon: Longitude(lon),
    }
}

pub fn somewhere() -> GeoPoint {
    let h = cal_hash(&ulid_string()) as u64;
    point(
        (h % 12_000) as f64 / 100.0 - 60.0,
        (h / 12_000 % 34_000) as f64 / 100.0 - 170.0,
    )
}

pub fn place(geo_point: GeoPoint) -> RequestRideData {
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
pub async fn request_boda(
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

/// A new Boda driver goes online near the pickup.
pub async fn boda_goes_online(
    ctx: &Arc<APIContext>,
    pickup: GeoPoint,
) -> String {
    let driver = seed_driver(&ctx.db).await;
    goes_online(ctx, &driver, pickup).await;
    driver
}

/// A Boda driver goes online about 300 m from the pickup: in the pool, with
/// one location ping stored.
pub async fn goes_online(
    ctx: &Arc<APIContext>,
    driver: &str,
    pickup: GeoPoint,
) {
    let driver = driver.to_owned();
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
}

pub fn searching(ctx: &APIContext, ride_id: &str) -> bool {
    ctx.dispatch_api_manager.rider_of(ride_id).is_some()
}

/// Wait until the search is over, or `within` passes. Returns whether it ended.
pub async fn search_ends(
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
pub async fn offers_sent(ctx: &APIContext, driver: &str) -> u64 {
    let key = notification_key(driver, (cal_hash(driver) % 128) as u64);
    ctx.redis.pool.xlen(key).await.expect("xlen")
}

pub async fn offered(ctx: &APIContext, driver: &str, within: Duration) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if offers_sent(ctx, driver).await > 0 {
            return true;
        }
        sleep(Duration::from_millis(100)).await;
    }
    false
}

pub async fn accept(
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

pub fn respond(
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

pub async fn text(ctx: &APIContext, sql: &str, id: &str) -> Option<String> {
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
