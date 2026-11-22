//! Ride actions for staff.
//!
//! `POST /admin/rides/{ride_id}/cancel` is how Sitwego cancels a ride. The
//! public `/api/cancel-ride` route refuses `account_type=admin`, because it
//! only knows the caller's id and not whether they are staff. Here the BFF has
//! signed the admin in, checked the `rides.cancel` permission and written the
//! audit row before calling.
//!
//! The cancel itself is the same one the rider and driver use
//! (`api::rides::cancel_ride_as`), recorded as `canceled_by = admin`: the
//! discount is released as an admin reversal, the driver's cancel counters
//! are untouched, and both sides are told "cancelled by Sitwego support".

use std::sync::Arc;

use axum::{
    Extension, Json, Router, extract::Path, http::HeaderMap, routing::post,
};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use super::acting_admin;
use crate::APIContext;
use crate::api::rides::{
    CancelBy, CancelOutcome, cancel_ride_as, validate_cancel_text,
};
use crate::queries::ride::RideQueries;
use crate::types::{AccountType, RideId};

pub fn routes() -> Router {
    Router::new().route("/admin/rides/{ride_id}/cancel", post(cancel_ride))
}

#[derive(Debug, Deserialize)]
struct AdminCancelBody {
    /// Stored as the ride's cancel reason, as the apps' reasons are.
    reason: String,
    note: Option<String>,
}

#[derive(Debug, Serialize, PartialEq)]
struct AdminCancelResponse {
    /// `cancelled`, or `already_cancelled` when it was cancelled before this
    /// call (by anyone). Either way the ride is now cancelled.
    outcome: &'static str,
    /// The ride's status just before this call, e.g. `Accepted`.
    previous_status: String,
}

/// 404 when there is no ride row (a search before its first offer has
/// none), 410 when the ride is completed or another request closed it first.
async fn cancel_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    headers: HeaderMap,
    Path(ride_id): Path<RideId>,
    Json(body): Json<AdminCancelBody>,
) -> Result<Json<AdminCancelResponse>, AppError> {
    let admin = acting_admin(&headers)?;
    let (reason, note) =
        validate_cancel_text(&body.reason, body.note.as_deref())?;

    let Some(ride) = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?
    else {
        return Err(AppError::NotFound("Ride not found".to_string()));
    };
    let previous_status = format!("{:?}", ride.request_status);

    // The ride id stands in for the path id, as the rider app sends it.
    let ride_path_id = ride_id.0.clone();
    let outcome = cancel_ride_as(
        &ctx,
        CancelBy {
            route: "admin_cancel_ride",
            role: AccountType::Admin,
            caller: &admin,
        },
        &ride_id,
        ride,
        reason,
        note,
        &ride_path_id,
    )
    .await?;

    Ok(Json(AdminCancelResponse {
        outcome: outcome_label(outcome),
        previous_status,
    }))
}

fn outcome_label(outcome: CancelOutcome) -> &'static str {
    match outcome {
        CancelOutcome::Cancelled => "cancelled",
        CancelOutcome::AlreadyCancelled => "already_cancelled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_have_stable_labels() {
        assert_eq!(outcome_label(CancelOutcome::Cancelled), "cancelled");
        assert_eq!(
            outcome_label(CancelOutcome::AlreadyCancelled),
            "already_cancelled"
        );
    }

    #[test]
    fn the_body_takes_a_reason_and_an_optional_note() {
        let b: AdminCancelBody =
            serde_json::from_str(r#"{"reason":"Safety"}"#).unwrap();
        assert_eq!(b.reason, "Safety");
        assert!(b.note.is_none());
        assert!(serde_json::from_str::<AdminCancelBody>(r#"{}"#).is_err());
    }
}
