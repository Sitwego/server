use std::sync::Arc;

use axum::{Extension, Json, extract::Path, http::StatusCode};

use payment::mpesa::{
    mpesa_instance::MpesaInstance, stk_push::TransactionType,
};
use redis_store::r_types::AppError;
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{error, info, warn};
use url::Url;
use utils::Result;

use crate::{
    APIContext,
    api::admin::constant_time_eq,
    api_responses::responces::Response,
    cache::keys::mpesa_c_key,
    queries::stk_collection::{
        PendingStk, StkCallback, StkCollectionQueries, StkResolution,
    },
    types::DriverId,
};

/// A second "pay" tap for the same phone inside this window gets the prompt
/// already on its way instead of another one. Safaricom's own prompt lives
/// for about a minute.
const STK_DEDUP_WINDOW_SECS: i64 = 90;

/// What the pre-state-machine code kept in Redis per prompt. Read only by the
/// legacy callback route, for prompts sent before the deploy.
#[derive(Debug, Serialize, Clone, Deserialize)]
pub struct DriverIdentityData {
    driver_id: DriverId,
    subscription_id: String,
}

#[derive(Debug, Deserialize)]
pub struct MpesaInputBody {
    phone_number: String,
    /// Ignored: the amount is what the subscription owes. Still accepted so
    /// current app builds keep working.
    #[serde(default)]
    amount: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct ChargePhoneNumberRes {
    pub checkout_request_id: String,
    pub customer_message: String,
    pub merchant_request_id: String,
    pub response_code: String,
    pub response_description: String,
}

fn mpesa_env(name: &str) -> Result<String, AppError> {
    std::env::var(name).map_err(|_| {
        error!(tag = "mpesa_config_missing", "{name} is not set");
        AppError::InternalError("Payments are unavailable".to_string())
    })
}

/// `POST /payment/charge-phone-number/{sub_id}`
///
/// Prompts the driver's phone to pay what their subscription owes. The amount
/// and the subscription are the server's, never the request's: a client that
/// could choose them could clear any debt for KSh 1.
pub async fn charge_phone_number(
    Extension(driver_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(sub_id): Path<String>,
    Json(body): Json<MpesaInputBody>,
) -> Result<Response<ChargePhoneNumberRes>, AppError> {
    let token = &ctx.config.mpesa_stk_callback_token;
    if token.is_empty() {
        error!(
            tag = "mpesa_stk_token_missing",
            "MPESA_STK_CALLBACK_TOKEN is not set; refusing to send a prompt \
             whose callback could not be authenticated"
        );
        return Err(AppError::InternalError(
            "Payments are unavailable".to_string(),
        ));
    }

    let Some((own_sub_id, amount_due)) =
        ctx.db.payable_subscription(&driver_id).await?
    else {
        return Err(AppError::NotFound("Subscription not found".to_string()));
    };
    if sub_id != own_sub_id {
        return Err(AppError::Forbidden("Not your subscription".to_string()));
    }
    // M-Pesa takes whole shillings; round a part-shilling debt up so paying
    // the prompt always clears it.
    let amount = amount_due.ceil().to_u32().unwrap_or(0);
    if amount == 0 {
        return Err(AppError::ValidationError("Nothing to pay".to_string()));
    }
    if body.amount.is_some_and(|a| a != amount) {
        warn!(
            tag = "mpesa_client_amount_ignored",
            driver_id = %driver_id,
            client_amount = ?body.amount,
            amount,
            "Client sent a different amount; charging what is owed"
        );
    }

    let since =
        chrono::Utc::now() - chrono::Duration::seconds(STK_DEDUP_WINDOW_SECS);
    if let Some(pending) =
        ctx.db.pending_stk_since(&driver_id, &body.phone_number, since).await?
    {
        info!(
            tag = "mpesa_stk_deduplicated",
            driver_id = %driver_id,
            checkout_request_id = %pending.checkout_request_id,
            "Reusing the prompt already sent"
        );
        return Ok(Response::OK(ChargePhoneNumberRes {
            checkout_request_id: pending.checkout_request_id,
            customer_message: "A payment request was already sent to your \
                               phone"
                .to_string(),
            merchant_request_id: pending.merchant_request_id,
            response_code: "0".to_string(),
            response_description: "Success. Request accepted for processing"
                .to_string(),
        }));
    }

    let client = MpesaInstance::new(
        mpesa_env("MPESA_CONSUMER_KEY")?,
        mpesa_env("MPESA_CONSUMER_SECRET")?,
    );
    let short_code = mpesa_env("MPESA_SHORT_CODE")?;
    let passkey = mpesa_env("MPESA_PASSKEY")?;
    let url = Url::parse(&format!(
        "{}/mpesa/callback/{token}",
        mpesa_env("MPESA_CALLBACK_BASE_URL")?
    ))
    .map_err(|err| AppError::InternalError(err.to_string()))?;
    let res = client
        .stk_push()
        .business_short_code(&*short_code)
        .password(&*passkey)
        .transaction_type(TransactionType::CustomerPayBillOnline)
        .amount(amount)
        .party_a(&*body.phone_number)
        .party_b(&*short_code)
        .account_reference("Subscription Payment")
        .phone_number(&*body.phone_number)
        .transaction_desc("Description")
        .call_back_url(url)
        .build()
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .call()
        .await?;

    if res.response_code == "0" {
        // The prompt is already on the phone, so a failure here cannot be
        // undone: the callback will arrive for a row that does not exist and
        // be logged as unknown. Make both ends of that findable.
        if let Err(err) = ctx
            .db
            .record_pending_stk(PendingStk {
                driver_id: driver_id.clone(),
                subscription_id: own_sub_id,
                checkout_request_id: res.checkout_request_id.clone(),
                merchant_request_id: res.merchant_request_id.clone(),
                expected_amount: Decimal::from(amount),
                phone_number: body.phone_number.clone(),
            })
            .await
        {
            error!(
                tag = "mpesa_pending_record_failed",
                driver_id = %driver_id,
                checkout_request_id = %res.checkout_request_id,
                amount,
                "Prompt sent but not recorded; payment needs manual crediting: \
                 {err:?}"
            );
            return Err(err);
        }
    }

    Ok(Response::OK(ChargePhoneNumberRes {
        checkout_request_id: res.checkout_request_id,
        customer_message: res.customer_message,
        merchant_request_id: res.merchant_request_id,
        response_code: res.response_code,
        response_description: res.response_description,
    }))
}

/// Pulls the fields this flow uses out of an STK callback body. `None` when
/// it is not an STK callback at all. Never panics: every field is optional on
/// the wire, and a missing one is handled by the state machine, not here.
pub fn parse_stk_callback(body: &Value) -> Option<StkCallback> {
    let cb = body.get("Body")?.get("stkCallback")?;
    let text =
        |key: &str| cb.get(key).and_then(Value::as_str).map(str::to_owned);
    let mut parsed = StkCallback {
        checkout_request_id: text("CheckoutRequestID")?,
        merchant_request_id: text("MerchantRequestID").unwrap_or_default(),
        result_code: cb.get("ResultCode").and_then(Value::as_i64),
        result_desc: text("ResultDesc"),
        ..Default::default()
    };
    let items = cb
        .get("CallbackMetadata")
        .and_then(|m| m.get("Item"))
        .and_then(Value::as_array);
    for item in items.into_iter().flatten() {
        let value = item.get("Value");
        match item.get("Name").and_then(Value::as_str) {
            Some("Amount") => {
                parsed.amount = value
                    .and_then(Value::as_f64)
                    .and_then(Decimal::from_f64_retain)
            }
            Some("MpesaReceiptNumber") => {
                parsed.receipt =
                    value.and_then(Value::as_str).map(str::to_owned)
            }
            Some("TransactionDate") => {
                parsed.transaction_date = value.and_then(Value::as_i64)
            }
            Some("PhoneNumber") => {
                parsed.phone_number =
                    value.and_then(Value::as_i64).map(|p| p.to_string())
            }
            _ => {}
        }
    }
    Some(parsed)
}

async fn apply_stk_callback(ctx: &APIContext, callback: StkCallback) {
    let checkout_request_id = callback.checkout_request_id.clone();
    match ctx.db.resolve_stk(callback).await {
        Ok(StkResolution::Credited) => info!(
            tag = "mpesa_stk_credited",
            checkout_request_id = %checkout_request_id,
            "Subscription payment credited"
        ),
        Ok(StkResolution::Underpaid) => error!(
            tag = "mpesa_stk_underpaid",
            checkout_request_id = %checkout_request_id,
            "Paid less than was asked; subscription NOT reset, needs review"
        ),
        Ok(StkResolution::Unknown) => error!(
            tag = "mpesa_stk_unknown",
            checkout_request_id = %checkout_request_id,
            "Callback for a prompt we have no record of"
        ),
        Ok(StkResolution::Mismatch) => error!(
            tag = "mpesa_stk_mismatch",
            checkout_request_id = %checkout_request_id,
            "Callback merchant id does not match the prompt"
        ),
        Ok(resolution) => info!(
            tag = "mpesa_stk_resolved",
            checkout_request_id = %checkout_request_id,
            ?resolution
        ),
        Err(err) => error!(
            tag = "mpesa_stk_resolve_failed",
            checkout_request_id = %checkout_request_id,
            "Failed to apply callback: {err:?}"
        ),
    }
}

/// `POST /mpesa/callback/{token}` — the STK result.
///
/// Answers 200 to anything it cannot use: Safaricom retries non-2xx, so an
/// error buys a redelivery loop, not a fix. A wrong token is a 404, like the
/// B2C callbacks, so the route does not advertise itself.
pub async fn mpesa_stk_callback(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(token): Path<String>,
    Json(body): Json<Value>,
) -> StatusCode {
    let expected = ctx.config.mpesa_stk_callback_token.as_bytes();
    if expected.is_empty() || !constant_time_eq(token.as_bytes(), expected) {
        warn!(
            tag = "mpesa_stk_callback_bad_token",
            "Rejected an STK callback with an invalid token"
        );
        return StatusCode::NOT_FOUND;
    }
    let Some(callback) = parse_stk_callback(&body) else {
        warn!(tag = "mpesa_stk_callback_malformed", "Not an STK callback");
        return StatusCode::OK;
    };
    apply_stk_callback(&ctx, callback).await;
    StatusCode::OK
}

/// `POST /mpesa/callback` — the old, unauthenticated URL.
///
/// Only for prompts sent BEFORE this deploy, which carry this URL. Those are
/// the prompts the old code noted in Redis, so a callback is honoured only if
/// that note exists; it is then adopted into the state machine at the amount
/// owed now, and the database makes it apply at most once. New prompts never
/// write the note, so this route goes inert once the last one expires
/// (`EXP_TTL`) and can then be deleted.
pub async fn mpesa_callback_url(
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<Value>,
) -> StatusCode {
    let Some(callback) = parse_stk_callback(&body) else {
        return StatusCode::OK;
    };
    let key = mpesa_c_key(
        &callback.checkout_request_id,
        &callback.merchant_request_id,
    );
    let identity = match ctx.redis.get_key::<DriverIdentityData>(&key).await {
        Ok(Some(identity)) => identity,
        Ok(None) => {
            warn!(
                tag = "mpesa_legacy_callback_unmatched",
                checkout_request_id = %callback.checkout_request_id,
                "Legacy STK callback with no pre-deploy prompt behind it"
            );
            return StatusCode::OK;
        }
        Err(err) => {
            error!(tag = "mpesa_legacy_callback_redis", "{err:?}");
            return StatusCode::OK;
        }
    };
    let driver_id = identity.driver_id.0;

    match ctx.db.payable_subscription(&driver_id).await {
        Ok(Some((sub_id, amount_due))) => {
            let adopted = ctx
                .db
                .record_pending_stk(PendingStk {
                    driver_id: driver_id.clone(),
                    subscription_id: sub_id,
                    checkout_request_id: callback.checkout_request_id.clone(),
                    merchant_request_id: callback.merchant_request_id.clone(),
                    expected_amount: amount_due.ceil(),
                    phone_number: callback
                        .phone_number
                        .clone()
                        .unwrap_or_default(),
                })
                .await;
            if let Err(err) = adopted {
                error!(
                    tag = "mpesa_legacy_adopt_failed",
                    driver_id = %driver_id,
                    checkout_request_id = %callback.checkout_request_id,
                    "{err:?}"
                );
                return StatusCode::OK;
            }
        }
        Ok(None) => {
            error!(
                tag = "mpesa_legacy_no_subscription",
                driver_id = %driver_id,
                checkout_request_id = %callback.checkout_request_id,
            );
            return StatusCode::OK;
        }
        Err(err) => {
            error!(tag = "mpesa_legacy_lookup_failed", "{err:?}");
            return StatusCode::OK;
        }
    }

    apply_stk_callback(&ctx, callback).await;
    if let Err(err) = ctx.redis.delete_key(&key).await {
        warn!(tag = "mpesa_legacy_key_delete_failed", "{err:?}");
    }
    StatusCode::OK
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct PaymentResponse {
    id: Option<String>,
}

/// `GET /payment/confirm-payment/{checkout_request_id}` — the app's poll.
/// `id` is present only once the caller's own payment has succeeded; a
/// pending, failed or underpaid one reads as not-yet-paid.
pub async fn confirm_payment(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(chekout_req_id): Path<String>,
) -> Result<Response<PaymentResponse>, AppError> {
    let id = ctx.db.paid_stk(&driver_id, &chekout_req_id).await?;
    Ok(Response::OK(PaymentResponse { id }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn callback(result_code: i64, items: Value) -> Value {
        json!({ "Body": { "stkCallback": {
            "MerchantRequestID": "m-1",
            "CheckoutRequestID": "ws_CO_1",
            "ResultCode": result_code,
            "ResultDesc": "desc",
            "CallbackMetadata": { "Item": items }
        }}})
    }

    #[test]
    fn a_success_callback_is_read_in_full() {
        let parsed = parse_stk_callback(&callback(
            0,
            json!([
                { "Name": "Amount", "Value": 200.0 },
                { "Name": "MpesaReceiptNumber", "Value": "TI74VBMJ92" },
                { "Name": "Balance" },
                { "Name": "TransactionDate", "Value": 20261027201500i64 },
                { "Name": "PhoneNumber", "Value": 254700000000i64 }
            ]),
        ))
        .unwrap();
        assert_eq!(parsed.checkout_request_id, "ws_CO_1");
        assert_eq!(parsed.merchant_request_id, "m-1");
        assert_eq!(parsed.result_code, Some(0));
        assert_eq!(parsed.amount, Some(Decimal::from(200)));
        assert_eq!(parsed.receipt.as_deref(), Some("TI74VBMJ92"));
        assert_eq!(parsed.transaction_date, Some(20261027201500));
        assert_eq!(parsed.phone_number.as_deref(), Some("254700000000"));
    }

    /// The old handler unwrapped these and took the task down.
    #[test]
    fn malformed_bodies_are_rejected_without_panicking() {
        assert_eq!(parse_stk_callback(&json!({})), None);
        assert_eq!(parse_stk_callback(&json!({ "Body": {} })), None);
        assert_eq!(
            parse_stk_callback(&json!({ "Body": { "stkCallback": {
                "ResultCode": 0
            }}})),
            None
        );
        let no_items = parse_stk_callback(&json!({ "Body": { "stkCallback": {
            "CheckoutRequestID": "ws_CO_1", "ResultCode": 0,
            "CallbackMetadata": { "Item": "not-a-list" }
        }}}))
        .unwrap();
        assert_eq!(no_items.amount, None);
    }

    #[test]
    fn a_cancelled_prompt_has_no_amount() {
        let parsed = parse_stk_callback(&json!({ "Body": { "stkCallback": {
            "MerchantRequestID": "m-1", "CheckoutRequestID": "ws_CO_1",
            "ResultCode": 1032, "ResultDesc": "Request cancelled by user"
        }}}))
        .unwrap();
        assert_eq!(parsed.result_code, Some(1032));
        assert_eq!(parsed.amount, None);
    }
}
