//! Admin-plane reads of route deviations (`tracking::route_deviation`).
//!
//! Read only: there is nothing to act on but the trip itself. The BFF has
//! checked the admin's permission. Positions come rounded to about a
//! kilometre, as on a safety case.

use std::sync::Arc;

use axum::extract::{Path, Query};
use axum::routing::get;
use axum::{Extension, Json, Router};
use redis_store::r_types::AppError;
use serde::Deserialize;

use crate::APIContext;
use crate::queries::route_deviations::{self as store, DeviationRow};

pub fn routes() -> Router {
    Router::new().route("/admin/safety/route-deviations", get(list)).route(
        "/admin/safety/route-deviations/ride/{ride_id}",
        get(for_ride),
    )
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    /// Only deviations still going on.
    #[serde(default)]
    open: bool,
    limit: Option<u64>,
}

async fn list(
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Vec<DeviationRow>>, AppError> {
    Ok(Json(
        store::list(&ctx.db, q.open, q.limit.unwrap_or(100)).await?,
    ))
}

async fn for_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(ride_id): Path<String>,
) -> Result<Json<Vec<DeviationRow>>, AppError> {
    Ok(Json(store::for_ride(&ctx.db, &ride_id).await?))
}
