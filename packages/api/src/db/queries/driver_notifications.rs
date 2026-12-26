//! The `driver_notifications` outbox. Rows are enqueued on the transaction
//! that makes the decision and delivered by `jobs::driver_notifications`.

use db_store::Database;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use utils::gen_strings::ulid_string;

use super::safety::stmt;
use crate::schemas::docs::DocumentRejectReason;

pub const DRIVER_ACTIVATED: &str = "DRIVER_ACTIVATED";
pub const DRIVER_DOCUMENT_REJECTED: &str = "DRIVER_DOCUMENT_REJECTED";

pub const CHANNEL_PUSH: &str = "push";
pub const CHANNEL_EMAIL: &str = "email";

/// What a rejection notice needs, as it stood when the document was reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedDocument {
    /// `DOCUMENT`, `IDENTITY` or `PHOTO`, as in `GET /driver/documents`.
    pub document_kind: String,
    /// The reviewed version's row. The profile photo has none.
    pub document_id: Option<i64>,
    /// The same identifier `GET /driver/documents` uses.
    pub document_type: String,
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct DueNotification {
    pub id: i64,
    pub driver_id: String,
    pub kind: String,
    pub channel: String,
    pub payload: serde_json::Value,
    pub attempts: i32,
}

/// Push only: the activation email has its own path in the admin handler.
pub async fn enqueue_activation(
    conn: &impl ConnectionTrait,
    driver_id: &str,
) -> Result<(), DbErr> {
    let event_key = format!("activation:{}", ulid_string());
    enqueue(
        conn,
        driver_id,
        DRIVER_ACTIVATED,
        &event_key,
        serde_json::json!({}),
        &[CHANNEL_PUSH],
    )
    .await
}

/// `event_key` identifies the reviewed version, so a resubmission that is
/// rejected again is a new event and a replay of this one is not.
pub async fn enqueue_rejection(
    conn: &impl ConnectionTrait,
    driver_id: &str,
    event_key: &str,
    document: &RejectedDocument,
) -> Result<(), DbErr> {
    let payload = serde_json::to_value(document)
        .map_err(|e| DbErr::Custom(e.to_string()))?;
    enqueue(
        conn,
        driver_id,
        DRIVER_DOCUMENT_REJECTED,
        event_key,
        payload,
        &[CHANNEL_PUSH, CHANNEL_EMAIL],
    )
    .await
}

async fn enqueue(
    conn: &impl ConnectionTrait,
    driver_id: &str,
    kind: &str,
    event_key: &str,
    payload: serde_json::Value,
    channels: &[&str],
) -> Result<(), DbErr> {
    for channel in channels {
        conn.execute(stmt(
            "INSERT INTO driver_notifications \
                 (driver_id, kind, channel, event_key, payload) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (event_key, channel) DO NOTHING",
            vec![
                driver_id.into(),
                kind.into(),
                (*channel).into(),
                event_key.into(),
                payload.clone().into(),
            ],
        ))
        .await?;
    }
    Ok(())
}

/// Takes up to `limit` due rows, for one driver or for all.
///
/// Claiming counts the attempt and schedules the next one, `base_secs`
/// doubling up to 64 times that. A process that dies while sending therefore
/// needs no recovery, and nobody else sends the row in the meantime.
pub async fn claim_due(
    db: &Database,
    driver_id: Option<&str>,
    base_secs: i64,
    limit: i64,
) -> Result<Vec<DueNotification>, DbErr> {
    let rows = db
        .conn()
        .query_all(stmt(
            "UPDATE driver_notifications n \
                SET attempts = n.attempts + 1, \
                    next_attempt_at = NOW() + make_interval( \
                        secs => $1 * power(2, LEAST(n.attempts, 6))) \
              WHERE n.id IN ( \
                    SELECT id FROM driver_notifications \
                     WHERE status = 'pending' AND next_attempt_at <= NOW() \
                       AND ($2::text IS NULL OR driver_id = $2) \
                     ORDER BY next_attempt_at \
                     LIMIT $3 \
                     FOR UPDATE SKIP LOCKED) \
             RETURNING n.id, n.driver_id, n.kind, n.channel, n.payload, \
                       n.attempts",
            vec![
                (base_secs as f64).into(),
                driver_id.map(str::to_owned).into(),
                limit.into(),
            ],
        ))
        .await?;
    rows.iter().map(|r| DueNotification::from_query_result(r, "")).collect()
}

/// Closes a row as `sent`, `skipped` or `failed`.
pub async fn complete(
    db: &Database,
    id: i64,
    status: &str,
    reason: Option<&str>,
) -> Result<(), DbErr> {
    db.conn()
        .execute(stmt(
            "UPDATE driver_notifications \
                SET status = $2, last_error = $3, completed_at = NOW() \
              WHERE id = $1 AND status = 'pending'",
            vec![id.into(), status.into(), reason.map(str::to_owned).into()],
        ))
        .await?;
    Ok(())
}

/// Leaves a row pending for the attempt `claim_due` already scheduled.
pub async fn note_retry(
    db: &Database,
    id: i64,
    reason: &str,
) -> Result<(), DbErr> {
    db.conn()
        .execute(stmt(
            "UPDATE driver_notifications SET last_error = $2 \
              WHERE id = $1 AND status = 'pending'",
            vec![id.into(), reason.into()],
        ))
        .await?;
    Ok(())
}
