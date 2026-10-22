//! The driver's own online time: the open session and period summaries.

use std::sync::Arc;

use axum::{Extension, Json, extract::Query};
use chrono::{SubsecRound, Utc};
use redis_store::r_types::AppError;

use crate::APIContext;
use crate::online_time::report::{
    CurrentSession, PeriodQuery, TimeReport, current_session, time_reports,
};

/// `GET /driver/online-session`: what the server holds right now. The app
/// shows this rather than its own toggle state, and resyncs from it on
/// resume, reconnect and every ride transition.
pub async fn get_online_session(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<CurrentSession>, AppError> {
    let now = Utc::now().trunc_subsecs(0);
    Ok(Json(
        current_session(&ctx.db, &ctx.redis, &driver_id, now).await?,
    ))
}

/// `GET /driver/time-summary?from=YYYY-MM-DD&to=YYYY-MM-DD`, local dates.
pub async fn get_time_summary(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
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
