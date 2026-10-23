use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{HeaderName, HeaderValue, Request, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
use db_store::Database;
use redis_store::RedisConnectionPool;
use utils::Error;

use crate::{
    APIContext,
    auth_token::{Claims, ValidationTokenError},
};

pub async fn auth_middleware(
    State(app_state): State<Arc<APIContext>>,
    mut req: Request<Body>,
    next: Next,
) -> impl IntoResponse {
    let token = req
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").map(str::trim));

    match token {
        Some(token) => {
            let key = &app_state.config.jwt_secrete_key;
            match Claims::decode_token(token, key) {
                Ok(claims) => {
                    if is_session_revoked(&app_state, &claims).await {
                        // Reported as an expiry on purpose. To the client this
                        // IS the end of the session, and the driver app already
                        // logs out and routes to the login screen on this
                        // header — so revocation works with the app in the
                        // field rather than needing a new release to mean
                        // anything.
                        return Error::Http(
                            StatusCode::UNAUTHORIZED,
                            "unauthorized".to_string(),
                            [(
                                HeaderName::from_static("x-expired-token"),
                                HeaderValue::from_static("true"),
                            )]
                            .into_iter()
                            .collect(),
                        )
                        .into_response();
                    }
                    req.extensions_mut().insert(claims.sub);
                    next.run(req).await
                }
                Err(ValidationTokenError::Expired) => Error::Http(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized".to_string(),
                    [(
                        HeaderName::from_static("x-expired-token"),
                        HeaderValue::from_static("true"),
                    )]
                    .into_iter()
                    .collect(),
                )
                .into_response(),
                Err(_err) => Error::http(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized".to_string(),
                )
                .into_response(),
            }
        }
        None => (StatusCode::UNAUTHORIZED, "Missing token").into_response(),
    }
}

/// Whether this token was cut off before it expired.
///
/// FAILS OPEN. If the revocation state cannot be read at all — Redis down and
/// Postgres down — the request is allowed and an error is logged. That is a
/// deliberate trade: revocation is a rare, targeted action, and a token that
/// survives an infrastructure outage is exactly the situation that existed
/// before this check was written. Failing closed would make Redis and Postgres
/// a hard dependency of authentication itself, so a blip would sign every
/// driver out mid-shift — and, since this returns the same header the app treats
/// as session-over, bounce the whole fleet to the login screen at once.
///
/// The alert is what makes the trade honest: `tag=revocation_check_failed` must
/// page someone, because while it fires this control is off.
async fn is_session_revoked(app_state: &APIContext, claims: &Claims) -> bool {
    session_revoked(&app_state.db, &app_state.redis, claims).await
}

/// [`is_session_revoked`] for callers that hold the database and Redis but
/// not a whole `APIContext` (the chat socket, which authenticates itself).
pub(crate) async fn session_revoked(
    db: &Database,
    redis: &Arc<RedisConnectionPool>,
    claims: &Claims,
) -> bool {
    let valid_from = crate::queries::session_revocation::tokens_valid_from(
        db,
        redis,
        &claims.sub,
    )
    .await;

    match valid_from {
        Ok(Some(valid_from)) => crate::queries::session_revocation::is_revoked(
            claims.iat as i64,
            valid_from,
        ),
        // Never revoked, which is almost every request.
        Ok(None) => false,
        Err(e) => {
            tracing::error!(
                "tag=revocation_check_failed profile_id={} \
                 (ALLOWING the request; session revocation is not being \
                 enforced while this persists): {e:?}",
                claims.sub,
            );
            false
        }
    }
}
