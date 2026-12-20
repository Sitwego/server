//! Deletes Standby checks and alerts older than 90 days. Runs whether or not
//! Standby is switched on.

use std::sync::Arc;

use chrono::{TimeDelta, Utc};
use tracing::{error, info};

use crate::APIContext;
use crate::queries::standby_alerts;

const KEEP: TimeDelta = TimeDelta::days(90);

pub async fn run_once(ctx: &Arc<APIContext>) {
    match standby_alerts::delete_before(&ctx.db, Utc::now() - KEEP).await {
        Ok(deleted) => info!(tag = "standby_retention", deleted),
        Err(err) => {
            error!(tag = "standby_retention", error = %err, "delete failed");
        }
    }
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("0 40 3 * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move { run_once(&ctx).await })
        }))
        .build()?;
    scheduler.add(job).await?;
    Ok(())
}
