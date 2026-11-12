//! Ride chat storage: conversations and their gapless message log.
//!
//! See the migration `202610221300000_ride_chat.sql` for the invariants the
//! schema enforces, and `crate::chat` for the overall shape.
//!
//! The send path is the one place that matters for correctness. It follows
//! the spec's steps, as ONE SQL statement (data-modifying CTEs), so a send
//! holds a pooled connection for a single round trip:
//!
//! 1. Look the `client_msg_id` up. If it was already stored, return the
//!    original seq: a duplicate is acknowledged again but never re-broadcast.
//! 2. Otherwise claim the next seq by incrementing `last_seq` on the OPEN
//!    conversation. No row means the conversation is closed. The increment
//!    takes the row lock, so concurrent sends to one conversation queue here.
//! 3. Insert the message under that seq.
//!
//! A single statement is atomic. A concurrent send of the same message that
//! slips past step 1 (both looked before either committed) makes step 3 hit
//! the unique index; the whole statement then fails, its increment included,
//! so seq stays gapless, and the retry finds the winner's row at step 1.
//!
//! (It used to be a READ COMMITTED transaction of six round trips. At 2,000
//! sockets with a 5-10 connection pool that starved the pool; see RUNBOOK.md.)
//!
//! Publishing to the hub is the caller's job, after this returns.

use std::future::Future;

use chrono::{DateTime, FixedOffset};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbBackend, DbErr, FromQueryResult,
    IsolationLevel, SqlErr, Statement, TransactionTrait, Value,
};
use utils::gen_strings::ulid_string;
use uuid::Uuid;

use crate::chat::frames::{Ack, ChatMessage, CloseReason, Kind, Role};
use crate::schemas::ride_request::RideRequestStatus;

/// How many times a transaction that lost a unique-constraint race is retried.
/// The second attempt always sees the winner's committed row, so more than
/// one retry would mean something other than the race is wrong.
const RACE_ATTEMPTS: usize = 3;

const CONVERSATION_COLUMNS: &str = "id, ride_id, driver_id, rider_id, \
    last_seq, rider_read_seq, driver_read_seq, opened_at, closed_at, \
    close_reason";

const MESSAGE_COLUMNS: &str = "conversation_id, seq, client_msg_id, \
    sender_role, kind, body, quick_reply_code, created_at";

#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct ConversationRow {
    pub id: String,
    pub ride_id: String,
    pub driver_id: String,
    pub rider_id: String,
    pub last_seq: i32,
    pub rider_read_seq: i32,
    pub driver_read_seq: i32,
    pub opened_at: DateTime<FixedOffset>,
    pub closed_at: Option<DateTime<FixedOffset>>,
    pub close_reason: Option<String>,
}

impl ConversationRow {
    /// The role `user_id` plays in this conversation, if any.
    pub fn role_of(&self, user_id: &str) -> Option<Role> {
        if self.rider_id == user_id {
            Some(Role::Rider)
        } else if self.driver_id == user_id {
            Some(Role::Driver)
        } else {
            None
        }
    }

    /// How far the OTHER participant has read.
    pub fn peer_read_seq(&self, me: Role) -> u32 {
        let seq = match me {
            Role::Rider => self.driver_read_seq,
            _ => self.rider_read_seq,
        };
        to_seq(seq)
    }

    pub fn is_open(&self) -> bool {
        self.closed_at.is_none()
    }

    pub fn close_reason(&self) -> Option<CloseReason> {
        match self.close_reason.as_deref() {
            Some("ride_ended") => Some(CloseReason::RideEnded),
            Some("reassigned") => Some(CloseReason::Reassigned),
            _ => None,
        }
    }
}

/// What opening a conversation for an assignment did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutcome {
    Opened(ConversationRow),
    /// This driver already holds the ride's open conversation: a retried
    /// accept. Nothing changed.
    AlreadyOpen(ConversationRow),
    /// Another driver's conversation was open; it is now closed as
    /// `reassigned` and a new one is open for this driver.
    Reassigned {
        closed: ConversationRow,
        opened: ConversationRow,
    },
}

/// A message to store. Validated by the caller (`chat::limits`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMessage {
    pub client_msg_id: Uuid,
    pub kind: Kind,
    pub body: String,
    pub quick_reply_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Stored now. The caller acknowledges and publishes it.
    Sent(ChatMessage),
    /// Stored before. The caller acknowledges it again and does NOT publish.
    Duplicate(Ack),
    /// The conversation is closed; nothing was written.
    Closed,
}

#[derive(Debug, FromQueryResult)]
struct MessageRow {
    conversation_id: String,
    seq: i32,
    client_msg_id: Uuid,
    sender_role: String,
    kind: String,
    body: String,
    quick_reply_code: Option<String>,
    created_at: DateTime<FixedOffset>,
}

impl MessageRow {
    fn into_message(self) -> Result<ChatMessage, AppError> {
        Ok(ChatMessage {
            conversation_id: self.conversation_id,
            seq: to_seq(self.seq),
            client_msg_id: self.client_msg_id,
            sender_role: parse_role(&self.sender_role)?,
            kind: parse_kind(&self.kind)?,
            body: self.body,
            quick_reply_code: self.quick_reply_code,
            created_at: self.created_at.timestamp_millis(),
        })
    }
}

#[derive(Debug, FromQueryResult)]
struct ReadSeq {
    read_seq: i32,
}

pub trait RideChatQueries {
    /// Makes sure `driver_id` holds the ride's open conversation, opening one
    /// (and closing another driver's as `reassigned`) as needed. Idempotent.
    fn chat_open_for_assignment(
        &self,
        ride_id: &str,
        driver_id: &str,
        rider_id: &str,
    ) -> impl Future<Output = Result<OpenOutcome, AppError>> + Send;

    /// Closes the ride's open conversation, returning it, or `None` when
    /// there was none open (already closed: a retried transition).
    fn chat_close_for_ride(
        &self,
        ride_id: &str,
        reason: CloseReason,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    /// The ride's open conversation, else its most recently opened one.
    fn chat_current_for_ride(
        &self,
        ride_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    /// The most recently opened conversation on the ride that `user_id` takes
    /// part in, open or closed. Distinguishes a reassigned driver (their old,
    /// closed conversation) from a stranger (none).
    fn chat_latest_for_participant(
        &self,
        ride_id: &str,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    fn chat_conversation(
        &self,
        conversation_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    fn chat_send(
        &self,
        conversation_id: &str,
        sender_id: &str,
        sender_role: Role,
        message: &NewMessage,
    ) -> impl Future<Output = Result<SendOutcome, AppError>> + Send;

    /// Messages with `seq > after_seq`, oldest first, at most `limit`.
    fn chat_messages_after(
        &self,
        conversation_id: &str,
        after_seq: u32,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<ChatMessage>, AppError>> + Send;

    /// Advances `role`'s read mark to `up_to_seq` (capped at the last seq).
    /// Returns the new mark when it moved forward, `None` when it did not or
    /// the conversation is closed.
    fn chat_mark_read(
        &self,
        conversation_id: &str,
        role: Role,
        up_to_seq: u32,
    ) -> impl Future<Output = Result<Option<u32>, AppError>> + Send;

    /// Deletes conversations closed more than `days` ago; their messages go
    /// with them (ON DELETE CASCADE). Returns how many conversations.
    fn chat_delete_closed_before(
        &self,
        days: i64,
    ) -> impl Future<Output = Result<u64, AppError>> + Send;

    /// Repair: closes every open conversation that a missed lifecycle hook
    /// left behind. Rides past pickup close as `ride_ended`; rides now held
    /// by a different driver close as `reassigned`. Returns the
    /// conversations it closed, for the caller to publish `closed` on.
    fn chat_close_orphaned(
        &self,
    ) -> impl Future<Output = Result<Vec<ConversationRow>, AppError>> + Send;
}

impl RideChatQueries for Database {
    async fn chat_open_for_assignment(
        &self,
        ride_id: &str,
        driver_id: &str,
        rider_id: &str,
    ) -> Result<OpenOutcome, AppError> {
        for _ in 0..RACE_ATTEMPTS {
            let attempt = read_committed(self, |tx| async move {
                let result = open_in(&tx, ride_id, driver_id, rider_id).await;
                (tx, result)
            })
            .await;
            match attempt {
                Err(Race::Lost) => continue,
                Err(Race::Failed(err)) => return Err(err),
                Ok(outcome) => return Ok(outcome),
            }
        }
        Err(AppError::InternalError(format!(
            "ride {ride_id}: lost the open-conversation race {RACE_ATTEMPTS} times"
        )))
    }

    async fn chat_close_for_ride(
        &self,
        ride_id: &str,
        reason: CloseReason,
    ) -> Result<Option<ConversationRow>, AppError> {
        let reason = stored_close_reason(reason)?;
        ConversationRow::find_by_statement(stmt(
            &format!(
                "UPDATE ride_conversations \
                 SET closed_at = NOW(), close_reason = $2 \
                 WHERE ride_id = $1 AND closed_at IS NULL \
                 RETURNING {CONVERSATION_COLUMNS}"
            ),
            vec![ride_id.into(), reason.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn chat_current_for_ride(
        &self,
        ride_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        ConversationRow::find_by_statement(stmt(
            &format!(
                "SELECT {CONVERSATION_COLUMNS} FROM ride_conversations \
                 WHERE ride_id = $1 \
                 ORDER BY (closed_at IS NULL) DESC, opened_at DESC, id DESC \
                 LIMIT 1"
            ),
            vec![ride_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn chat_latest_for_participant(
        &self,
        ride_id: &str,
        user_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        ConversationRow::find_by_statement(stmt(
            &format!(
                "SELECT {CONVERSATION_COLUMNS} FROM ride_conversations \
                 WHERE ride_id = $1 AND (rider_id = $2 OR driver_id = $2) \
                 ORDER BY opened_at DESC, id DESC LIMIT 1"
            ),
            vec![ride_id.into(), user_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn chat_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        ConversationRow::find_by_statement(stmt(
            &format!(
                "SELECT {CONVERSATION_COLUMNS} FROM ride_conversations \
                 WHERE id = $1"
            ),
            vec![conversation_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn chat_send(
        &self,
        conversation_id: &str,
        sender_id: &str,
        sender_role: Role,
        message: &NewMessage,
    ) -> Result<SendOutcome, AppError> {
        for _ in 0..RACE_ATTEMPTS {
            match send_once(
                self,
                conversation_id,
                sender_id,
                sender_role,
                message,
            )
            .await
            {
                Err(Race::Lost) => continue,
                Err(Race::Failed(err)) => return Err(err),
                Ok(outcome) => return Ok(outcome),
            }
        }
        Err(AppError::InternalError(format!(
            "conversation {conversation_id}: lost the send race \
             {RACE_ATTEMPTS} times"
        )))
    }

    async fn chat_messages_after(
        &self,
        conversation_id: &str,
        after_seq: u32,
        limit: u32,
    ) -> Result<Vec<ChatMessage>, AppError> {
        MessageRow::find_by_statement(stmt(
            &format!(
                "SELECT {MESSAGE_COLUMNS} FROM ride_conversation_messages \
                 WHERE conversation_id = $1 AND seq > $2 \
                 ORDER BY seq LIMIT $3"
            ),
            vec![
                conversation_id.into(),
                i64::from(after_seq).into(),
                i64::from(limit).into(),
            ],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?
        .into_iter()
        .map(MessageRow::into_message)
        .collect()
    }

    async fn chat_mark_read(
        &self,
        conversation_id: &str,
        role: Role,
        up_to_seq: u32,
    ) -> Result<Option<u32>, AppError> {
        let column = match role {
            Role::Rider => "rider_read_seq",
            Role::Driver => "driver_read_seq",
            Role::System => return Ok(None),
        };
        let row = ReadSeq::find_by_statement(stmt(
            &format!(
                "UPDATE ride_conversations \
                 SET {column} = LEAST($2, last_seq) \
                 WHERE id = $1 AND closed_at IS NULL \
                   AND {column} < LEAST($2, last_seq) \
                 RETURNING {column} AS read_seq"
            ),
            vec![conversation_id.into(), i64::from(up_to_seq).into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?;
        Ok(row.map(|r| to_seq(r.read_seq)))
    }

    async fn chat_delete_closed_before(
        &self,
        days: i64,
    ) -> Result<u64, AppError> {
        let result = self
            .conn()
            .execute(stmt(
                "DELETE FROM ride_conversations \
                 WHERE closed_at < NOW() - make_interval(days => $1::int)",
                vec![days.into()],
            ))
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected())
    }

    async fn chat_close_orphaned(
        &self,
    ) -> Result<Vec<ConversationRow>, AppError> {
        // Built from the enum so the lists cannot drift from the code that
        // decides what "on a trip" and "before pickup" mean.
        let list = |statuses: &[RideRequestStatus]| {
            statuses
                .iter()
                .map(|s| format!("'{s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let on_trip = list(&RideRequestStatus::ON_TRIP);
        let before_pickup = list(&RideRequestStatus::BEFORE_PICKUP);
        let returning = CONVERSATION_COLUMNS
            .split(", ")
            .map(|c| format!("c.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        ConversationRow::find_by_statement(stmt(
            &format!(
                "UPDATE ride_conversations c \
                 SET closed_at = NOW(), \
                     close_reason = CASE \
                         WHEN r.driver_id <> c.driver_id \
                          AND r.request_status::text IN ({on_trip}) \
                         THEN 'reassigned' ELSE 'ride_ended' END \
                 FROM ride_requests r \
                 WHERE r.id = c.ride_id AND c.closed_at IS NULL \
                   AND (r.request_status::text NOT IN ({before_pickup}) \
                        OR r.driver_id <> c.driver_id) \
                 RETURNING {returning}"
            ),
            vec![],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }
}

/// Why a transaction attempt did not produce a result.
enum Race {
    /// A unique constraint said another transaction got there first. Retry.
    Lost,
    Failed(AppError),
}

impl From<DbErr> for Race {
    fn from(err: DbErr) -> Self {
        // Matched on SQLSTATE, never on a constraint name (see
        // `queries::identity_uniqueness`).
        if matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) {
            Race::Lost
        } else {
            Race::Failed(db_err(err))
        }
    }
}

impl From<AppError> for Race {
    fn from(err: AppError) -> Self {
        Race::Failed(err)
    }
}

async fn open_in(
    tx: &DatabaseTransaction,
    ride_id: &str,
    driver_id: &str,
    rider_id: &str,
) -> Result<OpenOutcome, Race> {
    let current = ConversationRow::find_by_statement(stmt(
        &format!(
            "SELECT {CONVERSATION_COLUMNS} FROM ride_conversations \
             WHERE ride_id = $1 AND closed_at IS NULL FOR UPDATE"
        ),
        vec![ride_id.into()],
    ))
    .one(tx)
    .await?;

    let closed = match current {
        Some(conv) if conv.driver_id == driver_id => {
            return Ok(OpenOutcome::AlreadyOpen(conv));
        }
        Some(conv) => Some(
            ConversationRow::find_by_statement(stmt(
                &format!(
                    "UPDATE ride_conversations \
                     SET closed_at = NOW(), close_reason = 'reassigned' \
                     WHERE id = $1 RETURNING {CONVERSATION_COLUMNS}"
                ),
                vec![conv.id.into()],
            ))
            .one(tx)
            .await?
            .ok_or_else(|| {
                AppError::InternalError(
                    "locked conversation vanished".to_string(),
                )
            })?,
        ),
        None => None,
    };

    // A concurrent open that also found nothing makes this INSERT hit the
    // one-open-per-ride index: `Race::Lost`, and the retry sees its row.
    let opened = ConversationRow::find_by_statement(stmt(
        &format!(
            "INSERT INTO ride_conversations (id, ride_id, driver_id, rider_id) \
             VALUES ($1, $2, $3, $4) RETURNING {CONVERSATION_COLUMNS}"
        ),
        vec![
            ulid_string().into(),
            ride_id.into(),
            driver_id.into(),
            rider_id.into(),
        ],
    ))
    .one(tx)
    .await?
    .ok_or_else(|| {
        AppError::InternalError("INSERT returned no row".to_string())
    })?;

    Ok(match closed {
        Some(closed) => OpenOutcome::Reassigned { closed, opened },
        None => OpenOutcome::Opened(opened),
    })
}

/// What the send statement found: `sent` (stored now) or `duplicate` (stored
/// before), with the seq and time. No row: the conversation is closed.
#[derive(Debug, FromQueryResult)]
struct SendRow {
    outcome: String,
    seq: i32,
    created_at: DateTime<FixedOffset>,
}

/// Steps 1-3 of the send path in one statement (see the module docs).
const SEND_SQL: &str = "
    WITH existing AS (
        SELECT seq, created_at FROM ride_conversation_messages
         WHERE conversation_id = $1 AND client_msg_id = $2
    ), claimed AS (
        UPDATE ride_conversations SET last_seq = last_seq + 1
         WHERE id = $1 AND closed_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM existing)
        RETURNING last_seq
    ), inserted AS (
        INSERT INTO ride_conversation_messages
            (conversation_id, seq, client_msg_id, sender_id, sender_role,
             kind, body, quick_reply_code)
        SELECT $1, last_seq, $2, $3, $4, $5, $6, $7 FROM claimed
        RETURNING seq, created_at
    )
    SELECT 'sent' AS outcome, seq, created_at FROM inserted
    UNION ALL
    SELECT 'duplicate' AS outcome, seq, created_at FROM existing";

async fn send_once(
    db: &Database,
    conversation_id: &str,
    sender_id: &str,
    sender_role: Role,
    message: &NewMessage,
) -> Result<SendOutcome, Race> {
    let row = SendRow::find_by_statement(stmt(
        SEND_SQL,
        vec![
            conversation_id.into(),
            message.client_msg_id.into(),
            sender_id.into(),
            role_str(sender_role).into(),
            kind_str(message.kind).into(),
            message.body.as_str().into(),
            message.quick_reply_code.clone().into(),
        ],
    ))
    .one(db.conn())
    .await?;

    Ok(match row {
        None => SendOutcome::Closed,
        Some(row) if row.outcome == "duplicate" => {
            SendOutcome::Duplicate(Ack {
                client_msg_id: message.client_msg_id,
                seq: to_seq(row.seq),
                created_at: row.created_at.timestamp_millis(),
            })
        }
        Some(row) => SendOutcome::Sent(ChatMessage {
            conversation_id: conversation_id.to_string(),
            seq: to_seq(row.seq),
            client_msg_id: message.client_msg_id,
            sender_role,
            kind: message.kind,
            body: message.body.clone(),
            quick_reply_code: message.quick_reply_code.clone(),
            created_at: row.created_at.timestamp_millis(),
        }),
    })
}

/// Runs `f` in a READ COMMITTED transaction: waiters on a row lock queue and
/// then read the winner's committed row, instead of aborting as they would
/// under SERIALIZABLE (same as `queries::safety`).
async fn read_committed<F, Fut, T>(db: &Database, f: F) -> Result<T, Race>
where
    F: FnOnce(DatabaseTransaction) -> Fut,
    Fut: Future<Output = (DatabaseTransaction, Result<T, Race>)>,
{
    let tx = db
        .conn()
        .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
        .await
        .map_err(|e| Race::Failed(db_err(e)))?;
    let (tx, result) = f(tx).await;
    match result {
        Ok(value) => {
            tx.commit().await.map_err(|e| Race::Failed(db_err(e)))?;
            Ok(value)
        }
        Err(err) => {
            // Also undoes a claimed seq, which is what keeps seq gapless.
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

fn db_err(err: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(err.to_string())
}

fn stmt(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// Seq columns are INT with a `>= 0` CHECK, so this never clamps.
fn to_seq(seq: i32) -> u32 {
    u32::try_from(seq).unwrap_or(0)
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::Rider => "rider",
        Role::Driver => "driver",
        Role::System => "system",
    }
}

fn kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Text => "text",
        Kind::QuickReply => "quick_reply",
        Kind::System => "system",
    }
}

/// The CHECK constraints make an unknown value impossible, so failing to
/// parse is a corrupted row.
fn parse_role(s: &str) -> Result<Role, AppError> {
    match s {
        "rider" => Ok(Role::Rider),
        "driver" => Ok(Role::Driver),
        "system" => Ok(Role::System),
        _ => Err(AppError::InternalError(format!("unknown sender_role {s}"))),
    }
}

fn parse_kind(s: &str) -> Result<Kind, AppError> {
    match s {
        "text" => Ok(Kind::Text),
        "quick_reply" => Ok(Kind::QuickReply),
        "system" => Ok(Kind::System),
        _ => Err(AppError::InternalError(format!("unknown kind {s}"))),
    }
}

/// Only the two terminal reasons are stored; `reconnect` is a socket-level
/// event, not a state of the conversation.
fn stored_close_reason(reason: CloseReason) -> Result<&'static str, AppError> {
    match reason {
        CloseReason::RideEnded => Ok("ride_ended"),
        CloseReason::Reassigned => Ok("reassigned"),
        CloseReason::Reconnect => Err(AppError::InternalError(
            "`reconnect` does not close a conversation".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(rider: &str, driver: &str) -> ConversationRow {
        ConversationRow {
            id: "c".into(),
            ride_id: "r".into(),
            driver_id: driver.into(),
            rider_id: rider.into(),
            last_seq: 5,
            rider_read_seq: 4,
            driver_read_seq: 2,
            opened_at: chrono::Utc::now().fixed_offset(),
            closed_at: None,
            close_reason: None,
        }
    }

    #[test]
    fn participants_get_their_role_and_strangers_none() {
        let c = conv("rider-1", "driver-1");
        assert_eq!(c.role_of("rider-1"), Some(Role::Rider));
        assert_eq!(c.role_of("driver-1"), Some(Role::Driver));
        assert_eq!(c.role_of("someone"), None);
    }

    #[test]
    fn peer_read_seq_is_the_other_sides_mark() {
        let c = conv("rider-1", "driver-1");
        assert_eq!(c.peer_read_seq(Role::Rider), 2);
        assert_eq!(c.peer_read_seq(Role::Driver), 4);
    }

    #[test]
    fn stored_strings_round_trip() {
        for role in [Role::Rider, Role::Driver, Role::System] {
            assert_eq!(parse_role(role_str(role)).unwrap(), role);
        }
        for kind in [Kind::Text, Kind::QuickReply, Kind::System] {
            assert_eq!(parse_kind(kind_str(kind)).unwrap(), kind);
        }
    }

    #[test]
    fn reconnect_is_not_a_stored_close_reason() {
        assert!(stored_close_reason(CloseReason::Reconnect).is_err());
        let mut c = conv("r", "d");
        c.close_reason =
            Some(stored_close_reason(CloseReason::RideEnded).unwrap().into());
        assert_eq!(c.close_reason(), Some(CloseReason::RideEnded));
    }
}
