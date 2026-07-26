//! Periodic maintenance for promotion reservations.
//!
//! Two jobs in one sweep:
//!
//! 1. **Release abandoned reservations.** A `reserved` redemption holds
//!    campaign budget. Most are resolved by the ride completing or being
//!    cancelled, but dispatch has no terminal "no driver found" state — when a
//!    search simply finds nobody, nothing downstream ever fires. Without this
//!    sweep that budget would be held until the campaign expired (D6).
//!
//! 2. **Reconcile the denormalised counters.** `promotions.budget_spent` and
//!    `redemption_count` are maintained in the same transactions as the rows
//!    they summarise, so they should never disagree with them. If they ever do,
//!    a transaction boundary is wrong somewhere and money is being mis-counted;
//!    that is logged at error level for alerting rather than silently repaired,
//!    because a self-healing counter would hide the bug causing it.

use std::sync::Arc;

use tracing::{error, info, warn};

use crate::APIContext;
use crate::queries::promotions::{
    PromotionQueries, budget_reconciliation, find_stale_reservations,
};
use crate::schemas::promotion_redemptions::ReleaseReason;

/// One pass of the reaper. Returns how many reservations it released.
pub async fn run_once(ctx: &Arc<APIContext>) -> usize {
    let ttl = ctx.config.promotion_reservation_ttl_minutes;

    let stale = match find_stale_reservations(&ctx.db, ttl).await {
        Ok(stale) => stale,
        Err(err) => {
            error!(
                tag = "promotion_reaper",
                error = ?err,
                "Failed to scan for stale promotion reservations"
            );
            return 0;
        }
    };

    let mut released = 0usize;
    for redemption in &stale {
        match ctx
            .db
            .release_redemption_by_id(
                &redemption.id,
                ReleaseReason::ExpiredReservation,
            )
            .await
        {
            // `false` means someone else resolved it between the scan and now,
            // which is normal and not worth logging as a problem.
            Ok(true) => {
                released += 1;
                info!(
                    tag = "promotion_reaper",
                    redemption_id = %redemption.id,
                    promotion_id = %redemption.promotion_id,
                    ride_id = ?redemption.ride_id,
                    amount = redemption.estimated_discount,
                    "Released abandoned promotion reservation"
                );
            }
            Ok(false) => {}
            Err(err) => error!(
                tag = "promotion_reaper",
                redemption_id = %redemption.id,
                error = ?err,
                "Failed to release stale reservation; will retry next sweep"
            ),
        }
    }

    if released > 0 {
        warn!(
            tag = "promotion_reaper",
            released,
            scanned = stale.len(),
            ttl_minutes = ttl,
            "Reaper released abandoned reservations"
        );
    }

    reconcile(ctx).await;
    released
}

/// Compares each campaign's stored counters against its redemption rows.
/// Any drift is a bug in a transaction boundary, so it is reported loudly and
/// left uncorrected — the numbers are evidence.
async fn reconcile(ctx: &Arc<APIContext>) {
    let report = match budget_reconciliation(&ctx.db).await {
        Ok(report) => report,
        Err(err) => {
            error!(
                tag = "promotion_reaper",
                error = ?err,
                "Budget reconciliation query failed"
            );
            return;
        }
    };

    for drift in report.iter().filter(|d| d.is_drifted()) {
        error!(
            tag = "promotion_budget_drift",
            promotion_id = %drift.promotion_id,
            recorded_spent = drift.recorded_spent,
            actual_spent = drift.actual_spent,
            recorded_count = drift.recorded_count,
            actual_count = drift.actual_count,
            "CRITICAL: promotion counters disagree with redemption rows"
        );
    }
}

/// Registers the reaper on `scheduler`, every 5 minutes. No-op when the
/// promotions feature is disabled — there is nothing to reap.
pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    if !ctx.config.promotions_enabled {
        info!(
            tag = "promotion_reaper",
            "Promotions disabled; reaper not scheduled"
        );
        return Ok(());
    }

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
        tag = "promotion_reaper",
        "Promotion reservation reaper scheduled (every 5 minutes)"
    );
    Ok(())
}
