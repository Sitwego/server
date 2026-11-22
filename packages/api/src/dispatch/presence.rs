//! Which drivers are online right now, for the admin overview and live map.
//!
//! No single store holds that answer. A driver waiting for work pings into the
//! time-bucketed geo sets and sits in the dispatch pool; once they accept a
//! ride they leave the pool and their pings stop reaching the geo sets (see
//! `process_ride_coordinates`). So the two halves are found separately and
//! merged, each held to the same freshness window dispatch itself uses when
//! it searches for nearby drivers.

use chrono::{DateTime, Duration, Utc};
use db_store::Database;
use redis_store::{RedisConnectionPool, r_types::AppError};
use serde::Serialize;
use utils::collections::{FxHashMap, FxHashSet};

use crate::cache::read_writer::{
    drivers_in_location_buckets, drivers_last_locations,
};
use crate::dispatch::dispatch::DriverPoolManager;
use crate::helper::create_bucket_key;
use crate::queries::admin::drivers::AdminDrivers;
use crate::types::{DriverId, DriverLocation, TimeStamp};

/// The drainer's `map_size` and `nearby_driver_threshold` (`main.rs`), which
/// `find_nearest_driver` also searches with.
const BUCKET_SECS: i64 = 30;
const RECENT_BUCKETS: i64 = 4;

/// How long after its last ping a driver still counts as online.
pub const PRESENCE_WINDOW: Duration =
    Duration::seconds(BUCKET_SECS * RECENT_BUCKETS);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    /// In the dispatch pool, waiting for work.
    Available,
    /// Holding a ride offer they have not yet answered.
    OfferPending,
    /// Between accepting a ride and it ending.
    OnTrip,
}

#[derive(Debug, Clone)]
pub struct OnlineDriver {
    pub driver_id: String,
    pub availability: Availability,
    /// The last fix the server received, if one is cached.
    pub location: Option<DriverLocation>,
}

/// Every driver who, as of `now`, either pinged recently while in the
/// dispatch pool or pinged recently while on a ride.
///
/// Pool membership alone is not enough: an app that dies without calling
/// `go_offline` stays in the pool indefinitely. A recent ping alone is not
/// enough either, since the location endpoint accepts pings from drivers who
/// are offline.
pub async fn online_drivers(
    redis: &RedisConnectionPool,
    pool: &DriverPoolManager,
    db: &Database,
    now: DateTime<Utc>,
) -> Result<Vec<OnlineDriver>, AppError> {
    let bucket_key = create_bucket_key(BUCKET_SECS, TimeStamp(now));
    let pinged: Vec<String> =
        drivers_in_location_buckets(redis, bucket_key, RECENT_BUCKETS)
            .await?
            .into_iter()
            .collect();
    let mut online: FxHashMap<String, Availability> = pool
        .online_members(&pinged)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .into_iter()
        .map(|(id, holding_offer)| {
            let availability = if holding_offer {
                Availability::OfferPending
            } else {
                Availability::Available
            };
            (id, availability)
        })
        .collect();

    let on_trip: FxHashSet<String> = db
        .on_trip_driver_ids()
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .into_iter()
        .collect();
    // Fetched for everyone at once: on-trip drivers need their ping to prove
    // presence, the rest need it for the map.
    let ids: Vec<DriverId> = on_trip
        .iter()
        .chain(online.keys().filter(|id| !on_trip.contains(*id)))
        .cloned()
        .map(DriverId)
        .collect();
    let last_pings = drivers_last_locations(redis, &ids).await?;
    let mut locations: FxHashMap<String, DriverLocation> = ids
        .into_iter()
        .zip(last_pings)
        .filter_map(|(DriverId(id), ping)| ping.map(|p| (id, p)))
        .collect();

    // A ride left in an active status by a crash would otherwise count its
    // driver as online forever. Records written before `received_at` existed
    // carry no server time and wait for the driver's next ping. The window
    // applies either side of `now`: the fix may have been stamped by another
    // API instance whose clock runs slightly ahead.
    for id in on_trip {
        let fresh = locations
            .get(&id)
            .and_then(|p| p.received_at)
            .is_some_and(|at| (now - at).abs() < PRESENCE_WINDOW);
        if fresh {
            online.insert(id, Availability::OnTrip);
        }
    }

    Ok(online
        .into_iter()
        .map(|(driver_id, availability)| OnlineDriver {
            location: locations.remove(&driver_id),
            driver_id,
            availability,
        })
        .collect())
}

pub async fn count_online_drivers(
    redis: &RedisConnectionPool,
    pool: &DriverPoolManager,
    db: &Database,
    now: DateTime<Utc>,
) -> Result<u64, AppError> {
    Ok(online_drivers(redis, pool, db, now).await?.len() as u64)
}
