//! Keeps ride display snapshots honest when a hook or a push was lost.
//!
//! The ride handlers publish a snapshot after each status change, but that
//! runs after the status is committed and is best-effort: the process can die
//! in between, and the push gateway can be down. Every few seconds this sweep
//! finds
//!
//! - rides whose stored status the display never caught up with, and
//! - lifecycle snapshots that never reached the gateway and whose retry is
//!   due (bounded by `LIVE_UPDATE_MAX_DISPATCH_ATTEMPTS`, with backoff),
//!
//! and republishes them. A repair always sends the ride's current state, so a
//! retry can never deliver an active snapshot for a ride that has ended.
//! A non-zero count is logged at warn: it means something upstream was missed.

use std::sync::Arc;

use tracing::{error, info, warn};

use crate::APIContext;
use crate::ride_display::{publish, store};

const BATCH: i64 = 200;
/// A finished ride's tombstone outlives any message still queued for it (the
/// longest push TTL is six hours).
const TOMBSTONE_DAYS: i32 = 7;

/// One pass. Returns how many rides were repaired.
pub async fn run_once(ctx: &Arc<APIContext>) -> usize {
    if !ctx.config.live_updates_enabled {
        return 0;
    }
    let rides = match store::needing_repair(
        &ctx.db,
        ctx.config.live_update_max_dispatch_attempts,
        BATCH,
    )
    .await
    {
        Ok(rides) => rides,
        Err(err) => {
            error!(
                tag = "ride_display_reaper",
                error = %err,
                "Failed to scan for ride displays needing repair"
            );
            return 0;
        }
    };
    let mut repaired = 0;
    for ride_id in &rides {
        match publish::repair(ctx, ride_id).await {
            Ok(()) => repaired += 1,
            Err(err) => error!(
                tag = "ride_display_reaper",
                ride_id,
                error = %err,
                "Failed to repair a ride display; will retry next sweep"
            ),
        }
    }
    if repaired > 0 {
        warn!(
            tag = "ride_display_reaper",
            repaired, "Repaired ride displays a hook or a push had missed"
        );
    }
    repaired
}

pub async fn purge_once(ctx: &Arc<APIContext>) {
    match store::delete_terminal_older_than(&ctx.db, TOMBSTONE_DAYS).await {
        Ok(0) => {}
        Ok(deleted) => info!(
            tag = "ride_display_reaper",
            deleted, "Deleted old ride display tombstones"
        ),
        Err(err) => error!(
            tag = "ride_display_reaper",
            error = %err,
            "Failed to delete old ride display tombstones"
        ),
    }
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    if !ctx.config.live_updates_enabled {
        info!(
            tag = "ride_display_reaper",
            "Ride display snapshots disabled (LIVE_UPDATES_ENABLED not set)"
        );
        return Ok(());
    }
    let sweep_ctx = ctx.clone();
    let sweep = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("*/10 * * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = sweep_ctx.clone();
            Box::pin(async move {
                run_once(&ctx).await;
            })
        }))
        .build()?;
    scheduler.add(sweep).await?;

    let purge = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("0 17 * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move {
                purge_once(&ctx).await;
            })
        }))
        .build()?;
    scheduler.add(purge).await?;

    info!(
        tag = "ride_display_reaper",
        "Ride display repair sweep scheduled (every 10 seconds)"
    );
    Ok(())
}
