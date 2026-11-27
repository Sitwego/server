//! Rider-facing safety endpoints (JWT; `sub` is the rider's profile id).
//!
//! Authorization never trusts the request: the caller must be the ride's
//! `customer_id` to raise an alert, and the incident's `rider_id` for every
//! `{id}` route. Anything else is a 404, so incident ids cannot be probed.

use std::sync::Arc;

use axum::{Extension, Json, extract::Path, http::StatusCode};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::APIContext;
use crate::queries::safety::{LocationPing, SafetyQueries};
use crate::safety::{IncidentSource, TriggerEffect, paging, routes};

/// How long after a ride ends the rider can still raise an alert on it.
/// Trouble at or just after drop-off is real; a week-old ride is not an
/// emergency channel.
const ALERT_GRACE_AFTER_END_S: i64 = 2 * 60 * 60;

#[derive(Debug, Deserialize)]
pub struct CreateIncidentBody {
    pub ride_id: String,
    pub source: IncidentSource,
    pub rider_location: Option<LocationPing>,
}

#[derive(Debug, Serialize)]
pub struct IncidentStatusResponse {
    pub incident_id: String,
    pub status: String,
    /// First name of the agent handling it, once acknowledged.
    pub assigned_name: Option<String>,
    pub updated_at: chrono::DateTime<chrono::FixedOffset>,
}

fn not_found() -> AppError {
    AppError::NotFound("Incident not found".into())
}

/// Shipped dark: with `SAFETY_INCIDENTS_ENABLED` off the routes behave as if
/// they did not exist, and the app keeps its offline behaviour.
fn ensure_enabled(ctx: &APIContext) -> Result<(), AppError> {
    if ctx.config.safety_incidents_enabled {
        Ok(())
    } else {
        Err(AppError::NotFound("Not found".into()))
    }
}

/// The configured emergency number, or 999 when it cannot be read.
pub async fn emergency_number(ctx: &APIContext) -> String {
    match ctx.db.safety_config().await {
        Ok(config) => config.emergency_number,
        Err(err) => {
            warn!(tag = "safety", error = ?err, "No safety config; using 999");
            "999".to_string()
        }
    }
}

/// `POST /api/safety/incidents` — the sheet was opened, or the alert pressed.
///
/// Idempotent per ride: it always returns the ride's single incident. Not
/// rate-limited on purpose: it must never refuse a rider with a live ride,
/// and the work it does is bounded (one row per ride, one page per tier).
pub async fn create_incident(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Json(body): Json<CreateIncidentBody>,
) -> Result<(StatusCode, Json<IncidentStatusResponse>), AppError> {
    ensure_enabled(&ctx)?;
    let ride = ctx
        .db
        .ride_for_incident(&body.ride_id)
        .await?
        .filter(|ride| ride.customer_id == rider_id)
        .ok_or_else(|| AppError::NotFound("Ride not found".into()))?;
    if !ride.accepts_alerts(ALERT_GRACE_AFTER_END_S) {
        let number = emergency_number(&ctx).await;
        return Err(AppError::Conflict(format!(
            "This ride is no longer active. Call {number} if you are in danger."
        )));
    }

    // Keep the booked route with the incident: the dispatcher's copy expires.
    let mut snapshot = ride.snapshot();
    snapshot.route = routes::booked_route(&ctx, &ride.ride_id).await;
    let result = ctx
        .db
        .record_trigger(&ride, snapshot, body.source, body.rider_location)
        .await?;
    let incident = &result.incident;

    if let TriggerEffect::Opened { reopened } = result.effect {
        warn!(
            tag = "safety",
            incident_id = %incident.id,
            ride_id = %incident.ride_id,
            reopened,
            "SAFETY ALERT raised; paging on-call"
        );
        // The incident is committed; page now rather than waiting for the
        // next sweep. If this task dies, the sweep pages within 15 s.
        let ctx = ctx.clone();
        let id = incident.id.clone();
        tokio::spawn(async move { paging::escalate(&ctx, Some(&id)).await });
    } else {
        info!(
            tag = "safety",
            incident_id = %incident.id,
            source = body.source.as_str(),
            "Safety trigger recorded"
        );
    }

    Ok((
        StatusCode::OK,
        Json(IncidentStatusResponse {
            incident_id: incident.id.clone(),
            status: incident.status.clone(),
            assigned_name: incident.assigned_name.clone(),
            updated_at: incident.updated_at,
        }),
    ))
}

/// `GET /api/safety/incidents/{id}` — the safety sheet's status line.
pub async fn get_incident(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Path(incident_id): Path<String>,
) -> Result<Json<IncidentStatusResponse>, AppError> {
    ensure_enabled(&ctx)?;
    let incident = ctx
        .db
        .rider_incident(&incident_id, &rider_id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(IncidentStatusResponse {
        incident_id: incident.id,
        status: incident.status,
        assigned_name: incident.assigned_name,
        updated_at: incident.updated_at,
    }))
}

/// `POST /api/safety/incidents/{id}/location` — a rider position ping.
pub async fn add_location(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Path(incident_id): Path<String>,
    Json(ping): Json<LocationPing>,
) -> Result<StatusCode, AppError> {
    ensure_enabled(&ctx)?;
    if !ping.is_valid() {
        return Err(AppError::ValidationError("Invalid location".into()));
    }
    let incident = ctx
        .db
        .rider_incident(&incident_id, &rider_id)
        .await?
        .ok_or_else(not_found)?;
    if !incident.status()?.is_live() {
        // Not an error the app should surface: it just stops pinging.
        return Ok(StatusCode::NO_CONTENT);
    }
    ctx.db.add_rider_location(&incident.id, &ping).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/safety/incidents/{id}/safe` — "I'm safe". Never closes or
/// deletes the incident: an agent still reviews it.
pub async fn mark_safe(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(rider_id): Extension<String>,
    Path(incident_id): Path<String>,
) -> Result<Json<IncidentStatusResponse>, AppError> {
    ensure_enabled(&ctx)?;
    let (incident, changed) = ctx
        .db
        .mark_rider_safe(&incident_id, &rider_id)
        .await?
        .ok_or_else(not_found)?;
    if changed {
        info!(tag = "safety", incident_id = %incident.id, "Rider marked safe");
        let ctx = ctx.clone();
        let (id, round) = (incident.id.clone(), incident.reopen_count);
        tokio::spawn(async move {
            paging::notify_rider_safe(&ctx, &id, round).await;
        });
    }
    Ok(Json(IncidentStatusResponse {
        incident_id: incident.id,
        status: incident.status,
        assigned_name: incident.assigned_name,
        updated_at: incident.updated_at,
    }))
}

#[derive(Debug, Serialize)]
pub struct RiderSafetyConfig {
    /// Whether the app may tell a rider "Sitwego Safety has been alerted".
    /// Off until the on-call rota is live (the go-live checklist).
    pub alerts_enabled: bool,
    pub emergency_number: String,
    pub support_line: Option<String>,
}

/// `GET /api/safety/config` — what the app needs, so changing it needs no
/// release.
pub async fn rider_config(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<RiderSafetyConfig>, AppError> {
    ensure_enabled(&ctx)?;
    let config = ctx.db.safety_config().await?;
    Ok(Json(RiderSafetyConfig {
        alerts_enabled: config.enabled,
        emergency_number: config.emergency_number,
        support_line: config.support_line,
    }))
}
