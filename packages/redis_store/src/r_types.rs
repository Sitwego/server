use std::ops::Sub;

use axum::{http::StatusCode, response::IntoResponse};
use dashmap::DashMap;
use fred::{error::Error as FredRedisError, types::geo::GeoValue};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[shared_macro::impl_getter]
#[derive(Deserialize, Serialize, Clone, Debug, Copy)]
pub struct Radius(pub f64);
pub type DriverLocationMap = DashMap<String, Vec<GeoValue>>;
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Copy)]
#[shared_macro::impl_getter]
pub struct Latitude(pub f64);
#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Copy)]
#[shared_macro::impl_getter]
pub struct Longitude(pub f64);

#[derive(Debug, Error)]
pub enum RedisError {
    #[error("Redis connection error: {0}")]
    RedisConnectionError(FredRedisError),
    #[error("Redis Error setnx failed: {0}")]
    SetnxFailed(FredRedisError),
    #[error("Redis PubsubPublish error: {0}")]
    RedisPublishError(FredRedisError),
    #[error("Redis Stream error: {0}")]
    RedisStreamError(FredRedisError),
    #[error("Redis GeoAdd error: {0}")]
    RedisGeoAddError(FredRedisError),

    #[error("Redis scriptLoad error: {0}")]
    RedisScriptLoadError(FredRedisError),
    #[error("Redis delete_key failed: {0}")]
    DeleteFailed(FredRedisError),
    #[error("Redis TTl commad failed: {0}")]
    TTLFailed(FredRedisError),
    #[error("Unkown error: {0}")]
    AppError(String),
    #[error("Serialization error: {0}")]
    SerializationError(String),
    #[error("Redis Set error: {0}")]
    SetError(String),
    #[error("Redis error: {0}")]
    RedisDefaultError(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, Copy, PartialEq)]
pub struct GeoPoint {
    pub lat: Latitude,
    pub lon: Longitude,
}

#[derive(Debug, Error)]
pub enum AppError {
    #[error("Internal error: {0}")]
    InternalError(String),
    #[error("Not Found: {0}")]
    NotFound(String),
    #[error("Database Error: {0}")]
    DatabaseError(String),
    #[error("Validation Error: {0}")]
    ValidationError(String),
    #[error("Lock contention: resource is busy")]
    LockContention,
    /// The request was valid but the resource is no longer in a state that
    /// allows it — typically a second actor got there first. Distinct from
    /// `LockContention`, which means "try again"; this one means "reload, the
    /// world moved".
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Unauthorized: {0}")]
    Unauthorized(String),
    /// Authenticated, but not permitted — distinct from `Unauthorized`, which
    /// means "your credentials are the problem". A driver whose account is
    /// deactivated or suspended holds a perfectly valid token; re-authenticating
    /// would not help them, and a 401 would tell the client otherwise.
    #[error("Forbidden: {0}")]
    Forbidden(String),
    #[error("Gone: {0}")]
    Gone(String),
    /// Returned by the rate limiter when a request exceeds its policy.
    /// Carries `retry_after_seconds` so the middleware can populate
    /// `Retry-After` and `X-RateLimit-Reset` headers cleanly.
    #[error("Rate limit exceeded for {key}")]
    TooManyRequests {
        key: String,
        retry_after_seconds: u64,
    },
}

impl IntoResponse for AppError {
    fn into_response(self) -> axum::response::Response {
        let (status, error_message) = match self {
            AppError::InternalError(msg) => {
                (StatusCode::INTERNAL_SERVER_ERROR, msg)
            }
            AppError::ValidationError(msg) => (StatusCode::BAD_REQUEST, msg),
            AppError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            // The client is told nothing beyond "Database error" — schema
            // names, constraint names and connection strings are not theirs to
            // see. But the detail has to survive SOMEWHERE, or an operator
            // staring at a 500 has no way to find out what broke: the message
            // was previously constructed and then dropped on the floor here,
            // leaving the real cause in neither the response nor the log.
            AppError::DatabaseError(detail) => {
                tracing::error!(
                    tag = "database_error",
                    detail = %detail,
                    "Request failed with a database error (client sees only \
                     'Database error')"
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Database error".to_string(),
                )
            }
            AppError::LockContention => (
                StatusCode::CONFLICT,
                "Resource is busy, try again".to_string(),
            ),
            AppError::Conflict(msg) => (StatusCode::CONFLICT, msg),
            AppError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, msg),
            AppError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            AppError::Gone(msg) => (StatusCode::GONE, msg),
            AppError::TooManyRequests {
                key,
                retry_after_seconds,
            } => {
                let body = format!(
                    "{{\"success\":false,\"error\":\"rate_limit_exceeded\",\"key\":\"{}\",\"retry_after_seconds\":{}}}",
                    key, retry_after_seconds
                );
                let mut resp =
                    (StatusCode::TOO_MANY_REQUESTS, body).into_response();
                if let Ok(v) = retry_after_seconds.to_string().parse() {
                    resp.headers_mut().insert("Retry-After", v);
                }
                resp.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                );
                return resp;
            }
        };
        (status, error_message).into_response()
    }
}

impl From<AppError> for utils::Error {
    fn from(err: AppError) -> Self {
        utils::Error::Internal(anyhow::anyhow!(err.to_string()))
    }
}

impl From<FredRedisError> for RedisError {
    fn from(err: FredRedisError) -> Self {
        RedisError::RedisConnectionError(err)
    }
}

impl From<sea_orm::DbErr> for AppError {
    fn from(err: sea_orm::DbErr) -> Self {
        AppError::InternalError(err.to_string())
    }
}

#[derive(Debug, Clone)]
pub enum Ttl {
    Timetolive(i64),
    NoExpiry,
    NoKeyFound,
}

impl Sub for Latitude {
    type Output = Self;

    fn sub(self, other: Self) -> Self::Output {
        Latitude(self.0 - other.0)
    }
}

impl Sub for Longitude {
    type Output = Self;

    fn sub(self, other: Self) -> Self::Output {
        Longitude(self.0 - other.0)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LocationEvent {
    pub entity_id: String,
    pub ride_id: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timestamp: i64,
    pub accuracy: f32,
    pub speed: i32,
    pub bearing: f32,
}

#[cfg(test)]
mod error_response_tests {
    use super::*;
    use axum::response::IntoResponse;
    use tracing_test::traced_test;

    async fn body_of(err: AppError) -> (StatusCode, String) {
        let resp = err.into_response();
        let status = resp.status();
        let bytes =
            axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// A database error must be opaque to the client and legible to the
    /// operator. Both halves matter and they pull in opposite directions.
    ///
    /// Regression guard for a real incident: an admin creating a promotion saw
    /// `core admin 500: Database error` and had no way to find out what broke,
    /// because the detail was constructed and then discarded here — surviving
    /// in neither the response nor the log.
    #[traced_test]
    #[tokio::test]
    async fn database_error_is_opaque_to_client_but_logged_for_operator() {
        const DETAIL: &str = "duplicate key value violates unique constraint \"promotions_code_key\"";

        let (status, body) =
            body_of(AppError::DatabaseError(DETAIL.to_string())).await;

        // No table, no constraint name — nothing to probe the schema with.
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, "Database error");
        assert!(
            !body.contains("promotions_code_key"),
            "schema detail leaked to the client: {body}"
        );

        // ...but recoverable from the log, or the 500 is undiagnosable.
        assert!(
            logs_contain("promotions_code_key"),
            "the database error detail never reached the log"
        );
        assert!(
            logs_contain("database_error"),
            "expected the database_error tag for log filtering"
        );
    }

    /// The caller-facing variants DO forward their message: they describe the
    /// caller's own request, not our internals.
    #[tokio::test]
    async fn caller_facing_errors_still_explain_themselves() {
        let (status, body) = body_of(AppError::ValidationError(
            "valid_until must be after valid_from".into(),
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, "valid_until must be after valid_from");

        let (status, body) =
            body_of(AppError::NotFound("Promotion not found".into())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "Promotion not found");
    }
}
