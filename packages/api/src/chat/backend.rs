//! Everything a chat session needs from the outside world, behind one trait,
//! so the session's logic can be tested against an in-memory fake.
//!
//! [`LiveBackend`] is the production implementation: Postgres through
//! `RideChatQueries`, the Redis [`Hub`] and [`Presence`], and the shared
//! Redis rate limiter.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use db_store::Database;
use notif_api::GorushClient;
use redis_store::r_types::AppError;
use redis_store::rate_limit::{Limiter, RedisLimiter};
use tokio::sync::broadcast;
use tracing::error;

use super::frames::{ChatMessage, Role};
use super::hub::{Hub, HubEvent};
use super::limits;
use super::presence::Presence;
use super::push;
use crate::queries::ride_chat::{
    ConversationRow, NewMessage, RideChatQueries, SendOutcome,
};

pub trait ChatBackend: Send + Sync + 'static {
    fn current_for_ride(
        &self,
        ride_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    fn latest_for_participant(
        &self,
        ride_id: &str,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    fn conversation(
        &self,
        conversation_id: &str,
    ) -> impl Future<Output = Result<Option<ConversationRow>, AppError>> + Send;

    fn messages_after(
        &self,
        conversation_id: &str,
        after_seq: u32,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<ChatMessage>, AppError>> + Send;

    fn send(
        &self,
        conversation_id: &str,
        sender_id: &str,
        sender_role: Role,
        message: &NewMessage,
    ) -> impl Future<Output = Result<SendOutcome, AppError>> + Send;

    fn mark_read(
        &self,
        conversation_id: &str,
        role: Role,
        up_to_seq: u32,
    ) -> impl Future<Output = Result<Option<u32>, AppError>> + Send;

    /// To every replica. Only for committed state (or ephemeral typing).
    fn publish(
        &self,
        conversation_id: &str,
        event: HubEvent,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    fn subscribe(
        &self,
        conversation_id: &str,
    ) -> broadcast::Receiver<Arc<HubEvent>>;

    /// `None` when the user is at the session cap.
    fn presence_join(
        &self,
        conversation_id: &str,
        role: Role,
    ) -> impl Future<Output = Result<Option<String>, AppError>> + Send;

    fn presence_refresh(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    fn presence_leave(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// Takes one send from the sender's rate budget. `Ok(None)` admits it;
    /// `Ok(Some(ms))` refuses it, to be retried after `ms`.
    fn admit_send(
        &self,
        sender_id: &str,
    ) -> impl Future<Output = Result<Option<u32>, AppError>> + Send;

    /// Pushes `message` to its recipient if they have no live session.
    /// Never fails: a push is a courtesy, the message is already stored.
    fn notify_if_offline(
        &self,
        conv: &ConversationRow,
        message: &ChatMessage,
    ) -> impl Future<Output = ()> + Send;
}

pub struct LiveBackend {
    pub db: Arc<Database>,
    pub hub: Arc<Hub>,
    pub presence: Presence,
    pub limiter: RedisLimiter,
    /// `None` turns push off (tests that do not exercise it).
    pub notif: Option<Arc<GorushClient>>,
}

/// A publish that fails leaves a committed message undelivered until the
/// recipient's next resync, so it is retried briefly before giving up.
const PUBLISH_ATTEMPTS: u32 = 3;

impl ChatBackend for LiveBackend {
    async fn current_for_ride(
        &self,
        ride_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        self.db.chat_current_for_ride(ride_id).await
    }

    async fn latest_for_participant(
        &self,
        ride_id: &str,
        user_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        self.db.chat_latest_for_participant(ride_id, user_id).await
    }

    async fn conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        self.db.chat_conversation(conversation_id).await
    }

    async fn messages_after(
        &self,
        conversation_id: &str,
        after_seq: u32,
        limit: u32,
    ) -> Result<Vec<ChatMessage>, AppError> {
        self.db.chat_messages_after(conversation_id, after_seq, limit).await
    }

    async fn send(
        &self,
        conversation_id: &str,
        sender_id: &str,
        sender_role: Role,
        message: &NewMessage,
    ) -> Result<SendOutcome, AppError> {
        self.db
            .chat_send(conversation_id, sender_id, sender_role, message)
            .await
    }

    async fn mark_read(
        &self,
        conversation_id: &str,
        role: Role,
        up_to_seq: u32,
    ) -> Result<Option<u32>, AppError> {
        self.db.chat_mark_read(conversation_id, role, up_to_seq).await
    }

    async fn publish(
        &self,
        conversation_id: &str,
        event: HubEvent,
    ) -> Result<(), AppError> {
        let mut attempt = 1;
        loop {
            match self.hub.publish(conversation_id, &event).await {
                Ok(()) => return Ok(()),
                Err(err) if attempt >= PUBLISH_ATTEMPTS => {
                    error!(
                        tag = "chat_publish_failed",
                        conversation_id,
                        error = %err,
                        "Chat event not published; recipients get it on resync"
                    );
                    return Err(err);
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(
                        50 * u64::from(attempt),
                    ))
                    .await;
                    attempt += 1;
                }
            }
        }
    }

    fn subscribe(
        &self,
        conversation_id: &str,
    ) -> broadcast::Receiver<Arc<HubEvent>> {
        self.hub.subscribe(conversation_id)
    }

    async fn presence_join(
        &self,
        conversation_id: &str,
        role: Role,
    ) -> Result<Option<String>, AppError> {
        self.presence.join(conversation_id, role).await
    }

    async fn presence_refresh(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> Result<(), AppError> {
        self.presence.refresh(conversation_id, role, session_id).await
    }

    async fn presence_leave(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> Result<(), AppError> {
        self.presence.leave(conversation_id, role, session_id).await
    }

    async fn admit_send(
        &self,
        sender_id: &str,
    ) -> Result<Option<u32>, AppError> {
        let decision = self
            .limiter
            .check(&limits::send_limit_key(sender_id), &limits::send_policy())
            .await?;
        Ok((!decision.allowed).then(|| {
            u32::try_from(decision.retry_after_ms.max(1)).unwrap_or(u32::MAX)
        }))
    }

    async fn notify_if_offline(
        &self,
        conv: &ConversationRow,
        message: &ChatMessage,
    ) {
        let Some(notif) = &self.notif else {
            return;
        };
        let (role, _) = push::recipient(conv, message);
        // If presence cannot be read, push anyway: a notification for someone
        // who turns out to be connected is cheaper than a missed message.
        let online =
            self.presence.is_online(&conv.id, role).await.unwrap_or(false);
        if !online {
            tracing::info!(
                tag = "chat_push_fallback",
                conversation_id = %conv.id,
                ride_id = %conv.ride_id,
                seq = message.seq,
                "Recipient offline; pushing"
            );
            push::notify(self.db.clone(), notif.clone(), conv, message);
        }
    }
}
