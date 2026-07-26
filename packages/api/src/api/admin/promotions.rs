//! Admin-plane promotion routes.
//!
//! Served on the private listener behind `X-Internal-Token` like the rest of
//! the admin plane (see the parent module). The BFF authenticates the human
//! admin; it forwards their identity in `X-Admin-Actor`, which is what lands in
//! `promotions.created_by` and every audit row. Without that header the core
//! could record only "the BFF did it", which is useless for answering who
//! paused a live campaign.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, patch, post},
};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use crate::APIContext;
use crate::queries::promotions::PromotionQueries;
use crate::queries::promotions_admin::{
    AuditEntry, CreatePromotion, PromotionAdminQueries, UpdatePromotion,
};
use crate::schemas::promotion_redemptions::ReleaseReason;
use crate::schemas::promotions::PromotionStatus;

pub fn routes() -> Router {
    Router::new()
        .route(
            "/admin/promotions",
            post(create_promotion).get(list_promotions),
        )
        .route(
            "/admin/promotions/{id}",
            patch(update_promotion).get(get_promotion),
        )
        .route("/admin/promotions/{id}/activate", post(activate_promotion))
        .route("/admin/promotions/{id}/pause", post(pause_promotion))
        .route("/admin/promotions/{id}/metrics", get(promotion_metrics))
        .route("/admin/redemptions/{id}/reverse", post(reverse_redemption))
}

/// Identity of the human admin, forwarded by the BFF. Required on every
/// mutation: an audit trail that cannot name the actor is not an audit trail.
fn actor(headers: &HeaderMap) -> Result<String, AppError> {
    headers
        .get("x-admin-actor")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|actor| !actor.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            AppError::ValidationError(
                "X-Admin-Actor header is required for admin mutations"
                    .to_string(),
            )
        })
}

async fn create_promotion(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<CreatePromotion>,
) -> Result<impl IntoResponse, AppError> {
    let actor = actor(&headers)?;
    let created = ctx.db.create_promotion(body, &actor).await?;
    tracing::info!(
        tag = "promotion_admin",
        actor = %actor,
        promotion_id = %created.id,
        code = %created.code,
        "Promotion created as draft"
    );
    Ok((StatusCode::CREATED, Json(created)))
}

async fn update_promotion(
    headers: HeaderMap,
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<UpdatePromotion>,
) -> Result<impl IntoResponse, AppError> {
    let actor = actor(&headers)?;
    let updated = ctx.db.update_promotion(&id, body, &actor).await?;
    Ok(Json(updated))
}

async fn activate_promotion(
    headers: HeaderMap,
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<impl IntoResponse, AppError> {
    let actor = actor(&headers)?;
    let updated = ctx
        .db
        .set_promotion_status(&id, PromotionStatus::Active, &actor)
        .await?;
    tracing::warn!(
        tag = "promotion_admin",
        actor = %actor,
        promotion_id = %id,
        budget_cap = ?updated.budget_cap,
        "Promotion ACTIVATED — it can now spend platform money"
    );
    Ok(Json(updated))
}

async fn pause_promotion(
    headers: HeaderMap,
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<impl IntoResponse, AppError> {
    let actor = actor(&headers)?;
    let updated = ctx
        .db
        .set_promotion_status(&id, PromotionStatus::Paused, &actor)
        .await?;
    tracing::warn!(
        tag = "promotion_admin",
        actor = %actor,
        promotion_id = %id,
        "Promotion paused; no further redemptions will be accepted"
    );
    Ok(Json(updated))
}

async fn get_promotion(
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<impl IntoResponse, AppError> {
    ctx.db
        .get_promotion(&id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("Promotion not found".to_string()))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    limit: Option<u64>,
    offset: Option<u64>,
}

async fn list_promotions(
    Query(q): Query<ListQuery>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<impl IntoResponse, AppError> {
    let promotions = ctx
        .db
        .list_promotions(q.limit.unwrap_or(100).min(500), q.offset.unwrap_or(0))
        .await?;
    Ok(Json(promotions))
}

async fn promotion_metrics(
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<impl IntoResponse, AppError> {
    ctx.db
        .promotion_metrics(&id)
        .await?
        .map(Json)
        .ok_or_else(|| AppError::NotFound("Promotion not found".to_string()))
}

#[derive(Debug, Deserialize)]
struct ReverseRedemptionBody {
    /// Mandatory. A reversal moves money, so the record has to say why.
    reason: String,
}

#[derive(Debug, Serialize)]
struct ReverseRedemptionResponse {
    reversed: bool,
}

/// Manually release a reservation — a support action for a booking that got
/// stuck holding budget.
///
/// Deliberately limited to still-`reserved` redemptions. Reversing an APPLIED
/// redemption would mean clawing back a credit already paid to a driver
/// against a ride they have completed, which is exactly the thing this
/// subsystem exists to never do. Those need a billing correction instead.
async fn reverse_redemption(
    headers: HeaderMap,
    Path(id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<ReverseRedemptionBody>,
) -> Result<impl IntoResponse, AppError> {
    let actor = actor(&headers)?;
    let reason = body.reason.trim();
    if reason.is_empty() {
        return Err(AppError::ValidationError(
            "A reversal reason is required".to_string(),
        ));
    }

    let reversed = ctx
        .db
        .release_redemption_by_id(&id, ReleaseReason::AdminReversal)
        .await?;

    ctx.db
        .write_audit(AuditEntry {
            actor: &actor,
            action: "redemption.reverse",
            redemption_id: Some(&id),
            after: serde_json::to_value(ReverseRedemptionResponse { reversed })
                .ok(),
            reason: Some(reason),
            ..Default::default()
        })
        .await?;

    tracing::warn!(
        tag = "promotion_admin",
        actor = %actor,
        redemption_id = %id,
        reversed,
        reason = %reason,
        "Admin reversal of a promotion redemption"
    );

    if !reversed {
        return Err(AppError::Gone(
            "That redemption is already settled or released; an applied \
             redemption cannot be reversed here because the driver has \
             already been credited for the ride"
                .to_string(),
        ));
    }

    Ok(Json(ReverseRedemptionResponse { reversed }))
}
