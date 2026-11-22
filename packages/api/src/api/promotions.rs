//! Rider-facing promotion endpoints.
//!
//! `validate` exists purely so the rider app can show "code applied, you save
//! KES 50" before the ride is booked. It deliberately hands back nothing the
//! booking endpoint trusts — no token, no reservation. Booking re-evaluates
//! everything under the campaign's row lock, so a campaign paused in between
//! is refused even though validation said yes moments earlier (D9).

use std::sync::Arc;

use axum::{Extension, Json, extract::Query};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::APIContext;
use crate::api_responses::responces::Response;
use crate::promotions::eligibility::RideContext;
use crate::promotions::rules::{RejectionReason, normalize_code};
use crate::queries::promotions::PromotionQueries;
use crate::schemas::promotions::PromotionChannel;
use crate::types::VehicleCategory;

#[derive(Debug, Deserialize)]
pub struct ValidatePromotionBody {
    pub code: String,
    pub ride_type: VehicleCategory,
    /// The fare the rider is currently being quoted, in whole KES.
    pub estimated_fare: i64,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
}

/// A successful quote. `discount_amount` is advisory: the amount finally
/// applied is recomputed against the actual fare at completion, which may
/// differ if the trip picks up a detour or waiting time.
#[derive(Debug, Serialize, PartialEq)]
pub struct ValidatePromotionResponse {
    pub valid: bool,
    pub promotion_id: Option<String>,
    pub description: Option<String>,
    pub discount_amount: Option<i64>,
    pub discounted_fare: Option<i64>,
    pub expires_at: Option<String>,
    /// Machine-readable rejection code; `None` when `valid` is true.
    pub reason: Option<RejectionReason>,
}

impl ValidatePromotionResponse {
    fn rejected(reason: RejectionReason) -> Self {
        Self {
            valid: false,
            promotion_id: None,
            description: None,
            discount_amount: None,
            discounted_fare: None,
            expires_at: None,
            reason: Some(reason),
        }
    }
}

/// `POST /api/promotions/validate` — side-effect free.
///
/// Rate-limited at the route (see `api::handlers`): without that this is an
/// oracle for enumerating the campaign code space.
pub async fn validate_promotion(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Json(body): Json<ValidatePromotionBody>,
) -> Result<Response<ValidatePromotionResponse>, AppError> {
    if !ctx.config.promotions_enabled {
        return Ok(Response::OK(ValidatePromotionResponse::rejected(
            RejectionReason::InvalidCode,
        )));
    }

    let code = normalize_code(&body.code);
    if code.is_empty() {
        return Ok(Response::OK(ValidatePromotionResponse::rejected(
            RejectionReason::InvalidCode,
        )));
    }

    // Built before the lookup so an unknown code is logged with the same
    // context an eligible one is — otherwise the one rejection you most want
    // to explain is the one line that says least.
    let ride = RideContext {
        ride_type: body.ride_type.to_string(),
        estimated_fare: body.estimated_fare,
        // Rider-app bookings only; a Beckn order never reaches this endpoint.
        channel: PromotionChannel::SitwegoApp,
        // Replaced by the real PostGIS answer inside validate_promotion.
        geo_ok: true,
    };

    let Some(promotion) = ctx.db.find_promotion_by_code(&code).await? else {
        log_rejection(&rider_id, &code, &ride, RejectionReason::InvalidCode);
        return Ok(Response::OK(ValidatePromotionResponse::rejected(
            RejectionReason::InvalidCode,
        )));
    };

    let outcome = ctx
        .db
        .validate_promotion(
            &promotion,
            &rider_id,
            &ride,
            (body.pickup_lat, body.pickup_lng),
        )
        .await?;

    match outcome {
        Ok(discount) => Ok(Response::OK(ValidatePromotionResponse {
            valid: true,
            promotion_id: Some(promotion.id),
            description: promotion.description,
            discount_amount: Some(discount),
            discounted_fare: Some(body.estimated_fare - discount),
            expires_at: Some(promotion.valid_until.to_rfc3339()),
            reason: None,
        })),
        Err(reason) => {
            log_rejection(&rider_id, &code, &ride, reason);
            // Reasons that would confirm a guessed code names a real campaign
            // are collapsed into INVALID_CODE; eligibility reasons are useful
            // feedback and are passed through.
            let surfaced = if reason.is_code_existence_leak() {
                RejectionReason::InvalidCode
            } else {
                reason
            };
            Ok(Response::OK(ValidatePromotionResponse::rejected(surfaced)))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AvailablePromotionsQuery {
    pub ride_type: VehicleCategory,
    pub estimated_fare: i64,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
}

/// One offer as the rider sees it.
#[derive(Debug, Serialize, PartialEq)]
pub struct AvailablePromotion {
    pub promotion_id: String,
    pub code: String,
    pub name: String,
    pub description: Option<String>,
    pub discount_amount: i64,
    pub discounted_fare: i64,
    pub expires_at: String,
    /// True when the discount applies with no code entered.
    pub auto_apply: bool,
}

/// `GET /api/promotions/available` — powers the Offers screen.
///
/// Returns only campaigns this rider can actually use for this ride, so a code
/// shown here will not be refused at booking, and a campaign the rider is
/// ineligible for is never revealed to them.
pub async fn available_promotions(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Query(q): Query<AvailablePromotionsQuery>,
) -> Result<Response<Vec<AvailablePromotion>>, AppError> {
    if !ctx.config.promotions_enabled {
        return Ok(Response::OK(Vec::new()));
    }

    let ride = RideContext {
        ride_type: q.ride_type.to_string(),
        estimated_fare: q.estimated_fare,
        channel: PromotionChannel::SitwegoApp,
        geo_ok: true,
    };

    let offers = ctx
        .db
        .eligible_promotions(
            &rider_id,
            &ride,
            (q.pickup_lat, q.pickup_lng),
            false,
        )
        .await?
        .into_iter()
        .map(|e| AvailablePromotion {
            promotion_id: e.promotion.id,
            code: e.promotion.code,
            name: e.promotion.name,
            description: e.promotion.description,
            discount_amount: e.discount,
            discounted_fare: q.estimated_fare - e.discount,
            expires_at: e.promotion.valid_until.to_rfc3339(),
            auto_apply: e.promotion.auto_apply,
        })
        .collect();

    Ok(Response::OK(offers))
}

/// Every rejection is logged with its reason so "why are redemptions low" is
/// answerable from data rather than guesswork.
///
/// The reason logged is the TRUE one, before the masking that protects the
/// endpoint from being used to enumerate codes — the mask is for the rider,
/// not for us. `ride` is logged with it because most refusals are not about
/// the code at all: a campaign with a `min_fare` refuses a fare quoted before
/// the estimate landed, and from outside that is indistinguishable from a bad
/// code. Without the fare in this line, that is unanswerable.
fn log_rejection(
    rider_id: &str,
    code: &str,
    ride: &RideContext,
    reason: RejectionReason,
) {
    info!(
        tag = "promotion_rejected",
        rider_id = %rider_id,
        code = %code,
        ride_type = %ride.ride_type,
        estimated_fare = ride.estimated_fare,
        reason = reason.as_str(),
        "Promotion validation rejected"
    );
}
