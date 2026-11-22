//! The ride lifecycle's effect on chat: called from the ride handlers.
//!
//! - A driver accepting a ride opens its conversation. If another driver's
//!   conversation was open, that one closes as `reassigned`.
//! - The trip starting closes it as `ride_ended`: chat is for the pickup, and
//!   an open channel with the rider in the car only invites distraction.
//! - The ride completing or being cancelled closes it the same way (when it
//!   never started, or the start hook was missed).
//!
//! Every function here is idempotent (ride transitions are retried by the
//! apps) and best-effort: it runs after the ride's own status write, which is
//! not transactional today, and a failure is logged, never returned. The
//! repair sweep in `jobs::chat_retention` closes anything a failure left
//! open, within five minutes.

use tracing::{error, info};

use super::frames::CloseReason;
use super::hub::{CHAT_EVENTS_STREAM, HubEvent, publish_to};
use crate::APIContext;
use crate::queries::ride_chat::{
    ConversationRow, OpenOutcome, RideChatQueries,
};
use db_store::Database;
use redis_store::RedisConnectionPool;

/// `driver_id` now holds the ride.
pub async fn ride_accepted(
    ctx: &APIContext,
    ride_id: &str,
    driver_id: &str,
    rider_id: &str,
) {
    let chat = Chat::live(ctx);
    chat.ride_accepted(ride_id, driver_id, rider_id).await;
}

/// The rider is on board: chat is over.
pub async fn trip_started(ctx: &APIContext, ride_id: &str) {
    Chat::live(ctx).trip_started(ride_id).await;
}

/// The ride completed or was cancelled.
pub async fn ride_ended(ctx: &APIContext, ride_id: &str) {
    Chat::live(ctx).ride_ended(ride_id).await;
}

/// Tells live sessions, on every replica, that `conv` closed. Its state is
/// already committed, so a lost announcement only delays the end until each
/// session's next resync or reconnect.
pub async fn announce_closed(
    ctx: &APIContext,
    conv: &ConversationRow,
    reason: CloseReason,
) {
    Chat::live(ctx).announce_closed(conv, reason).await;
}

/// The same operations on explicit parts, so tests can use their own stream.
pub struct Chat<'a> {
    pub db: &'a Database,
    pub redis: &'a RedisConnectionPool,
    pub stream: &'a str,
}

impl<'a> Chat<'a> {
    fn live(ctx: &'a APIContext) -> Self {
        Self {
            db: &ctx.db,
            redis: &ctx.redis,
            stream: CHAT_EVENTS_STREAM,
        }
    }

    pub async fn ride_accepted(
        &self,
        ride_id: &str,
        driver_id: &str,
        rider_id: &str,
    ) {
        match self
            .db
            .chat_open_for_assignment(ride_id, driver_id, rider_id)
            .await
        {
            Ok(OpenOutcome::Opened(conv)) => info!(
                tag = "chat_lifecycle",
                conversation_id = %conv.id,
                ride_id,
                "Conversation opened"
            ),
            Ok(OpenOutcome::AlreadyOpen(_)) => {}
            Ok(OpenOutcome::Reassigned { closed, opened }) => {
                info!(
                    tag = "chat_lifecycle",
                    conversation_id = %opened.id,
                    previous = %closed.id,
                    ride_id,
                    "Conversation reassigned to a new driver"
                );
                self.announce_closed(&closed, CloseReason::Reassigned).await;
            }
            Err(err) => error!(
                tag = "chat_lifecycle_failed",
                ride_id,
                error = %err,
                "Could not open the ride's conversation"
            ),
        }
    }

    pub async fn trip_started(&self, ride_id: &str) {
        self.close(ride_id, "Conversation closed: trip started").await;
    }

    pub async fn ride_ended(&self, ride_id: &str) {
        self.close(ride_id, "Conversation closed: ride ended").await;
    }

    async fn close(&self, ride_id: &str, why: &str) {
        match self.db.chat_close_for_ride(ride_id, CloseReason::RideEnded).await
        {
            Ok(Some(conv)) => {
                info!(
                    tag = "chat_lifecycle",
                    conversation_id = %conv.id,
                    ride_id,
                    "{why}"
                );
                self.announce_closed(&conv, CloseReason::RideEnded).await;
            }
            // Already closed (a retried transition), or the ride never had one.
            Ok(None) => {}
            Err(err) => error!(
                tag = "chat_lifecycle_failed",
                ride_id,
                error = %err,
                "Could not close the ride's conversation; the repair sweep will"
            ),
        }
    }

    pub async fn announce_closed(
        &self,
        conv: &ConversationRow,
        reason: CloseReason,
    ) {
        if let Err(err) = publish_to(
            self.redis,
            self.stream,
            &conv.id,
            &HubEvent::Closed { reason },
        )
        .await
        {
            error!(
                tag = "chat_publish_failed",
                conversation_id = %conv.id,
                ride_id = %conv.ride_id,
                error = %err,
                "Conversation close not announced"
            );
        }
    }
}
