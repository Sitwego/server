//! Admin-plane routes for driver safety cases.
//!
//! The BFF has signed the admin in and checked their permission, and audits
//! every view and change. What the core adds: every mutation needs
//! `X-Acting-Admin` and lands on the case's own timeline with that id, and
//! the two things an agent seldom needs (phone numbers, an exact position)
//! are not part of a case at all. They are asked for one at a time, and each
//! time is recorded.

use std::sync::Arc;

use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use chrono::{DateTime, FixedOffset, Utc};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use utils::hashing_algo::{DecryptingRecord, decrypt_data};

use super::acting_admin as actor;
use super::safety::phone_of;
use crate::APIContext;
use crate::api::driver_safety::{check_text, seal};
use crate::queries::safety::{
    DriverSettingsUpdate, SafetyConfigRow, SafetyQueries,
};
use crate::queries::safety_cases::{
    self as store, CaseEventRow, CaseFilter, CaseLocationRow, CaseRow,
    QueuedCase, StatementRow,
};
use crate::queries::safety_metrics::{self, Metrics};
use crate::safety::AgentAction;
use crate::safety::cases::{CaseKind, CaseOutcome, CaseStatus, Severity};
use crate::safety::paging;

pub fn routes() -> Router {
    Router::new()
        .route("/admin/safety/cases", get(list))
        .route("/admin/safety/cases/metrics", get(metrics))
        .route("/admin/safety/cases/{id}", get(detail))
        .route("/admin/safety/cases/{id}/ack", post(ack))
        .route("/admin/safety/cases/{id}/assign", post(assign))
        .route("/admin/safety/cases/{id}/investigate", post(investigate))
        .route("/admin/safety/cases/{id}/note", post(note))
        .route("/admin/safety/cases/{id}/action", post(action))
        .route("/admin/safety/cases/{id}/escalate", post(escalate))
        .route("/admin/safety/cases/{id}/resolve", post(resolve))
        .route("/admin/safety/cases/{id}/reopen", post(reopen))
        .route("/admin/safety/cases/{id}/hold", post(hold))
        .route("/admin/safety/cases/{id}/reveal", post(reveal))
        .route("/admin/safety/driver-settings", put(put_settings))
        .route("/admin/safety/driver-readiness", get(readiness))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    /// Open cases, plus closed ones with new details. Default.
    #[serde(default = "yes")]
    live: bool,
    status: Option<CaseStatus>,
    kind: Option<CaseKind>,
    severity: Option<Severity>,
    #[serde(default)]
    include_drills: bool,
    limit: Option<u64>,
}

fn yes() -> bool {
    true
}

async fn list(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<QueuedCase>>, AppError> {
    let filter = CaseFilter {
        live: q.live,
        status: q.status,
        kind: q.kind,
        severity: q.severity,
        include_drills: q.include_drills,
        limit: q.limit.unwrap_or(100),
    };
    Ok(Json(store::list(&ctx.db, &filter).await?))
}

#[derive(Debug, Serialize)]
struct Statement {
    author_type: String,
    author_id: String,
    purpose: String,
    /// `None` if it could not be decrypted just now.
    text: Option<String>,
    created_at: DateTime<FixedOffset>,
}

/// Roughly where, without saying exactly where: about a kilometre.
#[derive(Debug, Serialize)]
struct Area {
    lat: f64,
    lng: f64,
    accuracy_m: Option<f32>,
    /// `None`: the age of the fix is unknown.
    sampled_at: Option<DateTime<FixedOffset>>,
    received_at: DateTime<FixedOffset>,
}

impl From<&CaseLocationRow> for Area {
    fn from(l: &CaseLocationRow) -> Self {
        let coarse = |d: f64| (d * 100.0).round() / 100.0;
        Self {
            lat: coarse(l.lat),
            lng: coarse(l.lng),
            accuracy_m: l.accuracy_m,
            sampled_at: l.sampled_at,
            received_at: l.received_at,
        }
    }
}

#[derive(Debug, Serialize)]
struct CaseDetail {
    case: CaseRow,
    events: Vec<CaseEventRow>,
    statements: Vec<Statement>,
    area: Option<Area>,
}

async fn open_statement(row: StatementRow) -> Statement {
    let opened = decrypt_data(&DecryptingRecord {
        ciphertext: &row.ciphertext,
        nonce: &row.nonce,
        // Not read back: the wrapped key names its own KMS key.
        key_id: String::new(),
        encrypted_key: &row.encrypted_key,
    })
    .await;
    let text = match opened {
        Ok(bytes) => String::from_utf8(bytes).ok(),
        Err(err) => {
            tracing::warn!(tag = "safety", statement_id = row.id, error = ?err,
                "Cannot decrypt a safety statement");
            None
        }
    };
    Statement {
        author_type: row.author_type,
        author_id: row.author_id,
        purpose: row.purpose,
        text,
        created_at: row.created_at,
    }
}

async fn detail(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
) -> Result<Json<CaseDetail>, AppError> {
    let case = store::get(&ctx.db, &id).await?.ok_or_else(not_found)?;
    let (events, statements, fixes) = tokio::try_join!(
        store::events(&ctx.db, &id),
        store::statements(&ctx.db, &id),
        store::locations(&ctx.db, &id, 1),
    )?;
    Ok(Json(CaseDetail {
        case,
        events,
        statements: futures::future::join_all(
            statements.into_iter().map(open_statement),
        )
        .await,
        area: fixes.first().map(Area::from),
    }))
}

fn not_found() -> AppError {
    AppError::NotFound("Case not found".into())
}

/// The driver app's neutral "SitWeGo updates" channel. No `click_action`: a
/// tap opens the app, which reads the data.
const CASE_PUSH_CHANNEL: &str = "sitwego-updates";

/// Tells the driver their case has been picked up, the first time.
///
/// The words give nothing away: a phone on a dashboard is read by whoever is
/// in the car, and that may be who the case is about. The app shows the rest.
fn tell_driver(ctx: &Arc<APIContext>, from: CaseStatus, case: &CaseRow) {
    if from != CaseStatus::New || case.is_drill {
        return;
    }
    let case_id = case.id.clone();
    crate::notif::spawn_notify(
        ctx.db.clone(),
        ctx.notif.clone(),
        case.reporter_id.clone(),
        move |b| {
            b.title("SitWeGo")
                .message("You have an update. Open the app to see it.")
                .data(serde_json::json!({
                    "category": "safety_case", "case_id": case_id,
                }))
                .android_channel(CASE_PUSH_CHANNEL)
                .high_priority()
                .content_available()
        },
    );
}

#[derive(Debug, Default, Deserialize)]
struct AckBody {
    /// The agent's first name, shown to the driver.
    display_name: Option<String>,
}

async fn ack(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    body: Option<Json<AckBody>>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let (from, case) =
        store::ack(&ctx.db, &id, &actor, body.display_name.as_deref()).await?;
    tracing::warn!(tag = "safety", case_id = %id, actor = %actor, from = %from,
        "Driver safety case acknowledged");
    tell_driver(&ctx, from, &case);
    Ok(Json(case))
}

#[derive(Debug, Deserialize)]
struct AssignBody {
    admin_id: String,
    display_name: Option<String>,
}

async fn assign(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<AssignBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let to = body.admin_id.trim();
    if to.is_empty() || to.len() > 64 {
        return Err(AppError::ValidationError(
            "Who to assign is missing".into(),
        ));
    }
    Ok(Json(
        store::assign(&ctx.db, &id, &actor, to, body.display_name.as_deref())
            .await?,
    ))
}

async fn investigate(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let (from, case) = store::investigate(&ctx.db, &id, &actor).await?;
    tell_driver(&ctx, from, &case);
    Ok(Json(case))
}

#[derive(Debug, Deserialize)]
struct TextBody {
    text: String,
}

async fn note(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<TextBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let sealed = seal(&ctx, check_text(&body.text)?).await?;
    Ok(Json(store::note(&ctx.db, &id, &actor, sealed).await?))
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    kind: AgentAction,
    reference: Option<String>,
}

async fn action(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<ActionBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let (from, case) = store::action(
        &ctx.db,
        &id,
        &actor,
        body.kind,
        body.reference.as_deref(),
    )
    .await?;
    tell_driver(&ctx, from, &case);
    Ok(Json(case))
}

#[derive(Debug, Deserialize)]
struct ReasonBody {
    reason: String,
}

async fn escalate(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<ReasonBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let case = store::escalate(&ctx.db, &id, &actor, &body.reason).await?;
    tracing::warn!(tag = "safety", case_id = %id, actor = %actor,
        level = case.escalation_level, "Driver safety case escalated");
    let (ctx, case_id) = (ctx.clone(), case.id.clone());
    let (reference, tier) = (case.reference.clone(), case.escalation_level);
    tokio::spawn(async move {
        paging::notify_escalated(&ctx, &case_id, &reference, tier).await;
    });
    Ok(Json(case))
}

#[derive(Debug, Deserialize)]
struct ResolveBody {
    outcome: CaseOutcome,
    summary: String,
    police_reference: Option<String>,
}

async fn resolve(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    let sealed = seal(&ctx, check_text(&body.summary)?).await?;
    let case = store::resolve(
        &ctx.db,
        &id,
        &actor,
        body.outcome,
        sealed,
        body.police_reference.as_deref(),
    )
    .await?;
    tracing::warn!(tag = "safety", case_id = %id, actor = %actor,
        outcome = %body.outcome, "Driver safety case resolved");
    Ok(Json(case))
}

async fn reopen(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    Ok(Json(store::reopen(&ctx.db, &id, &actor).await?))
}

#[derive(Debug, Deserialize)]
struct HoldBody {
    on: bool,
}

async fn hold(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<HoldBody>,
) -> Result<Json<CaseRow>, AppError> {
    let actor = actor(&headers)?;
    Ok(Json(store::set_hold(&ctx.db, &id, &actor, body.on).await?))
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RevealWhat {
    DriverPhone,
    RiderPhone,
    Location,
}

#[derive(Debug, Deserialize)]
struct RevealBody {
    what: RevealWhat,
}

#[derive(Debug, Default, Serialize)]
struct Revealed {
    phone: Option<String>,
    locations: Option<Vec<CaseLocationRow>>,
}

/// Recorded BEFORE it is shown: there is no reveal without a trace.
async fn reveal(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(id): Path<String>,
    Json(body): Json<RevealBody>,
) -> Result<Json<Revealed>, AppError> {
    let actor = actor(&headers)?;
    let case = store::get(&ctx.db, &id).await?.ok_or_else(not_found)?;
    let what = match body.what {
        RevealWhat::DriverPhone => "driver_phone",
        RevealWhat::RiderPhone => "rider_phone",
        RevealWhat::Location => "location",
    };
    store::record_reveal(&ctx.db, &id, &actor, what).await?;
    tracing::info!(tag = "safety", case_id = %id, actor = %actor, what,
        "Safety case detail revealed");
    Ok(Json(match body.what {
        RevealWhat::DriverPhone => Revealed {
            phone: phone_of(&ctx, &case.reporter_id).await.0,
            ..Default::default()
        },
        RevealWhat::RiderPhone => Revealed {
            phone: match &case.ride_id {
                Some(ride_id) => match ctx.db.ride_for_incident(ride_id).await?
                {
                    Some(ride) => phone_of(&ctx, &ride.customer_id).await.0,
                    None => None,
                },
                None => None,
            },
            ..Default::default()
        },
        RevealWhat::Location => Revealed {
            locations: Some(store::locations(&ctx.db, &id, 200).await?),
            ..Default::default()
        },
    }))
}

#[derive(Debug, Deserialize)]
struct MetricsQuery {
    from: DateTime<FixedOffset>,
    to: DateTime<FixedOffset>,
}

async fn metrics(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<MetricsQuery>,
) -> Result<Json<Metrics>, AppError> {
    if q.from >= q.to {
        return Err(AppError::ValidationError(
            "`from` must be before `to`".into(),
        ));
    }
    Ok(Json(safety_metrics::metrics(&ctx.db, q.from, q.to).await?))
}

/// Turning Send SOS on needs an owner, hours and a working rota. Turning it
/// off, or changing anything else, is never blocked.
async fn put_settings(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(update): Json<DriverSettingsUpdate>,
) -> Result<Json<SafetyConfigRow>, AppError> {
    let actor = actor(&headers)?;
    let current = ctx.db.safety_config().await?;
    if update.driver_sos_enabled == Some(true) && !current.driver_sos_enabled {
        let hours =
            update.staffed_hours.clone().or_else(|| current.staffed_hours());
        let owner = update
            .response_owner
            .as_deref()
            .or(current.response_owner.as_deref());
        let problems =
            paging::driver_sos_readiness(&ctx, owner, hours.as_ref()).await?;
        if !problems.is_empty() {
            return Err(AppError::Conflict(format!(
                "Not ready to offer Send SOS. {}",
                problems.join(" ")
            )));
        }
    }
    let row = ctx.db.update_driver_settings(update, &actor).await?;
    tracing::warn!(tag = "safety", actor = %actor,
        sos = row.driver_sos_enabled, reports = row.driver_reports_enabled,
        "Driver safety settings changed");
    Ok(Json(row))
}

#[derive(Debug, Serialize)]
struct Readiness {
    enabled: bool,
    ready: bool,
    staffed_now: Option<bool>,
    problems: Vec<String>,
}

async fn readiness(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<Readiness>, AppError> {
    let config = ctx.db.safety_config().await?;
    let problems = paging::driver_sos_readiness(
        &ctx,
        config.response_owner.as_deref(),
        config.staffed_hours().as_ref(),
    )
    .await?;
    Ok(Json(Readiness {
        enabled: config.driver_sos_enabled,
        ready: problems.is_empty(),
        staffed_now: config.staffed_at(Utc::now()),
        problems,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_case_shows_an_area_not_a_place() {
        let now = Utc::now().fixed_offset();
        let area = Area::from(&CaseLocationRow {
            lat: -1.286389,
            lng: 36.817223,
            accuracy_m: Some(8.0),
            sampled_at: None,
            received_at: now,
        });
        assert_eq!((area.lat, area.lng), (-1.29, 36.82));
        assert!(area.sampled_at.is_none());
    }
}
