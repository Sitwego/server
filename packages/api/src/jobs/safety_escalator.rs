//! The safety escalation sweep, every 15 seconds.
//!
//! Pages tier 1 for any `open` incident that has not been paged yet (the
//! immediate page after an alert normally does that; this repairs it if that
//! task died or the SMS failed), then tier 2 and tier 3 as the incident stays
//! unacknowledged past the configured timings. All of the rules live in
//! `crate::safety::paging`.

use std::sync::Arc;

use tracing::info;

use crate::APIContext;
use crate::safety::paging;

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    if !ctx.config.safety_incidents_enabled {
        info!(
            tag = "safety",
            "Safety incidents disabled; escalator not scheduled"
        );
        return Ok(());
    }

    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("*/15 * * * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move {
                paging::escalate(&ctx, None).await;
            })
        }))
        .build()?;

    scheduler.add(job).await?;
    info!(
        tag = "safety",
        "Safety escalator scheduled (every 15 seconds)"
    );
    Ok(())
}
