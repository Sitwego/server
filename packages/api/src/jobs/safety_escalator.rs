//! The safety escalation sweep, every 15 seconds.
//!
//! Pages tier 1 for any `open` incident that has not been paged yet (the
//! immediate page after an alert normally does that; this repairs it if that
//! task died or the page failed), then tier 2 and tier 3 as the incident stays
//! unacknowledged past the configured timings, and repeats until someone
//! acknowledges. It also checks whether page calls were answered and reminds
//! on-call of acknowledged incidents that have gone quiet. The rules live in
//! `crate::safety::schedule`, and `crate::safety::paging` applies them.

use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::APIContext;
use crate::safety::paging;

/// How long one sweep may spend asking whether calls were answered.
const ANSWER_CHECK_LIMIT: Duration = Duration::from_secs(8);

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
                // Answers first: an unanswered call decides who is next.
                // Bounded, so a slow provider cannot hold up escalation;
                // whatever is left is read on the next sweep.
                if tokio::time::timeout(
                    ANSWER_CHECK_LIMIT,
                    paging::check_answers(&ctx),
                )
                .await
                .is_err()
                {
                    warn!(
                        tag = "safety",
                        "Reading page calls back took too long; will retry"
                    );
                }
                // Side by side, so neither waits for the other's calls.
                tokio::join!(
                    paging::escalate(&ctx, None),
                    paging::escalate_cases(&ctx, None),
                );
                paging::remind_stalled(&ctx).await;
                paging::escalate_overdue_cases(&ctx).await;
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
