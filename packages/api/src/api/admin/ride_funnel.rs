//! Ride funnel report for the dashboard: searched → requested → accepted →
//! completed, for a Nairobi date range and optionally one rider. See
//! `crate::ride_funnel::report` for the definitions.

use std::sync::Arc;

use axum::{Extension, Json, Router, extract::Query, routing::get};
use chrono::Utc;
use redis_store::r_types::AppError;

use crate::APIContext;
use crate::ride_funnel::report::{FunnelQuery, FunnelReport, funnel_report};

pub fn routes() -> Router {
    Router::new().route("/admin/reports/ride-funnel", get(ride_funnel))
}

/// `GET /admin/reports/ride-funnel?from=YYYY-MM-DD&to=YYYY-MM-DD
/// &rider_id=…&as_of=RFC3339`. Every parameter is optional.
async fn ride_funnel(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(query): Query<FunnelQuery>,
) -> Result<Json<FunnelReport>, AppError> {
    funnel_report(&ctx.db, &query, Utc::now()).await.map(Json)
}
