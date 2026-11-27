//! Closes route deviations on trips that are over.
//!
//! A deviation ends when the driver is back on the route, but a trip can also
//! end off it: completed, cancelled by anyone, or abandoned. Rather than hook
//! every way a trip ends, this sweep closes open deviations whose trip is no
//! longer in progress, as of the last fix known to be off the route. Runs
//! whether or not detection is on, so turning it off leaves nothing open.

use std::sync::Arc;

use tracing::{error, info};

use crate::APIContext;
use crate::queries::route_deviations;

pub async fn run_once(ctx: &Arc<APIContext>) -> u64 {
    match route_deviations::close_finished_rides(&ctx.db).await {
        Ok(closed) => closed,
        Err(err) => {
            error!(tag = "route_deviation_sweep", error = %err, "sweep failed");
            0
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
        .with_schedule("30 * * * * *")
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
        tag = "route_deviation_sweep",
        "Route deviation sweep scheduled (every minute)"
    );
    Ok(())
}
