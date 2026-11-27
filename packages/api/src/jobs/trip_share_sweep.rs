//! Tidies Share my trip links.
//!
//! A link already stops working the moment its trip ends: every view checks.
//! This sweep revokes the ones nobody looked at since, so a driver's list is
//! right, and deletes links made more than 30 days ago. Runs whether or not
//! sharing is switched on.

use std::sync::Arc;

use tracing::{error, info};

use crate::APIContext;
use crate::queries::trip_shares;

const KEEP_DAYS: i32 = 30;

pub async fn run_once(ctx: &Arc<APIContext>) -> (u64, u64) {
    let revoked =
        trip_shares::revoke_ended(&ctx.db, None).await.unwrap_or_else(|err| {
            error!(tag = "trip_share_sweep", error = %err, "revoke failed");
            0
        });
    let deleted = trip_shares::delete_older_than(&ctx.db, KEEP_DAYS)
        .await
        .unwrap_or_else(|err| {
            error!(tag = "trip_share_sweep", error = %err, "delete failed");
            0
        });
    (revoked, deleted)
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("45 * * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move {
                run_once(&ctx).await;
            })
        }))
        .build()?;
    scheduler.add(job).await?;
    info!(
        tag = "trip_share_sweep",
        "Share link sweep scheduled (every minute)"
    );
    Ok(())
}
