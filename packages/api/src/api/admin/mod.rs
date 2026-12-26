//! Private admin plane.
//!
//! These routes are served on a SEPARATE listener bound to a private interface
//! (see `main.rs` + `Config::admin_bind_addr`), so they are never reachable
//! from the public internet. Every request must carry the shared
//! `X-Internal-Token` (sent by the admin BFF); authn/authz of the human admin
//! and the audit log live in the BFF, so handlers here are thin delegations to
//! existing business logic — they never reimplement billing rules.

pub mod email_templates;
pub mod online_time;
pub mod promotions;
pub mod ride_funnel;
pub mod rides;
pub mod route_deviations;
pub mod safety;
pub mod safety_cases;
pub mod standby_areas;
pub mod standby_report;

use std::str::FromStr;
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use chrono::{DateTime, Utc};
use redis_store::r_types::AppError;
use sea_orm::Iterable;
use sea_orm::prelude::{DateTimeWithTimeZone, Decimal};
use serde::{Deserialize, Serialize};
use utils::hashing_algo::extract_contact_info;

use crate::APIContext;
use crate::dispatch::presence::{self, Availability, count_online_drivers};
use crate::queries::admin::docs::{AdminDocuments, DocKind};
use crate::queries::admin::drivers::{AdminDrivers, LiveDriverDetail};
use crate::queries::bussines::SubscriptionsPlans;
use crate::queries::docs::Documents;
use crate::queries::drivers::DriverQueries;
use crate::queries::referral::{ReferralQueries, RewardOutcome};
use crate::schemas::docs::VehicleClass;
use crate::schemas::docs::{DocumentRejectReason, DocumentReviewStatus};
use crate::schemas::referral_rewards::ReferralRewardType;
use crate::types::{DriverId, DriverLocation, VehicleCategory};
use utils::collections::FxHashMap;

/// Gate the admin plane on the shared internal token. This is transport-level
/// trust between the BFF and the core — the BFF has already authenticated the
/// human admin and checked their permissions before calling us.
pub async fn admin_internal_auth(
    State(ctx): State<Arc<APIContext>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let expected = ctx.config.admin_internal_token.as_bytes();
    let provided = req
        .headers()
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok())
        .map(str::as_bytes);

    match provided {
        Some(tok) if constant_time_eq(tok, expected) => Ok(next.run(req).await),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

/// Length-checked constant-time comparison so token validation doesn't leak
/// length/prefix information through timing. Shared with the Beckn internal
/// plane, which uses the same `X-Internal-Token` transport trust model.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn admin_handlers(ctx: Arc<APIContext>) -> Router {
    Router::new()
        .route("/admin/drivers/{driver_id}/suspend", post(suspend_driver))
        .route(
            "/admin/drivers/{driver_id}/reactivate",
            post(reactivate_driver),
        )
        .route(
            "/admin/subscriptions/{sub_id}/reset",
            post(reset_subscription),
        )
        .route("/admin/subscriptions/{sub_id}/adjust-due", post(adjust_due))
        .route("/admin/billing/run", post(run_billing))
        // --- driver directory ---
        .route("/admin/drivers", get(list_drivers))
        .route("/admin/drivers/stats", get(driver_counts))
        .route("/admin/drivers/online", get(online_drivers))
        .route("/admin/drivers/live", get(live_drivers))
        .route("/admin/subscriptions/stats", get(subscription_counts))
        .route("/admin/drivers/{driver_id}/profile", get(driver_profile))
        .route("/admin/drivers/{driver_id}/photo", get(driver_photo))
        .route(
            "/admin/drivers/{driver_id}/photo/review",
            post(review_driver_photo),
        )
        // --- vehicle info + category eligibility ---
        .route("/admin/vehicle-categories", get(list_vehicle_categories))
        .route("/admin/drivers/{driver_id}/vehicle", get(driver_vehicle))
        .route(
            "/admin/drivers/{driver_id}/categories",
            put(set_qualifying_categories),
        )
        // --- driver onboarding document verification ---
        .route("/admin/plans", get(list_plans))
        .route("/admin/drivers/{driver_id}/documents", get(list_documents))
        .route(
            "/admin/drivers/{driver_id}/documents/{document_type}/history",
            get(document_history),
        )
        .route(
            "/admin/drivers/{driver_id}/readiness",
            get(driver_readiness),
        )
        .route("/admin/drivers/{driver_id}/activate", post(activate_driver))
        .route(
            "/admin/drivers/{driver_id}/revoke-sessions",
            post(revoke_driver_sessions),
        )
        .route(
            "/admin/drivers/{driver_id}/documents/{kind}/{document_type}/unlock",
            post(unlock_document),
        )
        .route(
            "/admin/documents/{kind}/{doc_id}/review",
            post(review_document),
        )
        .route(
            "/admin/documents/{kind}/{doc_id}/image",
            get(document_image),
        )
        // --- email template editor ---
        .merge(email_templates::routes())
        // --- ride discount campaigns ---
        .merge(promotions::routes())
        // --- safety incidents: queue, incident page, rota, settings ---
        .merge(safety::routes())
        .merge(safety_cases::routes())
        .merge(route_deviations::routes())
        // --- driver online time ---
        .merge(online_time::routes())
        // --- staff ride actions (cancel) ---
        .merge(rides::routes())
        // --- ride funnel report ---
        .merge(ride_funnel::routes())
        // --- driver standby areas ---
        .merge(standby_areas::routes())
        .merge(standby_report::routes())
        .layer(middleware::from_fn_with_state(
            ctx.clone(),
            admin_internal_auth,
        ))
        .layer(Extension(ctx))
}

/// Sign a driver out of every device they are currently signed in on.
///
/// The lever that did not exist. A stolen or sold handset could not be cut off
/// at all: tokens last 90 days, and the only way to invalidate one was to
/// rotate `JWT_SECRETE_KEY`, which signs out the entire fleet.
///
/// Deliberately separate from deactivation. This is for "that phone is not in
/// their hands any more", which says nothing about whether the driver should
/// still be working — they log back in on their new handset and carry on.
async fn revoke_driver_sessions(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<StatusCode, AppError> {
    crate::queries::session_revocation::revoke_sessions(
        &ctx.db, &ctx.redis, &driver_id,
    )
    .await
    .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

/// Applies the device-collision rule to an activation about to happen.
///
/// Returns `Some(err)` only in `enforce` mode, and only when this driver's
/// handset is already in use by another activated driver.
///
/// The collision is recorded in every mode that detects at all, so the Stage 2
/// dataset keeps growing whether or not anyone is being blocked — turning
/// enforcement on must not change what is being measured, or the before/after
/// comparison is worthless.
///
/// Never fails the activation on an error of its own. If the check itself
/// breaks, the driver goes live: a fraud control that is down must not become
/// an onboarding outage.
async fn device_collision_block(
    ctx: &Arc<APIContext>,
    driver_id: &str,
    overridden: bool,
) -> Option<AppError> {
    use crate::queries::device_identity::{
        EnforcementMode, record_activation_collision,
    };

    let mode =
        EnforcementMode::from_config(&ctx.config.device_enforcement_mode);
    if !mode.detects() {
        return None;
    }

    let collision = match record_activation_collision(&ctx.db, driver_id).await
    {
        Ok(Some(c)) => c,
        Ok(None) => return None,
        Err(e) => {
            tracing::error!(
                driver_id,
                "tag=device_collision_failed could not record device \
                 collision (ALLOWING the activation): {e:?}"
            );
            return None;
        }
    };

    if mode.blocks() && !overridden {
        tracing::info!(
            driver_id,
            "tag=device_blocked context=kyc_approval others={} \
             other_driver_ids={:?}",
            collision.other_driver_ids.len(),
            collision.other_driver_ids,
        );
        // Named to the ADMIN, who has to resolve it by looking at two accounts.
        // The driver is told nothing: they simply remain un-activated, which is
        // the state they were already in, and no message names the signal that
        // fired.
        Some(AppError::Conflict(format!(
            "This handset is already in use by {} other activated driver \
             account(s). Review both accounts, then re-send with \
             \"override_device_collision\": true to activate anyway.",
            collision.other_driver_ids.len()
        )))
    } else if mode.blocks() {
        // Overridden. Counted separately because this number, against the
        // blocked count, is what says whether the rule is catching fraud or
        // catching families.
        tracing::info!(
            driver_id,
            "tag=device_override context=kyc_approval others={} \
             other_driver_ids={:?}",
            collision.other_driver_ids.len(),
            collision.other_driver_ids,
        );
        None
    } else {
        // Shadow: the number to read before flipping the switch.
        tracing::info!(
            driver_id,
            "tag=device_would_block context=kyc_approval others={} \
             other_driver_ids={:?}",
            collision.other_driver_ids.len(),
            collision.other_driver_ids,
        );
        None
    }
}

/// Take a driver out of the dispatch pool right now.
///
/// The database is the source of truth and `work_eligibility` is what actually
/// blocks the driver, so this is best-effort: if Redis is unreachable the admin
/// action still stands, and the driver is refused at `accept_ride` instead.
/// Without it, though, a suspended driver keeps receiving offers they can no
/// longer accept until they happen to go offline — which could be a full shift
/// of ringing phone and rejected rides.
async fn evict_from_dispatch(ctx: &Arc<APIContext>, driver_id: &str) {
    match ctx.driver_pool_manager.remove_driver(driver_id).await {
        Ok(()) => tracing::info!("tag=dispatch_evicted driver_id={driver_id}"),
        Err(e) => tracing::error!(
            "tag=dispatch_evict_failed driver_id={driver_id} \
             (they are still blocked at accept_ride): {e:?}"
        ),
    }
    crate::online_time::track::went_offline(
        ctx,
        driver_id,
        crate::online_time::SessionEnd::AdminEvicted,
    )
    .await;
}

/// Suspend a driver's billing (stops further accrual).
async fn suspend_driver(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .set_plan_active(&driver_id, false)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    evict_from_dispatch(&ctx, &driver_id).await;
    Ok(StatusCode::OK)
}

/// Reactivate a previously suspended driver (resumes accrual from the watermark).
async fn reactivate_driver(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .set_plan_active(&driver_id, true)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct ResetReq {
    driver_id: String,
}

/// Reset a subscription after settlement (zeroes amount_due, rolls the window,
/// advances both last_billed_at and last_accrued_at). Same path the payment
/// callback uses.
async fn reset_subscription(
    Path(sub_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<ResetReq>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .reset_subscription(&body.driver_id, &sub_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct AdjustDueReq {
    amount_due: Decimal,
}

/// Manually set a subscription's outstanding balance (credit/correction).
async fn adjust_due(
    Path(sub_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<AdjustDueReq>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .admin_adjust_amount_due(&sub_id, body.amount_due)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

/// Trigger the daily accrual job on demand (same logic as the cron run).
async fn run_billing(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .update_due_amount()
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Driver directory
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct DriverListQuery {
    limit: Option<u64>,
    offset: Option<u64>,
}

/// List drivers (newest first) for the admin directory. Cheap fields only —
/// name + status + photo ref; contact/photo decryption happens per-driver.
async fn list_drivers(
    Query(q): Query<DriverListQuery>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let limit = q.limit.unwrap_or(100).min(500);
    let offset = q.offset.unwrap_or(0);
    let drivers = ctx
        .db
        .list_drivers(limit, offset)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(drivers).into_response())
}

/// What a dashboard figure can be compared against. Nothing records past
/// presence or subscription state, so there is no earlier value to set a
/// current count beside, and the clients show no change badge rather than an
/// invented one.
#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Comparison {
    Unavailable { reason: &'static str },
}

const NO_HISTORY: Comparison = Comparison::Unavailable {
    reason: "no_history",
};

#[derive(Debug, Serialize)]
struct OnlineDriversResponse {
    online: u64,
    as_of: DateTime<Utc>,
    comparison: Comparison,
}

/// Drivers online right now; see [`count_online_drivers`] for what counts.
async fn online_drivers(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let as_of = Utc::now();
    let online = count_online_drivers(
        &ctx.redis,
        &ctx.driver_pool_manager,
        &ctx.db,
        as_of,
    )
    .await?;
    Ok(Json(OnlineDriversResponse {
        online,
        as_of,
        comparison: NO_HISTORY,
    })
    .into_response())
}

#[derive(Debug, Serialize)]
struct LiveDriversResponse {
    as_of: DateTime<Utc>,
    drivers: Vec<LiveDriver>,
}

#[derive(Debug, Serialize)]
struct LiveDriver {
    id: String,
    first_name: Option<String>,
    last_name: Option<String>,
    has_photo: bool,
    vehicle_class: Option<&'static str>,
    plate_number: Option<String>,
    availability: Availability,
    location: Option<LiveLocation>,
}

#[derive(Debug, Serialize)]
struct LiveLocation {
    lat: f64,
    lng: f64,
    heading: Option<f64>,
    accuracy_m: Option<f64>,
    /// Server receive time; a fix without one is not reported at all, since
    /// its age cannot be told.
    received_at: DateTime<Utc>,
}

impl LiveLocation {
    fn from_fix(fix: DriverLocation) -> Option<Self> {
        let (lat, lng) = (fix.location.lat.0, fix.location.lon.0);
        // (0, 0) is what an app sends before it has a fix, not a place a
        // driver in Kenya can be.
        let valid = lat.is_finite()
            && lng.is_finite()
            && lat.abs() <= 90.0
            && lng.abs() <= 180.0
            && !(lat == 0.0 && lng == 0.0);
        if !valid {
            return None;
        }
        Some(Self {
            lat,
            lng,
            heading: fix.heading.filter(|h| h.is_finite()),
            accuracy_m: fix.accuracy_m.filter(|a| a.is_finite() && *a >= 0.0),
            received_at: fix.received_at?,
        })
    }
}

fn vehicle_class_label(class: VehicleClass) -> &'static str {
    match class {
        VehicleClass::Car => "cab",
        VehicleClass::Auto => "tuk_tuk",
        VehicleClass::Bike => "boda",
    }
}

/// Every online driver with what the live map needs to place and label
/// them. Contact details are deliberately absent; the detail view fetches
/// them per driver through the profile endpoint.
async fn live_drivers(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let as_of = Utc::now();
    let online = presence::online_drivers(
        &ctx.redis,
        &ctx.driver_pool_manager,
        &ctx.db,
        as_of,
    )
    .await?;
    let ids: Vec<String> = online.iter().map(|d| d.driver_id.clone()).collect();
    let mut details: FxHashMap<String, LiveDriverDetail> = ctx
        .db
        .live_driver_details(&ids)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .into_iter()
        .map(|d| (d.id.clone(), d))
        .collect();

    let drivers = online
        .into_iter()
        .map(|driver| {
            let detail = details.remove(&driver.driver_id);
            LiveDriver {
                first_name: detail.as_ref().and_then(|d| d.first_name.clone()),
                last_name: detail.as_ref().and_then(|d| d.last_name.clone()),
                has_photo: detail.as_ref().is_some_and(|d| d.has_photo),
                vehicle_class: detail
                    .as_ref()
                    .and_then(|d| d.vehicle_class)
                    .map(vehicle_class_label),
                plate_number: detail.and_then(|d| d.plate_number),
                availability: driver.availability,
                location: driver.location.and_then(LiveLocation::from_fix),
                id: driver.driver_id,
            }
        })
        .collect();

    Ok(Json(LiveDriversResponse { as_of, drivers }).into_response())
}

#[derive(Debug, Serialize)]
struct SubscriptionStatsResponse {
    active: u64,
    as_of: DateTime<Utc>,
    comparison: Comparison,
}

async fn subscription_counts(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let as_of = Utc::now();
    let active = ctx
        .db
        .active_subscription_count()
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(SubscriptionStatsResponse {
        active,
        as_of,
        comparison: NO_HISTORY,
    })
    .into_response())
}

#[derive(Debug, Serialize)]
struct DriverStatsResponse {
    activated: u64,
}

/// Headcount for the dashboard overview card: drivers an admin has switched on.
///
/// Answers with an object rather than a bare number so a second figure can be
/// added later without breaking the clients reading this one.
async fn driver_counts(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let activated = ctx
        .db
        .activated_driver_count()
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(DriverStatsResponse { activated }).into_response())
}

#[derive(Debug, Serialize)]
struct DriverProfileResponse {
    id: String,
    first_name: Option<String>,
    last_name: Option<String>,
    email: Option<String>,
    phone: Option<String>,
    photo_id: Option<String>,
    activated: Option<bool>,
    has_onboarded: Option<bool>,
    created_at: DateTimeWithTimeZone,
}

/// One driver's detail header — name, decrypted email/phone, status. Contact is
/// envelope-decrypted here on the private plane only, never on a public route.
async fn driver_profile(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let row = ctx
        .db
        .get_driver_detail(&driver_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("driver not found".into()))?;

    // Decrypt contact only when the envelope material is present. Accounts that
    // predate key storage have an empty key blob and can't be recovered — we
    // return the rest of the profile without contact rather than erroring.
    let (email, phone) = match (row.contact_data, row.nonce, row.encrypted_key)
    {
        (Some(cd), Some(nonce), Some(key)) if !key.is_empty() => {
            match extract_contact_info(&cd, &nonce, &key).await {
                Ok((email, phone)) => (Some(email), Some(phone)),
                Err(e) => {
                    tracing::warn!(
                        "admin: failed to decrypt contact for {driver_id}: {e:?}"
                    );
                    (None, None)
                }
            }
        }
        _ => (None, None),
    };

    Ok(Json(DriverProfileResponse {
        id: row.id,
        first_name: row.first_name,
        last_name: row.last_name,
        email,
        phone,
        photo_id: row.photo_id,
        activated: row.activated,
        has_onboarded: row.has_onboarded,
        created_at: row.created_at,
    })
    .into_response())
}

/// Stream a driver's decrypted profile photo. Decryption stays on the private
/// plane (same envelope scheme as the document images).
async fn driver_photo(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let blob = ctx
        .db
        .get_driver_photo_ref(&driver_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("driver photo not found".into()))?;

    let bucket = &ctx.config.bucket;
    let path_id = format!("driver-docs/{}/{}", driver_id, blob.photo_id);
    let data = ctx
        .config
        .aws_credentials()
        .get_uploaded_file_from_s3(
            &path_id,
            bucket,
            &blob.encrypted_key,
            &blob.nonce,
        )
        .await?;

    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg".to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        data,
    )
        .into_response())
}

/// Approve or reject a driver's profile photo — reviewed like a document, but
/// keyed by driver since the photo has no document row.
async fn review_driver_photo(
    Path(driver_id): Path<String>,
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<ReviewReq>,
) -> Result<StatusCode, AppError> {
    let reviewed_by = acting_admin(&headers)?;

    let (status, reason_code, reason_note) = if body.approve {
        (DocumentReviewStatus::Approved, None, None)
    } else {
        let (code, note) = body.resolve_reason();
        (DocumentReviewStatus::Rejected, code, note)
    };

    ctx.db
        .review_driver_photo(
            &driver_id,
            status,
            &reviewed_by,
            reason_code,
            reason_note,
        )
        .await?;
    Ok(StatusCode::OK)
}

// ---------------------------------------------------------------------------
// Driver onboarding document verification
// ---------------------------------------------------------------------------

/// Parse the `{kind}` path segment into a [`DocKind`].
fn parse_kind(kind: &str) -> Result<DocKind, AppError> {
    match kind.to_ascii_lowercase().as_str() {
        "document" | "documents" => Ok(DocKind::Document),
        "identity" => Ok(DocKind::Identity),
        other => Err(AppError::ValidationError(format!(
            "unknown document kind '{other}'"
        ))),
    }
}

/// Read the acting admin's id from the `x-acting-admin` header the BFF sets.
/// The BFF has already authenticated the human; we only record who acted.
pub(crate) fn acting_admin(headers: &HeaderMap) -> Result<String, AppError> {
    headers
        .get("x-acting-admin")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            AppError::ValidationError("missing x-acting-admin header".into())
        })
}

/// Every version of one of a driver's documents, newest first — the trail
/// behind the single row `list_documents` returns.
async fn document_history(
    Path((driver_id, doc_type)): Path<(String, String)>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let doc_type = crate::schemas::docs::DriverDocumentType::from_str(
        &doc_type,
    )
    .map_err(|_| {
        AppError::ValidationError(format!("unknown document type '{doc_type}'"))
    })?;
    let versions = ctx
        .db
        .driver_document_history(&driver_id, doc_type)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(versions).into_response())
}

/// List a driver's active documents with their current review state.
async fn list_documents(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let docs = ctx
        .db
        .list_driver_documents(&driver_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(docs).into_response())
}

#[derive(Debug, Deserialize)]
struct ReviewReq {
    /// `true` approves the document, `false` rejects it.
    approve: bool,
    /// Structured rejection reason. Required on rejection for new callers; see
    /// [`ReviewReq::resolve_reason`] for how older callers are handled.
    reason_code: Option<DocumentRejectReason>,
    /// Free-text elaboration; required when `reason_code` is `OTHER`.
    reason_note: Option<String>,
    /// Legacy free-text reason, kept so a client that has not yet been updated
    /// to send `reason_code` still works.
    reason: Option<String>,
}

impl ReviewReq {
    /// Resolve the request into `(reason_code, reason_note)`.
    ///
    /// A caller that sends only the legacy `reason` string is treated as
    /// `OTHER` carrying that text — which is exactly how the migration
    /// backfilled the rows that already existed. This is what lets the admin UI
    /// keep working unchanged while it moves over to codes.
    fn resolve_reason(&self) -> (Option<DocumentRejectReason>, Option<&str>) {
        match self.reason_code {
            Some(code) => {
                let note = self
                    .reason_note
                    .as_deref()
                    .or(self.reason.as_deref())
                    .filter(|s| !s.trim().is_empty());
                (Some(code), note)
            }
            None => match self.reason.as_deref() {
                Some(text) if !text.trim().is_empty() => {
                    (Some(DocumentRejectReason::Other), Some(text))
                }
                _ => (None, None),
            },
        }
    }
}

/// Approve or reject one uploaded document.
async fn review_document(
    Path((kind, doc_id)): Path<(String, i64)>,
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<ReviewReq>,
) -> Result<StatusCode, AppError> {
    let kind = parse_kind(&kind)?;
    let reviewed_by = acting_admin(&headers)?;

    let (status, reason_code, reason_note) = if body.approve {
        (DocumentReviewStatus::Approved, None, None)
    } else {
        let (code, note) = body.resolve_reason();
        (DocumentReviewStatus::Rejected, code, note)
    };

    // Errors propagate as themselves rather than being flattened into a 500:
    // a stale review screen must see 409, and a missing reason must see 400.
    ctx.db
        .review_document(
            kind,
            doc_id,
            status,
            &reviewed_by,
            reason_code,
            reason_note,
        )
        .await?;
    Ok(StatusCode::OK)
}

/// All billing plans, for the admin to choose from when activating a driver.
async fn list_plans(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let plans = ctx
        .db
        .list_plans()
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(plans).into_response())
}

#[derive(Debug, Serialize)]
struct ReadinessResponse {
    /// `true` when `blockers` is empty — the driver is clear to go live.
    ready: bool,
    /// Human-readable reasons activation is still blocked (empty when ready).
    blockers: Vec<String>,
}

/// Report whether a driver can be activated yet, and if not, why. Lets the admin
/// UI render a readiness checklist before attempting the (hard-guarded) activate.
async fn driver_readiness(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let blockers = ctx
        .db
        .driver_activation_blockers(&driver_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(ReadinessResponse {
        ready: blockers.is_empty(),
        blockers,
    })
    .into_response())
}

#[derive(Debug, Deserialize)]
struct UnlockDocumentReq {
    /// Why the document is being reopened. Optional on the wire, but the whole
    /// value of the row afterwards is being able to answer "why was this
    /// verified ID allowed to change".
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct UnlockDocumentResponse {
    grant_id: i64,
    granted_at: DateTimeWithTimeZone,
}

/// Reopen one approved document so the driver can replace it once.
///
/// An approved document is frozen against resubmission, and documents with no
/// expiry — the national ID, the passport, the profile photo, the KRA PIN —
/// never thaw on their own. This is the only way back for a driver whose
/// identity document genuinely changed, because an already-reviewed document
/// cannot be re-reviewed either.
///
/// The grant is spent by the next submission, so unlocking permits exactly one
/// replacement. Unlocking twice is idempotent rather than banking two.
async fn unlock_document(
    Path((driver_id, kind, document_type)): Path<(String, String, String)>,
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<UnlockDocumentReq>,
) -> Result<Response, AppError> {
    let granted_by = acting_admin(&headers)?;

    if !crate::queries::resubmission::is_known_kind(&kind) {
        return Err(AppError::ValidationError(format!(
            "unknown document kind '{kind}' (expected DOCUMENT, IDENTITY or \
             PHOTO)"
        )));
    }

    // The driver has to exist before we hand out a grant against them: the FK
    // would catch it, but as an opaque database error rather than a 404 the
    // dashboard can show.
    if ctx
        .db
        .get_driver_detail(&driver_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .is_none()
    {
        return Err(AppError::NotFound("driver not found".into()));
    }

    let grant = crate::queries::resubmission::grant_unlock(
        ctx.db.conn(),
        &driver_id,
        &kind,
        &document_type,
        &granted_by,
        body.reason.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    )
    .await
    .map_err(|e| AppError::InternalError(e.to_string()))?;

    Ok(Json(UnlockDocumentResponse {
        grant_id: grant.id,
        granted_at: grant.granted_at,
    })
    .into_response())
}

#[derive(Debug, Deserialize)]
struct ActivateReq {
    activate: bool,
    /// Required when activating: the billing plan the driver's free trial starts
    /// on (the driver does not pick a plan during onboarding). Ignored on revoke.
    #[serde(default)]
    plan_id: Option<String>,
    /// Activate even though this driver's handset is already used by another
    /// activated account (DEVICE_IDENTITY Stage 3).
    ///
    /// The appeal path, and it has to exist. A shared handset is not proof of
    /// anything — family, a borrowed phone at a recruitment drive, staff
    /// testing — so without a way for an admin to say "I looked at both
    /// accounts and this one is genuine", a wrongly-caught driver would be
    /// stuck forever and the rule would be worse than no rule.
    ///
    /// Every use is logged as `tag=device_override`. That count IS the
    /// false-positive rate: if it tracks the block count, the rule is wrong.
    #[serde(default)]
    override_device_collision: bool,
}

/// Confirm (or revoke) a driver's go-live activation. Going live is hard-guarded
/// server-side: every required document + the photo must be APPROVED and at
/// least one vehicle category assigned (see `driver_activation_blockers`).
/// Revoking activation is never blocked — an admin can always pull a driver.
async fn activate_driver(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<ActivateReq>,
) -> Result<StatusCode, AppError> {
    if body.activate {
        let blockers = ctx
            .db
            .driver_activation_blockers(&driver_id)
            .await
            .map_err(|e| AppError::InternalError(e.to_string()))?;
        if !blockers.is_empty() {
            return Err(AppError::ValidationError(format!(
                "Cannot activate driver: {}",
                blockers.join("; ")
            )));
        }

        // Going live starts the driver's 14-day free trial on the plan the admin
        // selected (the driver picks no plan during onboarding, so it must be
        // supplied here).
        let plan_id =
            body.plan_id.as_deref().filter(|s| !s.is_empty()).ok_or_else(
                || {
                    AppError::ValidationError(
                        "Cannot activate driver: a subscription plan must be \
                     selected"
                            .to_string(),
                    )
                },
            )?;
        ctx.db
            .start_driver_trial(&driver_id, plan_id, 14)
            .await
            .map_err(|e| AppError::InternalError(e.to_string()))?;

        // Stage 3 of DEVICE_IDENTITY. Detection runs BEFORE the flag is
        // flipped, because the strongest outcome allowed here is "leave this
        // one for a human" -- and once `activated` is true there is nothing
        // left to withhold.
        //
        // A collision is not evidence of fraud. Family sharing a phone, a
        // borrowed handset at a recruitment drive, and staff testing all land
        // here too, which is why the maximum automated outcome is a refused
        // activation the admin can simply repeat after looking at both
        // accounts. Nobody is banned, deactivated, or locked out of logging in.
        if let Some(block) = device_collision_block(
            &ctx,
            &driver_id,
            body.override_device_collision,
        )
        .await
        {
            return Err(block);
        }
    }

    ctx.db
        .activate_driver(&driver_id, body.activate)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;

    // Going live is the "KYC approved" event for the referral programme: if
    // this driver was referred, reward the referrer now. Idempotent (a
    // re-activation never double-rewards) and never fails the activation —
    // reward problems are logged and recoverable, a blocked go-live is not.
    if body.activate {
        // Tell the driver their account is live. Off the request path and
        // best-effort — a mail hiccup must never fail the activation.
        spawn_activation_email(ctx.clone(), driver_id.clone());

        let reward_type =
            ReferralRewardType::from_config(&ctx.config.referral_reward_type);
        let reward_value = Decimal::try_from(ctx.config.referral_reward_value)
            .unwrap_or_default();
        match ctx
            .db
            .reward_referral_on_activation(
                &driver_id,
                reward_type,
                reward_value,
            )
            .await
        {
            Ok(Some(outcome)) => notify_referrer(&ctx, outcome),
            Ok(None) => {}
            Err(e) => tracing::error!(
                driver_id,
                "failed to issue referral reward on activation: {e:?}"
            ),
        }

        // This driver got through, so any collision recorded against them has
        // been dealt with -- an admin looked at both accounts and decided this
        // one is genuine. Stopping the clock here is what makes
        // time-to-resolution measurable without a separate workflow, and that
        // number is the one that says whether the rule is too tight.
        match crate::queries::device_identity::resolve_open_collisions(
            &ctx.db, &driver_id,
        )
        .await
        {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                driver_id,
                "tag=device_collision_resolved collisions={n}"
            ),
            Err(e) => tracing::error!(
                driver_id,
                "tag=device_collision_resolve_failed {e:?}"
            ),
        }
    } else {
        // Revoking an activation has to reach a driver who is working right
        // now. `driver.activated` is checked at go_online and accept_ride, so
        // they cannot take new rides either way — this stops them being offered
        // any in the meantime.
        evict_from_dispatch(&ctx, &driver_id).await;

        // The eligibility gate covers the two earning endpoints; everything
        // else — profile PII, earnings, ride history — was still readable for
        // the remaining life of a 90-day token. Cutting the sessions closes
        // that, and is what makes a revoked activation take effect now rather
        // than whenever the token happens to run out.
        if let Err(e) = crate::queries::session_revocation::revoke_sessions(
            &ctx.db, &ctx.redis, &driver_id,
        )
        .await
        {
            tracing::error!(
                "tag=revoke_on_deactivate_failed driver_id={driver_id} \
                 (their token remains valid until it expires): {e:?}"
            );
        }
    }

    Ok(StatusCode::OK)
}

/// The admin-authored template sent when a driver is activated.
const ACTIVATION_EMAIL_SLUG: &str = "activation-email";

/// Send the driver their "account activated" email off the request path. Never
/// blocks or fails the activation: it is a no-op when email is disabled, the
/// driver has no recoverable contact, or no published `activation-email`
/// template exists yet.
fn spawn_activation_email(ctx: Arc<APIContext>, driver_id: String) {
    if !ctx.config.email_enabled() {
        return;
    }

    tokio::spawn(async move {
        let detail = match ctx.db.get_driver_detail(&driver_id).await {
            Ok(Some(d)) => d,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(
                    "activation email: driver lookup failed for {driver_id}: {e:?}"
                );
                return;
            }
        };

        // Decrypt contact only when the envelope material is present (same rule
        // as `driver_profile`); accounts predating key storage simply skip.
        let email = match (
            detail.contact_data,
            detail.nonce,
            detail.encrypted_key,
        ) {
            (Some(cd), Some(nonce), Some(key)) if !key.is_empty() => {
                match extract_contact_info(&cd, &nonce, &key).await {
                    Ok((email, _phone)) => email,
                    Err(e) => {
                        tracing::warn!(
                            "activation email: failed to decrypt contact for {driver_id}: {e:?}"
                        );
                        return;
                    }
                }
            }
            _ => return,
        };
        if email.trim().is_empty() {
            return;
        }

        let context = serde_json::json!({ "first_name": detail.first_name });
        match ctx
            .email
            .send_template_by_slug(
                &ctx.db,
                ACTIVATION_EMAIL_SLUG,
                vec![email],
                &context,
            )
            .await
        {
            Ok(Some(receipt)) => tracing::info!(
                "sent activation email to driver {driver_id}, id={}",
                receipt.id
            ),
            Ok(None) => tracing::debug!(
                "no published '{ACTIVATION_EMAIL_SLUG}' template; skipping activation email"
            ),
            Err(e) => tracing::error!(
                "failed to send activation email to {driver_id}: {e}"
            ),
        }
    });
}

/// Push the "you earned a reward" notification to the referrer. Fired only on
/// a FRESH reward issuance; runs in the background and never blocks or fails
/// the activation request.
fn notify_referrer(ctx: &Arc<APIContext>, outcome: RewardOutcome) {
    let RewardOutcome {
        referrer_id,
        referred_name,
        reward_type,
        reward_value,
    } = outcome;

    let message = match reward_type {
        ReferralRewardType::CashCredit => format!(
            "{referred_name} just went live. KES {reward_value} has been \
             added to your wallet."
        ),
        ReferralRewardType::SubscriptionDays => format!(
            "{referred_name} just went live. You earned {reward_value} free \
             subscription days."
        ),
        ReferralRewardType::Badge => {
            format!("{referred_name} just went live. You earned a new badge!")
        }
    };

    crate::notif::spawn_notify(
        ctx.db.clone(),
        ctx.notif.clone(),
        referrer_id.clone(),
        move |b| {
            b.title("You earned a referral reward! 🎉")
                .message(message)
                .android_channel("referral-reward")
                .android_color("#ed1380")
                .android_tag(format!("referral-reward-{referrer_id}"))
                .click_action("OPEN_REFERRALS")
        },
    );
}

/// One selectable vehicle category for the dashboard's "Qualifying categories"
/// picker.
#[derive(Debug, Serialize)]
struct CategoryOption {
    /// The value to send back to `PUT .../categories` — the canonical enum
    /// value (e.g. `"Auto"`), so the picker can never drift from what the core
    /// accepts.
    value: VehicleCategory,
    /// Human-readable label for the checkbox.
    label: String,
    /// Exclusive categories (Bike, Women, Auto) serve only their own request
    /// type and cannot be combined with the tiered set (Swift–Executive).
    exclusive: bool,
}

/// The canonical set of vehicle categories the admin can assign, sourced from
/// the `VehicleCategory` enum (not the DB) so the list always matches the
/// values the core accepts and automatically includes new categories like
/// `Auto`. Ordered as declared: the tiered set first, then the exclusive ones.
async fn list_vehicle_categories() -> Result<Response, AppError> {
    let categories: Vec<CategoryOption> = VehicleCategory::iter()
        .map(|c| CategoryOption {
            label: c.to_string(),
            // A category is exclusive when it serves only itself. Swift also
            // serves only itself but is the base tier of the shared chain, so
            // it is explicitly excluded.
            exclusive: c != VehicleCategory::Swift
                && c.eligible_serving_categories() == vec![c],
            value: c,
        })
        .collect();

    Ok(Json(categories).into_response())
}

/// The driver's vehicle info + the categories it currently qualifies for. The
/// admin reviews this alongside the documents to decide which categories to
/// assign.
async fn driver_vehicle(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let data =
        ctx.db.get_driver_vehicle_and_categories(&DriverId(driver_id)).await?;
    Ok(Json(data).into_response())
}

#[derive(Debug, Deserialize)]
struct SetQualifyingReq {
    vehicle_id: String,
    /// The categories the vehicle qualifies for. Replaces the prior set; the
    /// driver's active choice is preserved for any retained category.
    categories: Vec<VehicleCategory>,
}

/// Assign the categories a driver's vehicle qualifies for, after reviewing the
/// vehicle info + documents. The driver then chooses which to serve.
async fn set_qualifying_categories(
    Path(driver_id): Path<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<SetQualifyingReq>,
) -> Result<StatusCode, AppError> {
    ctx.db
        .set_driver_qualifying_categories(
            &driver_id,
            &body.vehicle_id,
            &body.categories,
        )
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct ImageQuery {
    /// `back` selects the reverse side of an identity document.
    side: Option<String>,
}

/// Stream a decrypted document image. Decryption happens here, on the private
/// plane only — the plaintext never leaves through a public route.
async fn document_image(
    Path((kind, doc_id)): Path<(String, i64)>,
    Query(q): Query<ImageQuery>,
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Response, AppError> {
    let kind = parse_kind(&kind)?;
    let back = q.side.as_deref() == Some("back");

    let blob = ctx
        .db
        .get_document_blob_ref(kind, doc_id, back)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("document not found".into()))?;

    let bucket = &ctx.config.bucket;
    let path_id = format!("driver-docs/{}/{}", blob.driver_id, blob.file_id);
    let data = ctx
        .config
        .aws_credentials()
        .get_uploaded_file_from_s3(
            &path_id,
            bucket,
            &blob.encrypted_key,
            &blob.nonce,
        )
        .await?;

    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg".to_string()),
            (header::CONTENT_DISPOSITION, "inline".to_owned()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        data,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use redis_store::r_types::{GeoPoint, Latitude, Longitude};

    use super::LiveLocation;
    use crate::types::{DriverId, DriverLocation, TimeStamp, VehicleCategory};

    fn fix(lat: f64, lng: f64, received: bool) -> DriverLocation {
        DriverLocation {
            timestamp: TimeStamp(Utc::now()),
            location: GeoPoint {
                lat: Latitude(lat),
                lon: Longitude(lng),
            },
            distance: None,
            driver_id: DriverId("d".to_string()),
            vehicle_category: VehicleCategory::Swift,
            received_at: received.then(Utc::now),
            accuracy_m: Some(-1.0),
            heading: Some(f64::NAN),
        }
    }

    #[test]
    fn a_plausible_fix_is_reported() {
        let loc = LiveLocation::from_fix(fix(-1.28, 36.81, true)).unwrap();
        assert_eq!((loc.lat, loc.lng), (-1.28, 36.81));
        assert_eq!(loc.accuracy_m, None, "negative accuracy is dropped");
        assert_eq!(loc.heading, None, "a NaN heading is dropped");
        assert!(Utc::now() - loc.received_at < Duration::seconds(5));
    }

    #[test]
    fn placeholder_and_impossible_coordinates_are_not_reported() {
        for (lat, lng) in
            [(0.0, 0.0), (91.0, 36.8), (-1.28, 181.0), (f64::NAN, 36.8)]
        {
            assert!(
                LiveLocation::from_fix(fix(lat, lng, true)).is_none(),
                "({lat}, {lng}) must not reach the map"
            );
        }
    }

    #[test]
    fn a_fix_with_no_server_time_is_not_reported() {
        assert!(LiveLocation::from_fix(fix(-1.28, 36.81, false)).is_none());
    }
}
