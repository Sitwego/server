//! Periodic maintenance for ride chat.
//!
//! Two jobs in one sweep:
//!
//! 1. **Retention.** Chat content is personal data under Kenya's Data
//!    Protection Act. Conversations closed more than `CHAT_RETENTION_DAYS`
//!    (default 90) ago are deleted, messages included.
//!
//! 2. **Repair.** The ride handlers close a ride's conversation when the trip
//!    starts, the ride ends or it changes driver, but those side effects run
//!    after the status write and are best-effort. A conversation left open
//!    past pickup would let the two people keep writing, so the sweep closes
//!    any open conversation whose ride is past pickup (`ride_ended`) or is
//!    held by another driver (`reassigned`), and tells live sessions. A non-zero
//!    count is logged at warn: it means a hook was missed and is worth finding.

use std::sync::Arc;

use tracing::{error, info, warn};

use crate::APIContext;
use crate::chat::frames::CloseReason;
use crate::chat::lifecycle::announce_closed;
use crate::queries::ride_chat::{ConversationRow, RideChatQueries};

/// What one sweep did.
#[derive(Debug, Default)]
pub struct Sweep {
    pub deleted: u64,
    pub repaired: Vec<ConversationRow>,
}

/// One pass of the sweep.
pub async fn run_once(ctx: &Arc<APIContext>) -> Sweep {
    let mut sweep = Sweep::default();

    match ctx.db.chat_delete_closed_before(ctx.config.chat_retention_days).await
    {
        Ok(deleted) => {
            sweep.deleted = deleted;
            if deleted > 0 {
                info!(
                    tag = "chat_retention",
                    deleted,
                    retention_days = ctx.config.chat_retention_days,
                    "Deleted ride chats past retention"
                );
            }
        }
        Err(err) => error!(
            tag = "chat_retention",
            error = ?err,
            "Failed to delete expired ride chats; will retry next sweep"
        ),
    }

    match ctx.db.chat_close_orphaned().await {
        Ok(repaired) => {
            for conv in &repaired {
                warn!(
                    tag = "chat_repair",
                    conversation_id = %conv.id,
                    ride_id = %conv.ride_id,
                    reason = ?conv.close_reason,
                    "Closed a conversation a ride transition left open"
                );
                let reason =
                    conv.close_reason().unwrap_or(CloseReason::RideEnded);
                announce_closed(ctx, conv, reason).await;
            }
            sweep.repaired = repaired;
        }
        Err(err) => error!(
            tag = "chat_repair",
            error = ?err,
            "Failed to close orphaned conversations; will retry next sweep"
        ),
    }

    sweep
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    let retention_days = ctx.config.chat_retention_days;
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("0 */5 * * * *")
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
        tag = "chat_retention",
        retention_days,
        "Ride chat retention and repair sweep scheduled (every 5 minutes)"
    );
    Ok(())
}
