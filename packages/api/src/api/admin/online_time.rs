//! Drivers' online time for the dashboard: one driver over a period, or every
//! driver who was online in it.

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query},
    routing::get,
};
use chrono::{NaiveDate, SubsecRound, Utc};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use crate::APIContext;
use crate::online_time::local_midnight;
use crate::online_time::report::{PeriodQuery, TimeReport, time_reports};
use crate::queries::online_tracking::OnlineTrackingQueries;

pub fn routes() -> Router {
    Router::new()
        .route("/admin/drivers/time-summary", get(list_time_summaries))
        .route(
            "/admin/drivers/{driver_id}/time-summary",
            get(driver_time_summary),
        )
}

async fn driver_time_summary(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(driver_id): Path<String>,
    Query(period): Query<PeriodQuery>,
) -> Result<Json<TimeReport>, AppError> {
    let now = Utc::now().trunc_subsecs(0);
    let (from, to) = period.resolve(now)?;
    time_reports(&ctx.db, &[driver_id], from, to, now)
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| AppError::InternalError("empty report".to_string()))
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    limit: Option<u64>,
    offset: Option<u64>,
}

#[derive(Debug, Serialize)]
struct TimeSummaryPage {
    limit: u64,
    offset: u64,
    /// Drivers with any online time in the period, by id. Per-day rows are
    /// left out; fetch one driver for those.
    drivers: Vec<TimeReport>,
}

async fn list_time_summaries(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<TimeSummaryPage>, AppError> {
    let now = Utc::now().trunc_subsecs(0);
    let (from, to) = PeriodQuery {
        from: q.from,
        to: q.to,
    }
    .resolve(now)?;
    let limit = q.limit.unwrap_or(50).min(200);
    let offset = q.offset.unwrap_or(0);
    let ids = ctx
        .db
        .tracking_drivers_between(
            local_midnight(from),
            local_midnight(to + chrono::Duration::days(1)),
            limit,
            offset,
        )
        .await?;
    let mut drivers = time_reports(&ctx.db, &ids, from, to, now).await?;
    for report in &mut drivers {
        report.days.clear();
    }
    Ok(Json(TimeSummaryPage {
        limit,
        offset,
        drivers,
    }))
}
