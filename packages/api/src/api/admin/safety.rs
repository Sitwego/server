//! Admin-plane safety routes: the incident queue, the incident page, and the
//! on-call rota and settings behind them.
//!
//! Served on the private listener behind `X-Internal-Token` like the rest of
//! the admin plane. Every mutation needs `X-Acting-Admin` and lands on the
//! incident's own timeline with that id, so the core can answer "who
//! acknowledged this" from its own data. The BFF additionally audits reads of
//! an incident, because they reveal a rider's live location and phone number.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    http::HeaderMap,
    routing::{get, patch, post},
};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use utils::hashing_algo::extract_contact_info;

use super::acting_admin as actor;
use crate::APIContext;
use crate::cache::read_writer::get_driver_location_info;
use crate::queries::safety::{
    ConfigUpdate, IncidentEventRow, IncidentLocationRow, IncidentRow,
    OncallInput, OncallPatch, OncallRow, QueueFilter, SafetyConfigRow,
    SafetyQueries,
};
use crate::safety::{
    AgentAction, IncidentOutcome, IncidentStatus, paging, routes,
};
use crate::types::DriverId;

pub fn routes() -> Router {
    Router::new()
        .route("/admin/safety/incidents", get(list_incidents))
        .route("/admin/safety/incidents/{id}", get(get_incident))
        .route("/admin/safety/incidents/{id}/ack", post(ack_incident))
        .route("/admin/safety/incidents/{id}/note", post(note_incident))
        .route("/admin/safety/incidents/{id}/action", post(action_incident))
        .route(
            "/admin/safety/incidents/{id}/resolve",
            post(resolve_incident),
        )
        .route("/admin/safety/config", get(get_config).put(put_config))
        .route("/admin/safety/readiness", get(get_readiness))
        .route("/admin/safety/oncall", get(list_oncall).post(create_oncall))
        .route("/admin/safety/oncall/{id}", patch(update_oncall))
        .route("/admin/safety/test-page", post(test_page))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    #[serde(default)]
    status: QueueFilter,
    #[serde(default)]
    include_drills: bool,
    limit: Option<u64>,
}

async fn list_incidents(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<IncidentRow>>, AppError> {
    Ok(Json(
        ctx.db
            .list_incidents(q.status, q.include_drills, q.limit.unwrap_or(100))
            .await?,
    ))
}

#[derive(Debug, Serialize)]
struct Person {
    id: String,
    name: Option<String>,
    /// Decrypted per read; `None` if it could not be.
    phone: Option<String>,
}

#[derive(Debug, Serialize)]
struct LivePosition {
    lat: f64,
    lng: f64,
    at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize)]
struct IncidentDetail {
    incident: IncidentRow,
    events: Vec<IncidentEventRow>,
    rider: Person,
    rider_false_alarm_count: i32,
    driver: Option<Person>,
    rider_locations: Vec<IncidentLocationRow>,
    /// The car's recorded GPS fixes for the ride, `[lng, lat]` pairs.
    car_trail: Vec<[f64; 2]>,
    /// The same trail snapped to roads, when the routing server is up.
    car_route: Option<Vec<[f64; 2]>>,
    /// Pickup -> destination by road, as booked.
    planned_route: Option<Vec<[f64; 2]>>,
    /// The car's latest fix from the live tracking cache.
    car_live: Option<LivePosition>,
}

/// The decrypted phone number for a profile, if it has one.
pub(super) async fn phone_of(
    ctx: &APIContext,
    profile_id: &str,
) -> (Option<String>, i32) {
    let Ok(Some(row)) = ctx.db.profile_contact(profile_id).await else {
        return (None, 0);
    };
    let phone = if row.encrypted_key.is_empty() {
        None
    } else {
        match extract_contact_info(
            &row.contact_data,
            &row.nonce,
            &row.encrypted_key,
        )
        .await
        {
            Ok((_email, phone)) => Some(phone),
            Err(err) => {
                tracing::warn!(tag = "safety", profile_id, error = ?err,
                    "Failed to decrypt contact for incident page");
                None
            }
        }
    };
    (phone, row.safety_false_alarm_count)
}

async fn get_incident(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
) -> Result<Json<IncidentDetail>, AppError> {
    let incident = ctx
        .db
        .incident(&id)
        .await?
        .ok_or_else(|| AppError::NotFound("Incident not found".into()))?;
    let snapshot = incident.snapshot();

    let (events, rider_locations, car_trail, (rider_phone, false_alarms)) = tokio::join!(
        ctx.db.incident_events(&id),
        ctx.db.incident_locations(&id),
        ctx.db.car_trail(&incident.ride_id),
        phone_of(&ctx, &incident.rider_id),
    );

    let (driver, car_live) = match incident.driver_id.as_deref() {
        Some(driver_id) => {
            let ((phone, _), live) = tokio::join!(
                phone_of(&ctx, driver_id),
                get_driver_location_info(
                    &ctx.redis,
                    DriverId(driver_id.to_owned())
                ),
            );
            (
                Some(Person {
                    id: driver_id.to_owned(),
                    name: snapshot.driver_name.clone(),
                    phone,
                }),
                live.map(|info| LivePosition {
                    lat: info.position_info.location.lat.0,
                    lng: info.position_info.location.lon.0,
                    at: info.position_info.timestamp.0,
                }),
            )
        }
        None => (None, None),
    };

    // A missing trail must not take the incident page down with it.
    let car_trail = car_trail.unwrap_or_default();
    let planned = match (&snapshot.route, &snapshot.pickup, &snapshot.dropoff) {
        (Some(route), _, _) => Some(route.clone()),
        (None, Some(p), Some(d)) => {
            routes::planned_route(&ctx, &id, [p.lng, p.lat], [d.lng, d.lat])
                .await
        }
        _ => None,
    };
    let car_route = routes::car_route(&ctx, &id, &car_trail).await;

    Ok(Json(IncidentDetail {
        car_route,
        planned_route: planned,
        rider: Person {
            id: incident.rider_id.clone(),
            name: Some(snapshot.rider_name.clone()),
            phone: rider_phone,
        },
        rider_false_alarm_count: false_alarms,
        driver,
        events: events?,
        rider_locations: rider_locations?,
        car_trail,
        car_live,
        incident,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct AckBody {
    /// The agent's first name, shown to the rider ("Amina is on it").
    display_name: Option<String>,
}

async fn ack_incident(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    body: Option<Json<AckBody>>,
) -> Result<Json<IncidentRow>, AppError> {
    let actor = actor(&headers)?;
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let (from, row) =
        ctx.db.ack_incident(&id, &actor, body.display_name.as_deref()).await?;
    tracing::warn!(tag = "safety", incident_id = %id, actor = %actor, from = %from,
        "Safety incident acknowledged");

    tell_rider_if_picked_up(&ctx, from, &row).await;
    Ok(Json(row))
}

/// Tells the rider someone has it, the first time it is picked up: by an
/// acknowledgement, or by an agent acting on it straight away.
async fn tell_rider_if_picked_up(
    ctx: &Arc<APIContext>,
    from: IncidentStatus,
    row: &IncidentRow,
) {
    if from != IncidentStatus::Open {
        return;
    }
    let number = crate::api::safety::emergency_number(ctx).await;
    let who = row.assigned_name.clone();
    let ride_id = row.ride_id.clone();
    crate::notif::spawn_notify(
        ctx.db.clone(),
        ctx.notif.clone(),
        row.rider_id.clone(),
        move |b| {
            let title = match who {
                Some(name) => format!("{name} from Sitwego Safety is on it"),
                None => "Sitwego Safety is on it".to_string(),
            };
            b.title(title)
                .message(format!(
                    "We're calling you. If you are in immediate danger, call {number}."
                ))
                // Opens the ride, where the safety sheet shows the status.
                .data(serde_json::json!({ "type": "safety", "ride_id": ride_id }))
                .android_channel("safety")
                .high_priority()
                .content_available()
        },
    );
}

#[derive(Debug, Deserialize)]
struct NoteBody {
    text: String,
}

async fn note_incident(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<NoteBody>,
) -> Result<Json<IncidentRow>, AppError> {
    let actor = actor(&headers)?;
    Ok(Json(ctx.db.note_incident(&id, &actor, &body.text).await?))
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    kind: AgentAction,
    reference: Option<String>,
}

async fn action_incident(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<ActionBody>,
) -> Result<Json<IncidentRow>, AppError> {
    let actor = actor(&headers)?;
    let (from, row) = ctx
        .db
        .action_incident(&id, &actor, body.kind, body.reference.as_deref())
        .await?;
    tell_rider_if_picked_up(&ctx, from, &row).await;
    tracing::info!(tag = "safety", incident_id = %id, actor = %actor,
        action = body.kind.as_str(), "Safety incident action logged");
    Ok(Json(row))
}

#[derive(Debug, Deserialize)]
struct ResolveBody {
    outcome: IncidentOutcome,
    summary: String,
    police_reference: Option<String>,
}

async fn resolve_incident(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<IncidentRow>, AppError> {
    let actor = actor(&headers)?;
    let row = ctx
        .db
        .resolve_incident(
            &id,
            &actor,
            body.outcome,
            &body.summary,
            body.police_reference.as_deref(),
        )
        .await?;
    tracing::warn!(tag = "safety", incident_id = %id, actor = %actor,
        outcome = body.outcome.as_str(), "Safety incident resolved");
    Ok(Json(row))
}

async fn get_config(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<SafetyConfigRow>, AppError> {
    Ok(Json(ctx.db.safety_config().await?))
}

async fn put_config(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(update): Json<ConfigUpdate>,
) -> Result<Json<SafetyConfigRow>, AppError> {
    let actor = actor(&headers)?;
    // Going live promises riders that a person has been alerted. Turning it
    // off, or changing anything else, is never blocked.
    if update.enabled == Some(true) && !ctx.db.safety_config().await?.enabled {
        let problems = paging::readiness(&ctx).await?;
        if !problems.is_empty() {
            return Err(AppError::Conflict(format!(
                "Not ready to go live. {}",
                problems.join(" ")
            )));
        }
    }
    let row = ctx.db.update_safety_config(update, &actor).await?;
    tracing::warn!(tag = "safety", actor = %actor, enabled = row.enabled,
        tier2_s = row.escalate_tier2_after_s, tier3_s = row.escalate_tier3_after_s,
        "Safety config changed");
    Ok(Json(row))
}

#[derive(Debug, Serialize)]
struct Readiness {
    enabled: bool,
    ready: bool,
    /// What to fix, in words for the settings page.
    problems: Vec<String>,
}

/// Whether riders can be promised a response. Also answers for a switch that
/// is already on: a rota can empty out after going live.
async fn get_readiness(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<Readiness>, AppError> {
    let problems = paging::readiness(&ctx).await?;
    Ok(Json(Readiness {
        enabled: ctx.db.safety_config().await?.enabled,
        ready: problems.is_empty(),
        problems,
    }))
}

async fn list_oncall(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<Vec<OncallRow>>, AppError> {
    Ok(Json(ctx.db.oncall(None, false).await?))
}

async fn create_oncall(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(input): Json<OncallInput>,
) -> Result<Json<OncallRow>, AppError> {
    let actor = actor(&headers)?;
    let row = ctx.db.create_oncall(input).await?;
    tracing::info!(tag = "safety", actor = %actor, oncall_id = row.id, tier = row.tier,
        "On-call entry added");
    Ok(Json(row))
}

async fn update_oncall(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<i32>,
    Json(patch): Json<OncallPatch>,
) -> Result<Json<OncallRow>, AppError> {
    let actor = actor(&headers)?;
    let row = ctx.db.update_oncall(id, patch).await?;
    tracing::info!(tag = "safety", actor = %actor, oncall_id = row.id,
        active = row.active, tier = row.tier, "On-call entry updated");
    Ok(Json(row))
}

#[derive(Debug, Deserialize)]
struct TestPageBody {
    oncall_id: i32,
}

/// Sends a test page (call and/or SMS) to one person on the rota. Provider
/// failures are part of the result to show the admin, not an HTTP error.
async fn test_page(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<TestPageBody>,
) -> Result<Json<paging::RecipientResult>, AppError> {
    let actor = actor(&headers)?;
    let person =
        ctx.db.oncall_by_id(body.oncall_id).await?.ok_or_else(|| {
            AppError::NotFound("On-call entry not found".into())
        })?;
    Ok(Json(paging::send_test_page(&ctx, &person, &actor).await))
}
