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

    let key = &app_state.config.jwt_secrete_key;
    let rejection = match token {
        None => Rejection::Missing,
        Some(token) => match Claims::decode_token(token, key) {
            Ok(claims) => {
                if is_session_revoked(&app_state, &claims).await {
                    Rejection::Revoked(claims.sub)
                } else {
                    req.extensions_mut().insert(claims.sub);
                    return next.run(req).await;
                }
            }
            Err(ValidationTokenError::Expired) => {
                Rejection::Expired(Claims::expired_subject(token, key))
            }
            Err(_err) => Rejection::Invalid,
        },
    };

    // TraceLayer only logs 5xx, so without this a revoked or expired session
    // leaves no trace. Never log the token itself.
    tracing::info!(
        tag = "auth_rejected",
        status = 401,
        reason = rejection.reason(),
        method = %req.method(),
        route = %req.uri().path(),
        caller = rejection.caller().unwrap_or("-"),
        "Request refused by the auth layer"
    );
    rejection.into_response()
}

/// Why the auth layer refused a request.
#[derive(Debug, PartialEq)]
enum Rejection {
    /// No `Authorization: Bearer` header.
    Missing,
    /// Bad signature or malformed token.
    Invalid,
    /// Past its `exp`. Holds who it was issued to, when the signature checks.
    Expired(Option<String>),
    /// Cut off by a session revocation before it expired.
    Revoked(String),
}

impl Rejection {
    /// Stable value for the `reason` log field.
    fn reason(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::Expired(_) => "expired",
            Self::Revoked(_) => "revoked",
        }
    }

    fn caller(&self) -> Option<&str> {
        match self {
            Self::Expired(sub) => sub.as_deref(),
            Self::Revoked(sub) => Some(sub),
            Self::Missing | Self::Invalid => None,
        }
    }
}

impl IntoResponse for Rejection {
    fn into_response(self) -> axum::response::Response {
        match self {
            Self::Missing => {
                (StatusCode::UNAUTHORIZED, "Missing token").into_response()
            }
            Self::Invalid => Error::http(
                StatusCode::UNAUTHORIZED,
                "unauthorized".to_string(),
            )
            .into_response(),
            // A revocation is reported as an expiry on purpose. To the client
            // this IS the end of the session, and the driver app already logs
            // out and routes to the login screen on this header — so
            // revocation works with the app in the field rather than needing
            // a new release to mean anything.
            Self::Expired(_) | Self::Revoked(_) => Error::Http(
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
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn expired_header(rejection: Rejection) -> Option<HeaderValue> {
        rejection.into_response().headers().get("x-expired-token").cloned()
    }

    #[test]
    fn every_rejection_is_a_401() {
        for r in [
            Rejection::Missing,
            Rejection::Invalid,
            Rejection::Expired(None),
            Rejection::Revoked("u".into()),
        ] {
            assert_eq!(r.into_response().status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[test]
    fn only_an_ended_session_tells_the_app_to_sign_in_again() {
        assert!(expired_header(Rejection::Expired(None)).is_some());
        assert!(expired_header(Rejection::Revoked("u".into())).is_some());
        assert!(expired_header(Rejection::Invalid).is_none());
        assert!(expired_header(Rejection::Missing).is_none());
    }

    #[test]
    fn the_log_names_the_caller_only_when_the_token_proves_it() {
        assert_eq!(Rejection::Revoked("u".into()).caller(), Some("u"));
        assert_eq!(Rejection::Expired(Some("u".into())).caller(), Some("u"));
        assert_eq!(Rejection::Expired(None).caller(), None);
        assert_eq!(Rejection::Invalid.caller(), None);
    }
}
