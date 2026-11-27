//! Turns committed ride changes and tracking fixes into snapshots.
//!
//! Called from the handlers that already own each transition, after their
//! write is durable, and from the location update once a fix is stored. A
//! failure here is logged and never fails the caller: the reaper
//! (`jobs::ride_display_reaper`) republishes any status the display missed
//! and retries any lifecycle snapshot that did not reach the push gateway.

use std::str::FromStr;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use redis_store::r_types::AppError;
use utils::gen_strings::ulid_string;

use super::dispatch::{self, Outcome, Urgency};
use super::{
    RideFacts, Snapshot, TickDecision, TickState, TickTunables, TrackingFacts,
    Tunables, build, current_eta_secs, is_terminal, stage_of, store,
    tick_decision,
};
use crate::APIContext;
use crate::cache::read_writer::{get_driver_location_info, get_ride_info};
use crate::queries::ride::RideQueries;
use crate::schemas::ride_request::{self, RideRequestStatus};
use crate::types::{DriverId, DriverLocation, RideData, RideId, RideInfo};

/// Where snapshots are published for the realtime service to fan out to the
/// rider's stream. Pub/sub, so it costs nothing while nobody subscribes.
pub const RIDE_DISPLAY_CHANNEL: &str = "ride_display_snapshot_channel";

/// How long a rider whose app cannot render snapshots is left alone.
const SUPPRESS_SECS: i64 = 300;
const TICK_STATE_TTL_SECS: i64 = 2 * 60 * 60;
const RETRY_BASE_SECS: i64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A committed status change.
    Lifecycle,
    /// The driver reported arriving at the pickup.
    DriverArrived,
    /// A stored fix moved the estimate enough to tell the rider.
    Tracking { urgent: bool },
    /// The reaper found a status the display missed, or an owed delivery.
    Repair,
    /// The rider's app asked; nothing is pushed.
    Read,
}

impl Cause {
    fn must_deliver(self) -> bool {
        matches!(
            self,
            Cause::Lifecycle | Cause::DriverArrived | Cause::Repair
        )
    }

    fn as_str(self) -> &'static str {
        match self {
            Cause::Lifecycle => "lifecycle",
            Cause::DriverArrived => "driver_arrived",
            Cause::Tracking { .. } => "tracking",
            Cause::Repair => "repair",
            Cause::Read => "read",
        }
    }
}

fn tick_key(ride_id: &str) -> String {
    format!("ride::display::tick::{ride_id}")
}

fn tunables() -> Tunables {
    Tunables::default()
}

fn tick_tunables(ctx: &APIContext) -> TickTunables {
    let config = &ctx.config;
    TickTunables {
        eta_delta_secs: config.live_update_eta_delta_secs,
        min_interval_secs: config.live_update_min_interval_secs,
        heartbeat_secs: config.live_update_heartbeat_secs,
        urgent_delta_secs: config.live_update_urgent_delta_secs,
        urgent_min_interval_secs: config.live_update_urgent_min_interval_secs,
    }
}

/// The cached ride info and last fix, in the shape the estimate takes.
pub fn tracking_facts(
    info: &RideInfo,
    location: Option<&DriverLocation>,
) -> TrackingFacts {
    let (pickup, trip_line, to_pickup_line) = match info.ride_data.as_ref() {
        Some(RideData::Taxi {
            pickup_location,
            polyline,
            polyline_2,
        }) => (
            // Cached as (lat, lon); everything here is (lon, lat).
            Some((pickup_location.y(), pickup_location.x())),
            polyline.clone(),
            polyline_2.clone(),
        ),
        _ => (None, None, None),
    };
    TrackingFacts {
        position: location.map(|l| (l.location.lon.0, l.location.lat.0)),
        observed_at: location.and_then(|l| l.received_at),
        to_pickup_line,
        trip_line,
        pickup,
        pickup_duration_secs: info.estimated_pickup_time.filter(|d| *d > 0.0),
        pickup_distance_m: info
            .estimated_pickup_distance
            .map(|m| m.0)
            .filter(|d| *d > 0.0),
    }
}

async fn tracking_from_cache(
    ctx: &APIContext,
    ride_id: &str,
    driver_id: &str,
) -> TrackingFacts {
    let driver = DriverId(driver_id.to_owned());
    let Some(info) = get_ride_info(&ctx.redis, driver.clone()).await else {
        return TrackingFacts::default();
    };
    if info.ride_id.0 != ride_id {
        return TrackingFacts::default();
    }
    let location = get_driver_location_info(&ctx.redis, driver)
        .await
        .map(|l| l.position_info);
    tracking_facts(&info, location.as_ref())
}

fn facts_of(
    ride: &ride_request::Model,
    status: RideRequestStatus,
    rider_id: &str,
    driver_arrived: bool,
) -> RideFacts {
    RideFacts {
        ride_id: ride.id.clone(),
        rider_id: rider_id.to_owned(),
        driver_id: ride.driver_id.clone(),
        status,
        ride_created_at: ride.created_at,
        driver_arrived,
        trip_duration_secs: ride
            .estimated_duration
            .map(f64::from)
            .filter(|d| *d > 0.0),
    }
}

/// Assigns a revision, builds its snapshot and, unless the rider only asked
/// to read it, pushes it. `None` when the ride has no display to update: it
/// does not exist, or its terminal snapshot is already stored.
pub async fn publish(
    ctx: &APIContext,
    ride_id: &str,
    cause: Cause,
    tracking: Option<TrackingFacts>,
) -> Result<Option<Snapshot>, AppError> {
    let now = Utc::now();
    let arrived_at = (cause == Cause::DriverArrived).then_some(now);
    let Some(claim) =
        store::claim(&ctx.db, ride_id, arrived_at, cause.must_deliver())
            .await?
    else {
        return Ok(None);
    };
    let status =
        RideRequestStatus::from_str(&claim.seen_status).map_err(|_| {
            AppError::InternalError(format!(
                "unknown ride status {}",
                claim.seen_status
            ))
        })?;
    let Some(ride) =
        ctx.db.get_ride_request_by_id(&RideId(ride_id.to_owned())).await?
    else {
        return Ok(None);
    };

    let facts = facts_of(
        &ride,
        status,
        &claim.rider_id,
        claim.driver_arrived_at.is_some(),
    );
    let stage = stage_of(status, facts.driver_arrived);
    let on_ride = !claim.terminal && status != RideRequestStatus::New;

    let driver = if !on_ride {
        None
    } else if claim.assignment_id.as_deref() == Some(ride.driver_id.as_str())
        && claim.driver_display.is_some()
    {
        claim.driver_display.clone()
    } else {
        let display = store::driver_display(&ctx.db, &ride.driver_id).await?;
        if let Some(display) = &display {
            store::set_assignment(&ctx.db, ride_id, &ride.driver_id, display)
                .await?;
        }
        display
    };

    let tracking = match tracking {
        Some(tracking) => tracking,
        None if on_ride => {
            tracking_from_cache(ctx, ride_id, &ride.driver_id).await
        }
        None => TrackingFacts::default(),
    };

    let snapshot = build(
        claim.revision,
        ulid_string(),
        now,
        &facts,
        &tracking,
        driver,
        &tunables(),
    );
    tracing::info!(
        tag = "ride_display_generated",
        ride_id,
        revision = snapshot.revision,
        stage = ?stage,
        cause = cause.as_str(),
        has_eta = snapshot.estimated_arrival_at.is_some(),
        "Ride display snapshot generated"
    );

    if cause == Cause::Read {
        return Ok(Some(snapshot));
    }

    let urgency = if snapshot.terminal {
        Urgency::Terminal
    } else {
        match cause {
            Cause::Tracking { urgent: true } => Urgency::RoutineUrgent,
            Cause::Tracking { urgent: false } => Urgency::Routine,
            _ => Urgency::Lifecycle,
        }
    };
    let suppressed = deliver(ctx, &snapshot, urgency).await;
    remember_tick(ctx, &snapshot, &facts, now, urgency, suppressed).await;

    if let Err(err) =
        ctx.redis.publish_message(RIDE_DISPLAY_CHANNEL, &snapshot).await
    {
        tracing::debug!(
            tag = "ride_display_realtime",
            ride_id,
            error = %err,
            "Could not publish the snapshot for the realtime service"
        );
    }
    Ok(Some(snapshot))
}

/// Pushes `snapshot` and records the result in the delivery ledger. Returns
/// whether the rider's app cannot take these pushes at all.
async fn deliver(
    ctx: &APIContext,
    snapshot: &Snapshot,
    urgency: Urgency,
) -> bool {
    let ride_id = snapshot.ride_id.as_str();
    match dispatch::send(ctx, snapshot, urgency).await {
        Ok(outcome) => {
            if let Err(err) =
                store::mark_dispatched(&ctx.db, ride_id, snapshot.revision)
                    .await
            {
                tracing::error!(
                    tag = "ride_display_ledger",
                    ride_id,
                    error = %err,
                    "Could not record a dispatched snapshot"
                );
            }
            match outcome {
                Outcome::Sent => {
                    tracing::info!(
                        tag = "ride_display_dispatched",
                        ride_id,
                        revision = snapshot.revision,
                        urgency = urgency.as_str(),
                        "Ride display snapshot handed to the push gateway"
                    );
                    false
                }
                Outcome::NotEligible(reason) => {
                    tracing::debug!(
                        tag = "ride_display_skipped",
                        ride_id,
                        reason,
                        "Rider gets no ride display pushes"
                    );
                    true
                }
            }
        }
        Err(err) => {
            let attempts =
                store::mark_failed(&ctx.db, ride_id, RETRY_BASE_SECS)
                    .await
                    .unwrap_or(None);
            let abandoned = attempts.is_some_and(|a| {
                a >= ctx.config.live_update_max_dispatch_attempts
            });
            if abandoned {
                tracing::error!(
                    tag = "ride_display_dispatch_abandoned",
                    ride_id,
                    revision = snapshot.revision,
                    attempts,
                    error = %err,
                    "Gave up delivering a ride display snapshot"
                );
            } else {
                tracing::warn!(
                    tag = "ride_display_dispatch_failed",
                    ride_id,
                    revision = snapshot.revision,
                    urgency = urgency.as_str(),
                    owed = attempts.is_some(),
                    error = %err,
                    "Could not hand a ride display snapshot to the push gateway"
                );
            }
            false
        }
    }
}

async fn remember_tick(
    ctx: &APIContext,
    snapshot: &Snapshot,
    facts: &RideFacts,
    now: DateTime<Utc>,
    urgency: Urgency,
    suppressed: bool,
) {
    let key = tick_key(&snapshot.ride_id);
    if snapshot.phase.is_none() {
        let _ = ctx.redis.delete_key(&key).await;
        return;
    }
    let now_ms = now.timestamp_millis();
    let eta = snapshot
        .estimated_arrival_at
        .zip(snapshot.location_observed_at)
        .map(|(arrival, observed)| (arrival - observed) / 1000);
    let previous: Option<TickState> =
        ctx.redis.get_key(&key).await.ok().flatten();
    let (last_urgent_ms, last_urgent_eta_secs) = if urgency.high_priority() {
        (now_ms, eta)
    } else {
        previous
            .map(|p| (p.last_urgent_ms, p.last_urgent_eta_secs))
            .unwrap_or((now_ms, eta))
    };
    let state = TickState {
        last_sent_ms: now_ms,
        last_eta_secs: eta,
        last_urgent_ms,
        last_urgent_eta_secs,
        suppressed_until_ms: if suppressed {
            now_ms + SUPPRESS_SECS * 1000
        } else {
            0
        },
        driver_arrived: facts.driver_arrived,
        trip_duration_secs: facts.trip_duration_secs,
    };
    let _ = ctx.redis.set_key(&key, state, TICK_STATE_TTL_SECS).await;
}

fn log_failure(ride_id: &str, cause: Cause, err: &AppError) {
    tracing::error!(
        tag = "ride_display_generation_failed",
        ride_id,
        cause = cause.as_str(),
        error = %err,
        "Could not publish a ride display snapshot; the reaper will repair it"
    );
}

/// A committed status change. Returns at once; the work runs in the
/// background so the handler is not slowed.
pub fn lifecycle(ctx: &Arc<APIContext>, ride_id: &str) {
    spawn(ctx, ride_id, Cause::Lifecycle);
}

fn spawn(ctx: &Arc<APIContext>, ride_id: &str, cause: Cause) {
    if !ctx.config.live_updates_enabled {
        return;
    }
    let ctx = ctx.clone();
    let ride_id = ride_id.to_owned();
    tokio::spawn(async move {
        if let Err(err) = publish(&ctx, &ride_id, cause, None).await {
            log_failure(&ride_id, cause, &err);
        }
    });
}

/// The driver reported arriving. Awaited, so the arrival is stored before the
/// caller tells anyone else about it.
pub async fn driver_arrived(ctx: &APIContext, ride_id: &str) {
    if !ctx.config.live_updates_enabled {
        return;
    }
    if let Err(err) = publish(ctx, ride_id, Cause::DriverArrived, None).await {
        log_failure(ride_id, Cause::DriverArrived, &err);
    }
}

/// A fix was stored for a driver on a ride. Cheap unless a snapshot is due:
/// one Redis read and the estimate arithmetic.
pub async fn tracking_tick(
    ctx: &Arc<APIContext>,
    info: &RideInfo,
    location: &DriverLocation,
) {
    if !ctx.config.live_updates_enabled
        || !RideRequestStatus::ON_TRIP.contains(&info.ride_status)
    {
        return;
    }
    let ride_id = info.ride_id.0.as_str();
    let key = tick_key(ride_id);
    let state: Option<TickState> = ctx.redis.get_key(&key).await.ok().flatten();
    let now = Utc::now();
    let now_ms = now.timestamp_millis();
    let tracking = tracking_facts(info, Some(location));
    let facts = RideFacts {
        ride_id: ride_id.to_owned(),
        rider_id: String::new(),
        driver_id: location.driver_id.0.clone(),
        status: info.ride_status,
        ride_created_at: now,
        driver_arrived: state.is_some_and(|s| s.driver_arrived),
        trip_duration_secs: state.and_then(|s| s.trip_duration_secs),
    };
    let eta = current_eta_secs(&facts, &tracking, now, &tunables());
    let TickDecision::Send { urgent } =
        tick_decision(state.as_ref(), now_ms, eta, &tick_tunables(ctx))
    else {
        return;
    };

    // Claim the slot before the work starts, so the next fix, a couple of
    // seconds away, does not send a second snapshot alongside this one.
    if let Some(mut claimed) = state {
        claimed.last_sent_ms = now_ms;
        let _ = ctx.redis.set_key(&key, claimed, TICK_STATE_TTL_SECS).await;
    }
    let ctx = ctx.clone();
    let ride_id = ride_id.to_owned();
    tokio::spawn(async move {
        let cause = Cause::Tracking { urgent };
        if let Err(err) = publish(&ctx, &ride_id, cause, Some(tracking)).await {
            log_failure(&ride_id, cause, &err);
        }
    });
}

/// The rider's current snapshot, for the app to recover with. `None` means
/// the rider has no ride to show, which is itself the answer that clears a
/// stale display.
pub async fn read_for_rider(
    ctx: &APIContext,
    rider_id: &str,
) -> Result<Option<Snapshot>, AppError> {
    let Some(ride) = ctx
        .db
        .find_active_ride(rider_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
    else {
        return Ok(None);
    };
    if ride.customer_id != rider_id {
        return Ok(None);
    }
    publish(ctx, &ride.id, Cause::Read, None).await
}

/// What Share my trip shows for a ride: its stage and the display's figures.
/// Read only: no revision is taken and nothing is pushed.
pub async fn share_facts(
    ctx: &APIContext,
    ride_id: &str,
) -> Result<Option<(super::Stage, crate::safety::share::DisplayFacts)>, AppError>
{
    let Some(ride) =
        ctx.db.get_ride_request_by_id(&RideId(ride_id.to_owned())).await?
    else {
        return Ok(None);
    };
    let arrived = store::driver_arrived(&ctx.db, ride_id)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;
    let facts =
        facts_of(&ride, ride.request_status, &ride.customer_id, arrived);
    let tracking = tracking_from_cache(ctx, ride_id, &ride.driver_id).await;
    let snapshot = build(
        0,
        String::new(),
        Utc::now(),
        &facts,
        &tracking,
        None,
        &tunables(),
    );
    Ok(Some((
        snapshot.stage,
        crate::safety::share::DisplayFacts {
            progress: snapshot.progress.map(|p| p.fraction),
            estimated_arrival_at: snapshot.estimated_arrival_at,
            eta_fresh_until: snapshot.eta_fresh_until,
            location_observed_at: snapshot.location_observed_at,
        },
    )))
}

/// One ride the reaper flagged. A live ride gets a fresh snapshot; an ended
/// one whose terminal snapshot never reached the gateway has it sent again
/// under the revision it already holds.
pub async fn repair(ctx: &APIContext, ride_id: &str) -> Result<(), AppError> {
    if publish(ctx, ride_id, Cause::Repair, None).await?.is_some() {
        return Ok(());
    }
    let Some(row) = store::load(&ctx.db, ride_id).await? else {
        return Ok(());
    };
    if !row.terminal || row.dispatched_revision >= row.must_deliver_revision {
        return Ok(());
    }
    let Some(ride) =
        ctx.db.get_ride_request_by_id(&RideId(ride_id.to_owned())).await?
    else {
        return Ok(());
    };
    let status = row
        .seen_status
        .as_deref()
        .and_then(|s| RideRequestStatus::from_str(s).ok())
        .filter(|s| is_terminal(*s))
        .unwrap_or(ride.request_status);
    if !is_terminal(status) {
        return Ok(());
    }
    let snapshot = build(
        row.revision,
        ulid_string(),
        Utc::now(),
        &facts_of(&ride, status, &row.rider_id, true),
        &TrackingFacts::default(),
        None,
        &tunables(),
    );
    deliver(ctx, &snapshot, Urgency::Terminal).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        GeoPoint, Latitude, Longitude, Meters, TimeStamp, VehicleCategory,
    };

    #[test]
    fn cached_ride_info_is_read_as_lon_lat() {
        let info = RideInfo {
            ride_id: RideId("r".into()),
            ride_status: RideRequestStatus::Accepted,
            ride_data: Some(RideData::Taxi {
                // (lat, lon), as accept caches it.
                pickup_location: (-1.28, 36.82).into(),
                polyline: Some(vec![(36.82, -1.28), (36.80, -1.30)]),
                polyline_2: Some(vec![(36.85, -1.25), (36.82, -1.28)]),
            }),
            estimated_pickup_time: Some(0.0),
            estimated_pickup_distance: Some(Meters(4200.0)),
            created_at: TimeStamp(Utc::now()),
            vehicle_category: VehicleCategory::Standard,
            pickup_fare: None,
        };
        let received = Utc::now();
        let location = DriverLocation {
            timestamp: TimeStamp(received),
            location: GeoPoint {
                lat: Latitude(-1.25),
                lon: Longitude(36.85),
            },
            distance: None,
            driver_id: DriverId("d".into()),
            vehicle_category: VehicleCategory::Standard,
            received_at: Some(received),
            accuracy_m: None,
            heading: None,
        };
        let facts = tracking_facts(&info, Some(&location));
        assert_eq!(facts.pickup, Some((36.82, -1.28)));
        assert_eq!(facts.position, Some((36.85, -1.25)));
        assert_eq!(facts.observed_at, Some(received));
        assert_eq!(facts.to_pickup_line.unwrap()[0], (36.85, -1.25));
        assert_eq!(facts.trip_line.unwrap()[1], (36.80, -1.30));
        // A routed duration of zero means "not known".
        assert_eq!(facts.pickup_duration_secs, None);
        assert_eq!(facts.pickup_distance_m, Some(4200.0));
    }

    #[test]
    fn only_changes_the_rider_must_see_are_owed_a_delivery() {
        assert!(Cause::Lifecycle.must_deliver());
        assert!(Cause::DriverArrived.must_deliver());
        assert!(Cause::Repair.must_deliver());
        assert!(!Cause::Tracking { urgent: true }.must_deliver());
        assert!(!Cause::Read.must_deliver());
    }
}
