//! Resolves payouts whose result callback never arrived.
//!
//! A payout sits in `requested`/`acked` with the driver's money already debited
//! and its fate unknown. Usually the result callback lands within seconds. When
//! it does not — a dropped delivery, a callback endpoint that was down, a
//! Safaricom hiccup — nothing else in the system will ever resolve it, and the
//! driver is left with money that is neither in their wallet nor on their
//! phone.
//!
//! **This job never decides an outcome by itself.** "We did not hear back" and
//! "it did not happen" are different statements, and treating the first as the
//! second is how a driver gets paid twice: reverse the debit, driver withdraws
//! again, and then the original payment lands. So the job *asks* — it fires the
//! Transaction Status API (already implemented for exactly this class of
//! question) and applies whatever M-Pesa says. A payout it cannot resolve stays
//! in flight and is logged for a human, which is the safe direction: the
//! driver's money is delayed rather than duplicated.

use std::sync::Arc;

use payment::mpesa::{
    mpesa_instance::MpesaInstance, transaction_status::IdentifierType,
};
use tracing::{error, info, warn};
use url::Url;

use crate::APIContext;
use crate::queries::payouts::PayoutQueries;

/// How many stale payouts one pass will ask about. Each is a network call to
/// Safaricom, so the sweep is bounded rather than unbounded.
const BATCH: u64 = 25;

/// One pass. Returns how many payouts it asked M-Pesa about.
pub async fn run_once(ctx: &Arc<APIContext>) -> usize {
    let stale = match ctx
        .db
        .stale_payouts(ctx.config.payout_stale_after_minutes, BATCH)
        .await
    {
        Ok(stale) => stale,
        Err(err) => {
            error!(
                tag = "payout_reconciler",
                error = ?err,
                "Failed to scan for unresolved payouts"
            );
            return 0;
        }
    };

    if stale.is_empty() {
        return 0;
    }

    warn!(
        tag = "payout_reconciler",
        count = stale.len(),
        "Payouts have not been resolved by callback; querying M-Pesa"
    );

    let mut queried = 0usize;
    for payout in &stale {
        // The query itself is asynchronous too: M-Pesa acknowledges it here and
        // delivers the answer to the SAME result callback the payout is already
        // waiting on, which is why nothing is applied inline. If the query
        // cannot even be sent, the payout simply stays in flight and the next
        // pass tries again — no state changes on a failure to ask.
        match query_status(ctx, &payout.originator_conversation_id).await {
            Ok(()) => {
                queried += 1;
                info!(
                    tag = "payout_reconciler",
                    payout_id = %payout.id,
                    driver_id = %payout.driver_id,
                    amount = %payout.amount,
                    "Asked M-Pesa for a stuck payout's real outcome"
                );
            }
            Err(err) => error!(
                tag = "payout_reconciler",
                payout_id = %payout.id,
                driver_id = %payout.driver_id,
                error = ?err,
                "Could not query a stuck payout; leaving it in flight"
            ),
        }
    }

    queried
}

async fn query_status(
    ctx: &Arc<APIContext>,
    originator_conversation_id: &str,
) -> Result<(), redis_store::r_types::AppError> {
    use redis_store::r_types::AppError;

    let consumer_key = std::env::var("MPESA_CONSUMER_KEY")
        .map_err(|_| AppError::InternalError("MPESA_CONSUMER_KEY".into()))?;
    let consumer_secret = std::env::var("MPESA_CONSUMER_SECRET")
        .map_err(|_| AppError::InternalError("MPESA_CONSUMER_SECRET".into()))?;
    let short_code = std::env::var("MPESA_SHORT_CODE")
        .map_err(|_| AppError::InternalError("MPESA_SHORT_CODE".into()))?;
    let initiator = std::env::var("MPESA_INITIATOR_NAME")
        .map_err(|_| AppError::InternalError("MPESA_INITIATOR_NAME".into()))?;
    let base_url = std::env::var("MPESA_CALLBACK_BASE_URL").map_err(|_| {
        AppError::InternalError("MPESA_CALLBACK_BASE_URL".into())
    })?;

    let token = &ctx.config.mpesa_b2c_callback_token;
    let result_url =
        Url::parse(&format!("{base_url}/mpesa/b2c/result/{token}"))
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    let timeout_url =
        Url::parse(&format!("{base_url}/mpesa/b2c/timeout/{token}"))
            .map_err(|err| AppError::InternalError(err.to_string()))?;

    let client = MpesaInstance::new(consumer_key, consumer_secret);

    client
        .transaction_status()
        .initiator(&*initiator)
        // We have no M-Pesa receipt for a payout that never reported, so the
        // query is keyed on our own correlation id instead.
        .transaction_id("")
        .original_conversation_id(originator_conversation_id)
        .party_a(&*short_code)
        .identifier_type(IdentifierType::ShortCode)
        .result_url(result_url)
        .queue_time_out_url(timeout_url)
        .remarks("Payout reconciliation")
        .occasion("Payout")
        .build()
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .call()
        .await?;

    Ok(())
}

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    if !ctx.config.payouts_enabled {
        info!(
            tag = "payout_reconciler",
            "Payouts disabled; reconciler not scheduled"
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
        tag = "payout_reconciler",
        "Payout reconciler scheduled (every 5 minutes)"
    );
    Ok(())
}
