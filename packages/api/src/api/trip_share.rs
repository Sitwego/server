//! Share my trip routes (`safety::share`).
//!
//! The driver's side is signed in: make a link for their own live trip, list
//! the ones that work, stop one. The viewer's side is public: a static page at
//! `/share` that reads the token from after `#` and posts it to
//! `/api/share/view`, so the token is never in a URL a server sees. Every
//! failure a viewer can meet (unknown, expired, revoked, trip over) answers
//! the same 404.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::APIContext;
use crate::queries::trip_shares::{self as store, CreateOutcome, ShareRow};
use crate::ride_display::publish::share_facts;
use crate::safety::share::{self, ShareView};

fn ensure_enabled(ctx: &APIContext) -> Result<(), AppError> {
    if ctx.config.trip_share_enabled {
        Ok(())
    } else {
        Err(AppError::NotFound("Not found".into()))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateBody {
    /// One of the driver's live trips. Absent: their current one.
    ride_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreatedShare {
    share_id: String,
    /// Shown once. Holds the token: never log it.
    url: String,
    expires_at: DateTime<Utc>,
}

/// `POST /api/driver/safety/shares`
pub async fn create(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    body: Bytes,
) -> Result<Json<CreatedShare>, AppError> {
    ensure_enabled(&ctx)?;
    // No body, `{}` and an empty one with a JSON content type all mean "my
    // current trip"; only a readable `ride_id` narrows it.
    let body: CreateBody = serde_json::from_slice(&body).unwrap_or_default();
    let token = share::new_token();
    let hash = share::token_hash(&token)
        .ok_or_else(|| AppError::InternalError("token".into()))?;
    let outcome = store::create(
        &ctx.db,
        &driver_id,
        body.ride_id.as_deref(),
        &hash,
        ctx.config.trip_share_max_secs,
        ctx.config.trip_share_max_active,
    )
    .await?;
    match outcome {
        CreateOutcome::Created { id, expires_at } => {
            info!(tag = "trip_share", share_id = %id, driver_id, "Share link made");
            let base = ctx
                .config
                .trip_share_base_url
                .as_deref()
                .unwrap_or(&ctx.config.origin)
                .trim_end_matches('/');
            Ok(Json(CreatedShare {
                share_id: id,
                url: format!("{base}/share#{token}"),
                expires_at,
            }))
        }
        CreateOutcome::NoLiveTrip => {
            Err(AppError::NotFound("No live trip to share".into()))
        }
        CreateOutcome::TooMany => Err(AppError::Conflict(
            "This trip already has the most links allowed. Stop one first."
                .into(),
        )),
    }
}

/// `GET /api/driver/safety/shares`: the driver's links that still work.
pub async fn list(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<Vec<ShareRow>>, AppError> {
    ensure_enabled(&ctx)?;
    Ok(Json(store::live_for_driver(&ctx.db, &driver_id).await?))
}

/// `DELETE /api/driver/safety/shares/{id}`: 204 whether or not it was live,
/// so a retry after a lost answer is not an error. 404 only for someone
/// else's link or none.
pub async fn stop(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(share_id): Path<String>,
) -> Result<StatusCode, AppError> {
    ensure_enabled(&ctx)?;
    if store::revoke_by_driver(&ctx.db, &driver_id, &share_id).await? {
        info!(
            tag = "trip_share",
            share_id, driver_id, "Share link stopped"
        );
        return Ok(StatusCode::NO_CONTENT);
    }
    if store::belongs_to(&ctx.db, &driver_id, &share_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::NotFound("Not found".into()))
    }
}

#[derive(Debug, Deserialize)]
pub struct ViewBody {
    token: String,
}

/// The one answer to every link that does not work, whatever the reason.
fn ended() -> Response {
    let mut res = (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "ended": true })),
    )
        .into_response();
    private(&mut res);
    res
}

fn private(res: &mut Response) {
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
}

/// `POST /api/share/view` — public. `{"token": "…"}` in the body.
pub async fn view(
    Extension(ctx): Extension<Arc<APIContext>>,
    body: Bytes,
) -> Response {
    if !ctx.config.trip_share_enabled {
        return ended();
    }
    // Whatever cannot be read is a link that does not work, never a 400 that
    // tells a prober something different.
    let token = serde_json::from_slice::<ViewBody>(&body).ok().map(|b| b.token);
    let Some(hash) = token.as_deref().and_then(share::token_hash) else {
        return ended();
    };
    let found = match store::open(&ctx.db, &hash).await {
        Ok(Some(found)) => found,
        Ok(None) => return ended(),
        Err(err) => {
            warn!(tag = "trip_share", error = %err, "Share lookup failed");
            return (StatusCode::SERVICE_UNAVAILABLE, "Try again")
                .into_response();
        }
    };
    let facts = match share_facts(&ctx, &found.ride_id).await {
        Ok(Some(facts)) => facts,
        Ok(None) => return ended(),
        Err(err) => {
            warn!(tag = "trip_share", error = %err, "Share view failed");
            return (StatusCode::SERVICE_UNAVAILABLE, "Try again")
                .into_response();
        }
    };
    let expires_at = found.expires_at.with_timezone(&Utc);
    let Some(view): Option<ShareView> =
        share::view_of(facts.0, facts.1, expires_at, Utc::now())
    else {
        return ended();
    };
    let mut res = Json(view).into_response();
    private(&mut res);
    res
}

const PAGE: &str = include_str!("trip_share/page.html");
const SCRIPT: &str = include_str!("trip_share/page.js");
const STYLE: &str = include_str!("trip_share/page.css");

/// Nothing but same-origin script and style, no framing, no referrer.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; img-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

fn asset(body: &'static str, content_type: &'static str) -> Response {
    let mut res = body.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    private(&mut res);
    res
}

/// `GET /share` — the viewer page. The same for every link: the token never
/// reaches the server here.
pub async fn page() -> Response {
    asset(PAGE, "text/html; charset=utf-8")
}

pub async fn script() -> Response {
    asset(SCRIPT, "text/javascript; charset=utf-8")
}

pub async fn style() -> Response {
    asset(STYLE, "text/css; charset=utf-8")
}
