//! Driver payouts — withdrawing wallet money to M-Pesa.
//!
//! A driver's wallet holds two kinds of real money: referral rewards, and the
//! platform's share of every discounted ride they drove. Until this module
//! existed neither could leave, which meant a driver who handed over KES 50 of
//! fare at the roadside was compensated with a number on a screen.
//!
//! Three rules shape everything here:
//!
//! 1. **The wallet is debited before the network call**, in
//!    [`PayoutQueries::request_payout`]. See that module for why the obvious
//!    alternative is unsafe.
//! 2. **The recipient number comes from the driver's own encrypted profile**,
//!    never from the request. A caller-supplied payout number is a
//!    redirect-funds bug wearing a convenience feature's clothes.
//! 3. **An ACK is not a payment.** Only the result callback (or a Transaction
//!    Status query) may move a payout to a terminal state.

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::StatusCode,
};
use num_traits::ToPrimitive;
use payment::mpesa::{b2c::CommandId, mpesa_instance::MpesaInstance};
use redis_store::r_types::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, info, warn};
use url::Url;
use utils::hashing_algo::extract_contact_info;

use crate::{
    APIContext,
    queries::{
        drivers::DriverQueries,
        payouts::{PayoutLimits, PayoutOutcome, PayoutQueries},
    },
    schemas::driver_payouts,
    types::DriverId,
};

/// Normalises a Kenyan mobile number to the `2547XXXXXXXX` form M-Pesa expects.
///
/// Profiles store numbers in whatever shape the signup flow captured — local
/// `07…`, bare `7…`, `+254…` or already-normalised `254…`. Sending any of the
/// others to B2C fails the request, and doing this normalisation at the call
/// site is how one flow ends up subtly different from another.
///
/// Returns `None` for anything that is not a recognisable Kenyan mobile, which
/// the caller must treat as "cannot pay this driver" rather than guessing.
pub fn normalize_msisdn(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();

    let national = if let Some(rest) = digits.strip_prefix("254") {
        rest.to_string()
    } else if let Some(rest) = digits.strip_prefix('0') {
        rest.to_string()
    } else {
        digits
    };

    // Kenyan mobiles are 9 digits after the country code and start 1 or 7
    // (Safaricom/Airtel 7…, the newer 1… range).
    if national.len() != 9 {
        return None;
    }
    if !national.starts_with('7') && !national.starts_with('1') {
        return None;
    }

    Some(format!("254{national}"))
}

#[derive(Debug, Deserialize)]
pub struct WithdrawBody {
    /// Whole KES to withdraw. Note there is deliberately no phone number here.
    pub amount: i64,
}

#[derive(Debug, Serialize)]
pub struct WithdrawResponse {
    pub payout_id: String,
    pub amount: Decimal,
    /// Masked — enough for the driver to recognise the number, not enough to
    /// leak it into logs or a screenshot.
    pub msisdn: String,
    pub state: String,
    /// What to tell the driver. The money has left their balance but has not
    /// arrived yet, and saying so plainly avoids a support ticket.
    pub message: &'static str,
}

/// Masks all but the last three digits: `2547XXXXX123`.
fn mask(msisdn: &str) -> String {
    if msisdn.len() <= 3 {
        return "***".to_string();
    }
    let (head, tail) = msisdn.split_at(msisdn.len() - 3);
    format!("{}{}", "*".repeat(head.len()), tail)
}

/// `POST /driver/wallet/withdraw`
pub async fn withdraw(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(body): Json<WithdrawBody>,
) -> Result<Json<WithdrawResponse>, AppError> {
    if !ctx.config.payouts_enabled {
        return Err(AppError::ValidationError(
            "Withdrawals are not available yet.".to_string(),
        ));
    }
    if body.amount <= 0 {
        return Err(AppError::ValidationError(
            "Enter an amount to withdraw.".to_string(),
        ));
    }

    // The recipient number is derived, never accepted. See the module note.
    let profile = ctx
        .db
        .get_driver_simple_profile(&DriverId(driver_id.clone()))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .ok_or_else(|| {
            AppError::NotFound("Driver profile not found".to_string())
        })?
        .0;

    let (contact_data, nonce, encrypted_key) = match (
        profile.contact_data,
        profile.nonce,
        profile.encrypted_key,
    ) {
        (Some(c), Some(n), Some(k)) => (c, n, k),
        _ => {
            return Err(AppError::ValidationError(
                "We do not have a verified phone number for your account. Contact support."
                    .to_string(),
            ));
        }
    };

    let (_email, phone) =
        extract_contact_info(&contact_data, &nonce, &encrypted_key)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;

    let msisdn = normalize_msisdn(&phone).ok_or_else(|| {
        // Deliberately does not echo the number back.
        error!(
            tag = "payout_bad_msisdn",
            driver_id = %driver_id,
            "Driver's profile number is not a usable Kenyan mobile"
        );
        AppError::ValidationError(
            "The phone number on your account cannot receive M-Pesa payments. Contact support."
                .to_string(),
        )
    })?;

    let amount = Decimal::from(body.amount);
    let limits = PayoutLimits {
        minimum: ctx.config.payout_min_kes,
        daily_cap: ctx.config.payout_daily_cap_kes,
    };

    // Debits the wallet and records the intent. From here the money is out of
    // the driver's balance, so every failure path below MUST reverse it.
    let payout =
        match ctx.db.request_payout(&driver_id, amount, &msisdn, limits).await?
        {
            Ok(payout) => payout,
            Err(rejection) => {
                return Err(AppError::ValidationError(rejection.message()));
            }
        };

    match send_to_mpesa(&ctx, &payout).await {
        Ok(conversation_id) => {
            ctx.db.mark_payout_acked(&payout.id, &conversation_id).await?;
            info!(
                tag = "payout_acked",
                payout_id = %payout.id,
                driver_id = %driver_id,
                amount = %payout.amount,
                "B2C request queued with M-Pesa"
            );
        }
        Err(err) => {
            // The request never got onto M-Pesa's queue, so nothing can arrive
            // later. Give the money back now rather than leaving it in limbo
            // for the reconciliation job.
            error!(
                tag = "payout_request_failed",
                payout_id = %payout.id,
                driver_id = %driver_id,
                error = ?err,
                "B2C request failed; reversing the wallet debit"
            );
            ctx.db.reverse_payout(&payout.id, "B2C request failed").await?;
            return Err(AppError::InternalError(
                "We could not reach M-Pesa. Your balance is unchanged — please try again."
                    .to_string(),
            ));
        }
    }

    Ok(Json(WithdrawResponse {
        payout_id: payout.id,
        amount: payout.amount,
        msisdn: mask(&msisdn),
        state: "processing".to_string(),
        message: "Sent to M-Pesa. It usually arrives within a minute.",
    }))
}

/// Fires the B2C request, returning M-Pesa's `ConversationID` on a clean ACK.
async fn send_to_mpesa(
    ctx: &Arc<APIContext>,
    payout: &driver_payouts::Model,
) -> Result<String, AppError> {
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

    // M-Pesa takes whole shillings. Truncating rather than rounding matters:
    // rounding up would send more than was debited from the wallet.
    let amount: u32 = payout.amount.trunc().to_u32().ok_or_else(|| {
        AppError::InternalError("payout amount out of range".to_string())
    })?;

    let res = client
        .b2c()
        .initiator_name(&*initiator)
        .command_id(CommandId::BusinessPayment)
        .amount(amount)
        .party_a(&*short_code)
        .party_b(&*payout.msisdn)
        // Ours, so the result callback can be matched back to this row.
        .originator_conversation_id(&*payout.originator_conversation_id)
        .remarks("Sitwego wallet withdrawal")
        .result_url(result_url)
        .queue_time_out_url(timeout_url)
        .build()
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .call()
        .await?;

    if res.response_code != "0" {
        return Err(AppError::InternalError(format!(
            "M-Pesa refused the payout: {} {}",
            res.response_code, res.response_description
        )));
    }

    Ok(res.conversation_id)
}

#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

/// `GET /driver/wallet/payouts` — the driver's withdrawal history.
pub async fn payout_history(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Vec<driver_payouts::Model>>, AppError> {
    let payouts = ctx
        .db
        .payout_history(
            &driver_id,
            q.limit.unwrap_or(20).min(100),
            q.offset.unwrap_or(0),
        )
        .await?;
    Ok(Json(payouts))
}

// ── Callbacks ────────────────────────────────────────────────────────────────

/// `POST /mpesa/b2c/result/{token}`
///
/// The authoritative outcome. Everything about this handler is defensive:
///
/// * **The token is the only authentication there is.** M-Pesa signs nothing,
///   so the unguessable path segment plus a network allowlist is the whole
///   defence. A forged failure here would reverse a debit and free the payout
///   to be re-sent; a forged success would mark unpaid money as delivered.
/// * **It returns 200 on anything it cannot use.** Safaricom retries non-2xx
///   responses, so answering an unparseable body with an error buys an infinite
///   redelivery loop rather than a fix.
/// * **It never unwraps.** A malformed body must not take the handler down.
pub async fn b2c_result(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(token): Path<String>,
    Json(payload): Json<Value>,
) -> StatusCode {
    if !callback_token_ok(&ctx, &token) {
        warn!(
            tag = "payout_callback_bad_token",
            "Rejected a B2C result callback with an invalid token"
        );
        return StatusCode::NOT_FOUND;
    }

    let Some(result) = payload.get("Result") else {
        warn!(
            tag = "payout_callback_malformed",
            "B2C result had no Result"
        );
        return StatusCode::OK;
    };

    let occ_id = result
        .get("OriginatorConversationID")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(occ_id) = occ_id else {
        warn!(
            tag = "payout_callback_malformed",
            "B2C result had no OriginatorConversationID"
        );
        return StatusCode::OK;
    };

    let result_code =
        result.get("ResultCode").and_then(Value::as_i64).map(|c| c as i32);
    let result_desc =
        result.get("ResultDesc").and_then(Value::as_str).map(str::to_owned);

    let outcome = if result_code == Some(0) {
        PayoutOutcome::paid(receipt_from(result), result_desc)
    } else {
        PayoutOutcome::failed(result_code, result_desc)
    };

    apply(&ctx, &occ_id, outcome, "result").await;
    StatusCode::OK
}

/// `POST /mpesa/b2c/timeout/{token}`
///
/// M-Pesa timed the request out of its own queue. That is a definite
/// non-delivery, so the debit is reversed — unlike *our* not hearing back,
/// which is only ignorance and is handled by the reconciliation job.
pub async fn b2c_timeout(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(token): Path<String>,
    Json(payload): Json<Value>,
) -> StatusCode {
    if !callback_token_ok(&ctx, &token) {
        warn!(
            tag = "payout_callback_bad_token",
            "Rejected a B2C timeout callback with an invalid token"
        );
        return StatusCode::NOT_FOUND;
    }

    let occ_id = payload
        .get("Result")
        .and_then(|r| r.get("OriginatorConversationID"))
        .or_else(|| payload.get("OriginatorConversationID"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let Some(occ_id) = occ_id else {
        warn!(
            tag = "payout_callback_malformed",
            "B2C timeout had no OriginatorConversationID"
        );
        return StatusCode::OK;
    };

    apply(
        &ctx,
        &occ_id,
        PayoutOutcome::timed_out(Some("M-Pesa queue timeout".to_string())),
        "timeout",
    )
    .await;
    StatusCode::OK
}

/// Constant-time comparison of the callback token.
///
/// An empty configured token disables the routes entirely rather than accepting
/// everything — the failure mode of a missing secret must be "closed".
fn callback_token_ok(ctx: &Arc<APIContext>, provided: &str) -> bool {
    let expected = ctx.config.mpesa_b2c_callback_token.as_bytes();
    if expected.is_empty() {
        return false;
    }
    let provided = provided.as_bytes();
    if expected.len() != provided.len() {
        return false;
    }
    expected.iter().zip(provided).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Pulls `TransactionReceipt` out of the `ResultParameters` bag M-Pesa nests it
/// in. Absent on failures, which is fine — a failed payout has no receipt.
fn receipt_from(result: &Value) -> Option<String> {
    result
        .get("ResultParameters")
        .and_then(|p| p.get("ResultParameter"))
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find_map(|item| {
                let key = item.get("Key").and_then(Value::as_str)?;
                if key != "TransactionReceipt" {
                    return None;
                }
                item.get("Value").and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
            })
        })
}

async fn apply(
    ctx: &Arc<APIContext>,
    occ_id: &str,
    outcome: PayoutOutcome,
    source: &'static str,
) {
    match ctx.db.resolve_payout(occ_id, outcome).await {
        Ok(true) => info!(
            tag = "payout_resolved",
            originator_conversation_id = %occ_id,
            source,
            "Payout reached a terminal state"
        ),
        // Already terminal, or unknown. Both are non-events for M-Pesa; the
        // unknown case is logged loudly inside resolve_payout.
        Ok(false) => info!(
            tag = "payout_callback_ignored",
            originator_conversation_id = %occ_id,
            source,
            "Callback did not apply — payout already resolved or unknown"
        ),
        Err(err) => error!(
            tag = "payout_resolve_failed",
            originator_conversation_id = %occ_id,
            source,
            error = ?err,
            "Could not apply a payout outcome; reconciliation will retry"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_every_shape_a_profile_might_hold() {
        for raw in [
            "0712345678",
            "254712345678",
            "+254712345678",
            "712345678",
            "+254 712 345 678",
            "0712 345 678",
        ] {
            assert_eq!(
                normalize_msisdn(raw).as_deref(),
                Some("254712345678"),
                "failed for {raw}"
            );
        }
    }

    #[test]
    fn accepts_the_newer_01_range() {
        assert_eq!(
            normalize_msisdn("0110123456").as_deref(),
            Some("254110123456")
        );
    }

    #[test]
    fn refuses_anything_that_is_not_a_kenyan_mobile() {
        // Landline, too short, too long, empty, and a non-mobile prefix. Each
        // must be refused rather than guessed at: paying the wrong number is
        // not recoverable.
        for raw in ["020123456", "0712", "07123456789", "", "0312345678"] {
            assert!(
                normalize_msisdn(raw).is_none(),
                "should have refused {raw}"
            );
        }
    }

    #[test]
    fn masks_all_but_the_last_three_digits() {
        assert_eq!(mask("254712345678"), "*********678");
        assert_eq!(mask("12"), "***");
    }

    #[test]
    fn pulls_the_receipt_out_of_the_nested_parameter_bag() {
        let result = serde_json::json!({
            "ResultParameters": {
                "ResultParameter": [
                    { "Key": "TransactionAmount", "Value": 50 },
                    { "Key": "TransactionReceipt", "Value": "QKA81LK5CY" },
                ]
            }
        });
        assert_eq!(receipt_from(&result).as_deref(), Some("QKA81LK5CY"));
    }

    #[test]
    fn a_failure_without_a_receipt_is_not_an_error() {
        let result = serde_json::json!({ "ResultCode": 2001 });
        assert!(receipt_from(&result).is_none());
    }
}
