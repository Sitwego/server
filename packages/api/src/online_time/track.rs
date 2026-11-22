//! Recording transitions from the handlers that cause them.
//!
//! Each hook runs after the handler's own write is durable and never fails it:
//! an error is logged and the reaper reconciles the intervals from ride status
//! later. Server time is used throughout; client-supplied timestamps are not.

use chrono::Utc;
use tracing::{error, info};

use crate::APIContext;
use crate::online_time::{Activity, RideOutcome, SessionEnd};
use crate::queries::online_tracking::{
    At, OfflineOutcome, OnlineTrackingQueries,
};

pub async fn went_online(ctx: &APIContext, driver_id: &str) {
    if let Err(err) =
        ctx.db.tracking_go_online(driver_id, At::observed(Utc::now())).await
    {
        error!(tag = "online_time", driver_id, error = ?err, "failed to open session");
    }
}

pub async fn went_offline(
    ctx: &APIContext,
    driver_id: &str,
    reason: SessionEnd,
) {
    match ctx
        .db
        .tracking_go_offline(driver_id, reason, At::observed(Utc::now()))
        .await
    {
        Ok(OfflineOutcome::Deferred) => info!(
            tag = "online_time",
            driver_id,
            reason = reason.as_str(),
            "offline deferred until the open ride ends"
        ),
        Ok(_) => {}
        Err(err) => error!(
            tag = "online_time",
            driver_id,
            error = ?err,
            "failed to end session"
        ),
    }
}

pub async fn ride_progressed(
    ctx: &APIContext,
    driver_id: &str,
    ride_id: &str,
    target: Activity,
) {
    if let Err(err) = ctx
        .db
        .tracking_ride_progress(
            driver_id,
            ride_id,
            target,
            At::observed(Utc::now()),
        )
        .await
    {
        error!(
            tag = "online_time",
            driver_id,
            ride_id,
            target = target.as_str(),
            error = ?err,
            "failed to record ride progress"
        );
    }
}

/// Records the ride ending and puts the driver back in the dispatch pool,
/// unless they asked to go offline during it or had no open session (an
/// offline driver whose untracked ride an admin closed, say).
///
/// If tracking fails the driver is re-pooled anyway: a driver silently left
/// out of dispatch loses work, while a wrongly re-pooled one only has to tap
/// "go offline" again.
pub async fn ride_ended(
    ctx: &APIContext,
    driver_id: &str,
    ride_id: &str,
    outcome: RideOutcome,
) {
    let stay_online = match ctx
        .db
        .tracking_ride_ended(
            driver_id,
            ride_id,
            outcome,
            At::observed(Utc::now()),
        )
        .await
    {
        Ok(result) => result.stay_online,
        Err(err) => {
            error!(
                tag = "online_time",
                driver_id,
                ride_id,
                error = ?err,
                "failed to record ride end; re-pooling the driver"
            );
            true
        }
    };
    if !stay_online {
        info!(
            tag = "online_time",
            driver_id, ride_id, "ride ended; driver stays offline"
        );
        return;
    }
    if let Err(err) = ctx.driver_pool_manager.add_driver(driver_id, 1.0).await {
        error!(
            tag = "online_time",
            driver_id,
            error = ?err,
            "failed to re-add driver to pool after ride ended"
        );
    }
}
