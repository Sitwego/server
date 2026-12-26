//! Driver Standby for the dashboard: whether alerts are going out and the
//! switch that stops them, what they led to, and how many drivers an
//! invitation could reach. Counts only, nothing about a person.

use std::sync::Arc;

use axum::extract::Query;
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::{NaiveDate, Utc};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::APIContext;
use crate::queries::standby_alerts;
use crate::queries::standby_report::{self as store, Audience, Report, Scope};
use crate::ride_funnel::report::FunnelQuery;
use crate::standby::alerts::{AlertMode, Limits};

pub fn routes() -> Router {
    Router::new()
        .route("/admin/standby/alerts", get(state).put(pause))
        .route("/admin/standby/invitation-audience", get(audience))
        .route("/admin/reports/standby", get(report))
}

#[derive(Debug, Serialize)]
struct AlertsState {
    /// What this server is set to do: `DRIVER_STANDBY_ALERTS`, or `off` when
    /// Standby itself is off.
    mode: AlertMode,
    /// Stopped here. Requests are still recorded, as a dry run.
    paused: bool,
    /// Riders may book what only drivers on Standby could take.
    booking: bool,
}

async fn alerts_state(ctx: &APIContext) -> Result<Json<AlertsState>, AppError> {
    let limits = Limits::from_config(&ctx.config);
    Ok(Json(AlertsState {
        mode: limits.map_or(AlertMode::Off, |l| l.mode),
        paused: standby_alerts::alerts_paused(ctx.db.conn()).await?,
        booking: ctx.config.driver_standby_booking_enabled,
    }))
}

async fn state(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<AlertsState>, AppError> {
    alerts_state(&ctx).await
}

#[derive(Debug, Deserialize)]
struct PauseBody {
    paused: bool,
}

/// `PUT /admin/standby/alerts`: takes effect before the next send. Can't turn
/// alerts on: the server's configuration does that.
async fn pause(
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<PauseBody>,
) -> Result<Json<AlertsState>, AppError> {
    standby_alerts::pause_alerts(&ctx.db, body.paused).await?;
    warn!(tag = "standby_alerts_switch", paused = body.paused);
    alerts_state(&ctx).await
}

async fn audience(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<Audience>, AppError> {
    store::invitation_audience(&ctx.db, Utc::now()).await.map(Json)
}

#[derive(Debug, Deserialize)]
struct ReportQuery {
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    area_id: Option<String>,
    vehicle_category: Option<String>,
}

#[derive(Debug, Serialize)]
struct ReportBody {
    from: NaiveDate,
    to: NaiveDate,
    #[serde(flatten)]
    report: Report,
}

/// `GET /admin/reports/standby?from=YYYY-MM-DD&to=…&area_id=…
/// &vehicle_category=…`. Nairobi dates, today by default.
async fn report(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(query): Query<ReportQuery>,
) -> Result<Json<ReportBody>, AppError> {
    let period = FunnelQuery {
        from: query.from,
        to: query.to,
        ..FunnelQuery::default()
    }
    .resolve(Utc::now())?;
    let report = store::report(
        &ctx.db,
        &Scope {
            start: period.start,
            end: period.end,
            area_id: query.area_id,
            vehicle_category: query.vehicle_category,
        },
    )
    .await?;
    Ok(Json(ReportBody {
        from: period.from,
        to: period.to,
        report,
    }))
}
