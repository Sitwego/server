//! The online-session sweep, every 30 seconds.
//!
//! For each open session it:
//! - advances the durable `last_seen_at` from the driver's cached location;
//! - ends an AVAILABLE session whose pings have been gone longer than
//!   `online_session_grace_secs`, at the last ping (inferred), and takes the
//!   driver out of dispatch, since nothing else ever prunes the pool;
//! - flags a ride interval whose pings have gone quiet, and clears the flag
//!   when they return. A ride is never completed or cancelled for this;
//! - repairs intervals whose ride status has moved on without the hook being
//!   recorded, at the ride's `updated_at` (inferred);
//! - opens a session, from now, for a driver who is online by the presence
//!   definition (in the pool and pinging) but has none: drivers already
//!   online when tracking shipped, and any whose `go-online` hook failed.
//!
//! Every write re-checks under the session lock, so overlapping runs on
//! several instances are harmless.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use db_store::Database;
use redis_store::RedisConnectionPool;
use redis_store::r_types::AppError;
use tracing::{error, info, warn};

use crate::APIContext;
use crate::cache::read_writer::drivers_last_locations;
use crate::dispatch::dispatch::DriverPoolManager;
use crate::dispatch::presence::{PRESENCE_WINDOW, online_drivers};
use crate::online_time::{Activity, Progress, RideOutcome};
use crate::queries::online_tracking::{
    At, IntervalRow, OnlineTrackingQueries, RideStatusRow, SessionRow,
};
use crate::schemas::ride_request::RideRequestStatus;
use crate::types::DriverId;

/// How long a ride status must have stood before the sweep acts on it, so it
/// never races the handler that wrote it and is about to record it.
const SETTLE: Duration = Duration::seconds(60);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sweep {
    pub stale_closed: usize,
    pub gaps_flagged: usize,
    pub gaps_cleared: usize,
    pub reconciled: usize,
    pub adopted: usize,
    /// Drivers whose step failed this run. Each is logged and the sweep moves
    /// on, so one bad row never stops the others from being swept.
    pub failed: usize,
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("*/30 * * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let grace =
                    Duration::seconds(ctx.config.online_session_grace_secs);
                let swept = run_once(
                    &ctx.db,
                    &ctx.redis,
                    &ctx.driver_pool_manager,
                    grace,
                    Utc::now(),
                )
                .await;
                if let Err(err) = swept {
                    error!(tag = "online_time", error = ?err, "session sweep failed");
                }
            })
        }))
        .build()?;

    scheduler.add(job).await?;
    info!(
        tag = "online_time",
        "Online session reaper scheduled (every 30 seconds)"
    );
    Ok(())
}

pub async fn run_once(
    db: &Database,
    redis: &RedisConnectionPool,
    pool: &DriverPoolManager,
    grace: Duration,
    now: DateTime<Utc>,
) -> Result<Sweep, AppError> {
    let mut sweep = Sweep::default();
    let open = db.tracking_open_sessions().await?;
    for driver in online_drivers(redis, pool, db, now).await? {
        if open.iter().any(|(s, _)| s.driver_id == driver.driver_id) {
            continue;
        }
        match db.tracking_adopt(&driver.driver_id, At::observed(now)).await {
            Ok(true) => {
                info!(
                    tag = "online_time",
                    driver_id = driver.driver_id,
                    "online without a session; adopted"
                );
                sweep.adopted += 1;
            }
            Ok(false) => {}
            Err(err) => {
                error!(tag = "online_time", driver_id = driver.driver_id, error = ?err, "failed to adopt online driver");
                sweep.failed += 1;
            }
        }
    }
    if open.is_empty() {
        return Ok(sweep);
    }

    let ids: Vec<DriverId> = open
        .iter()
        .map(|(session, _)| DriverId(session.driver_id.clone()))
        .collect();
    let fixes = drivers_last_locations(redis, &ids).await?;
    let seen: Vec<DateTime<Utc>> = open
        .iter()
        .zip(&fixes)
        .map(|((session, _), fix)| {
            let received = fix
                .as_ref()
                .and_then(|fix| fix.received_at)
                .map(|at| at.min(now));
            received.map_or(session.last_seen_at.to_utc(), |at| {
                at.max(session.last_seen_at.to_utc())
            })
        })
        .collect();
    let touched: Vec<(String, DateTime<Utc>)> = open
        .iter()
        .zip(&seen)
        .filter(|((session, _), seen)| **seen > session.last_seen_at.to_utc())
        .map(|((session, _), seen)| (session.id.clone(), *seen))
        .collect();
    db.tracking_touch_last_seen(&touched).await?;

    let ride_ids: Vec<String> = open
        .iter()
        .filter_map(|(_, interval)| interval.as_ref()?.ride_request_id.clone())
        .collect();
    let ride_statuses = db.tracking_ride_statuses(&ride_ids).await?;
    let available_drivers: Vec<String> = open
        .iter()
        .filter(|(_, interval)| {
            interval.as_ref().is_none_or(|i| i.ride_request_id.is_none())
        })
        .map(|(session, _)| session.driver_id.clone())
        .collect();
    let active_rides = db.tracking_active_rides(&available_drivers).await?;

    for ((session, interval), seen) in open.iter().zip(seen) {
        let driver_id = session.driver_id.as_str();
        let swept = sweep_session(
            db,
            pool,
            grace,
            now,
            session,
            interval.as_ref(),
            seen,
            &ride_statuses,
            &active_rides,
            &mut sweep,
        )
        .await;
        if let Err(err) = swept {
            error!(tag = "online_time", driver_id, error = ?err, "failed to sweep session");
            sweep.failed += 1;
        }
    }
    Ok(sweep)
}

/// One open session's step of the sweep. An error here is that driver's
/// alone: the caller logs it and moves on to the next session.
#[allow(clippy::too_many_arguments)]
async fn sweep_session(
    db: &Database,
    pool: &DriverPoolManager,
    grace: Duration,
    now: DateTime<Utc>,
    session: &SessionRow,
    interval: Option<&IntervalRow>,
    seen: DateTime<Utc>,
    ride_statuses: &[RideStatusRow],
    active_rides: &[RideStatusRow],
    sweep: &mut Sweep,
) -> Result<(), AppError> {
    let driver_id = session.driver_id.as_str();
    let quiet_for = now - seen;
    match interval.map(|i| (i, i.ride_request_id.as_deref())) {
        Some((interval, Some(ride_id))) => {
            let ride = ride_statuses.iter().find(|r| r.id == ride_id);
            let ended = ride.and_then(|ride| {
                let status = ride.status().ok()?;
                let moved_on = ride.driver_id != driver_id
                    || !RideRequestStatus::ON_TRIP.contains(&status);
                (moved_on && now - ride.updated_at.to_utc() > SETTLE).then(
                    || {
                        let outcome = if status == RideRequestStatus::Completed
                        {
                            RideOutcome::Completed
                        } else {
                            RideOutcome::Canceled
                        };
                        (outcome, ride.updated_at.to_utc())
                    },
                )
            });
            if let Some((outcome, at)) = ended {
                warn!(
                    tag = "online_time",
                    driver_id,
                    ride_id,
                    "ride ended without its end being tracked; reconciling"
                );
                let result = db
                    .tracking_ride_ended(
                        driver_id,
                        ride_id,
                        outcome,
                        At::inferred(at),
                    )
                    .await?;
                if !result.stay_online
                    && let Err(err) = pool.remove_driver(driver_id).await
                {
                    error!(tag = "online_time", driver_id, error = ?err, "failed to remove driver from pool");
                }
                sweep.reconciled += 1;
                return Ok(());
            }
            let quiet = quiet_for > PRESENCE_WINDOW;
            if quiet && interval.gap_detected_at.is_none() {
                db.tracking_set_gap(interval.id, Some(now)).await?;
                sweep.gaps_flagged += 1;
            } else if !quiet && interval.gap_detected_at.is_some() {
                db.tracking_set_gap(interval.id, None).await?;
                sweep.gaps_cleared += 1;
            }
        }
        _ => {
            let held = active_rides.iter().find(|r| r.driver_id == driver_id);
            let target = held.and_then(|ride| {
                let state = Activity::for_ride_status(ride.status().ok()?)?;
                (now - ride.updated_at.to_utc() > SETTLE)
                    .then_some((ride, state))
            });
            if let Some((ride, state)) = target {
                let progress = db
                    .tracking_ride_progress(
                        driver_id,
                        &ride.id,
                        state,
                        At::inferred(ride.updated_at.to_utc()),
                    )
                    .await?;
                if let Progress::Advance { .. } = progress {
                    warn!(
                        tag = "online_time",
                        driver_id,
                        ride_id = ride.id,
                        "driver holds a ride the tracking missed; reconciled"
                    );
                    sweep.reconciled += 1;
                    return Ok(());
                }
                // Already recorded and closed: the ride's status is stale,
                // not a ride in progress. The driver is AVAILABLE as far as
                // the tracking goes, so a silent session still ends below.
            }
            if quiet_for > grace
                && db.tracking_close_stale(&session.id, seen).await?
            {
                info!(
                    tag = "online_time",
                    driver_id,
                    last_seen = %seen,
                    "no pings past the grace period; session ended"
                );
                if let Err(err) = pool.remove_driver(driver_id).await {
                    error!(tag = "online_time", driver_id, error = ?err, "failed to remove stale driver from pool");
                }
                sweep.stale_closed += 1;
            }
        }
    }
    Ok(())
}
