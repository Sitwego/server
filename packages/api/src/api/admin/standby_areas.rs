//! The pickup areas drivers can choose for Standby (`crate::standby`). Not
//! behind `DRIVER_STANDBY_ENABLED`, so areas can be ready before it is on.

use std::sync::Arc;

use axum::extract::Path;
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use crate::APIContext;
use crate::queries::standby::{self as store, AreaInput, AreaRow, SaveArea};

pub fn routes() -> Router {
    Router::new()
        .route("/admin/standby/areas", get(list).post(create))
        .route("/admin/standby/areas/{area_id}", put(update))
}

#[derive(Debug, Deserialize)]
struct AreaBody {
    name: String,
    lat: f64,
    lon: f64,
    radius_m: i32,
    #[serde(default = "active_by_default")]
    active: bool,
}

fn active_by_default() -> bool {
    true
}

impl AreaBody {
    fn input(self) -> Result<AreaInput, AppError> {
        let name = self.name.trim().to_owned();
        let problem = if name.is_empty() || name.chars().count() > 60 {
            "name must be 1 to 60 characters"
        } else if !(-90.0..=90.0).contains(&self.lat)
            || !(-180.0..=180.0).contains(&self.lon)
        {
            "lat and lon must be a real point"
        } else if !(200..=20_000).contains(&self.radius_m) {
            "radius_m must be 200 to 20000"
        } else {
            return Ok(AreaInput {
                name,
                lat: self.lat,
                lon: self.lon,
                radius_m: self.radius_m,
                active: self.active,
            });
        };
        Err(AppError::ValidationError(problem.into()))
    }
}

#[derive(Debug, Serialize)]
struct Saved {
    id: String,
}

fn answer(outcome: SaveArea) -> Result<Json<Saved>, AppError> {
    match outcome {
        SaveArea::Saved(id) => Ok(Json(Saved { id })),
        SaveArea::NameTaken => {
            Err(AppError::Conflict("An area has this name already".into()))
        }
        SaveArea::NotFound => Err(AppError::NotFound("No such area".into())),
    }
}

async fn list(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<Vec<AreaRow>>, AppError> {
    store::areas(&ctx.db).await.map(Json)
}

async fn create(
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<AreaBody>,
) -> Result<Json<Saved>, AppError> {
    answer(store::save_area(&ctx.db, None, &body.input()?).await?)
}

/// Replaces the area. `active: false` retires it.
async fn update(
    Extension(ctx): Extension<Arc<APIContext>>,
    Path(area_id): Path<String>,
    Json(body): Json<AreaBody>,
) -> Result<Json<Saved>, AppError> {
    answer(store::save_area(&ctx.db, Some(&area_id), &body.input()?).await?)
}
