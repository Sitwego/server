//! Cross-replica fan-out of chat events through one Redis stream.
//!
//! Every replica must see every event: a rider's socket may be on one replica
//! and their driver's on another. So events go to a single stream,
//! `chat:events`, and each process runs ONE reader doing a plain blocking
//! `XREAD` from where it left off. There is deliberately no consumer group:
//! a group hands each entry to one consumer, which is load balancing, the
//! opposite of what is needed here.
//!
//! Inside a process, events are routed by conversation to a `broadcast`
//! channel that every session on that conversation subscribes to. Sessions
//! subscribe BEFORE reading their backlog and dedupe by `seq`, so an event
//! that lands between the two is delivered exactly once (see `session`).
//!
//! Publishing happens only after the database transaction committed, so the
//! stream is a notification channel, not the record: anything a session
//! misses (a lagging channel, a reader outage longer than the stream's
//! retention) is re-read from Postgres. When the reader recovers from a Redis
//! error it tells every local subscriber to do exactly that (`Resync`).

use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use fred::interfaces::{ClientLike, StreamsInterface};
use fred::types::streams::XReadResponse;
use redis_store::RedisConnectionPool;
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use super::frames::{ChatMessage, CloseReason, Role};

/// The stream every replica publishes to and reads from.
pub const CHAT_EVENTS_STREAM: &str = "chat:events";

/// Approximate stream length kept by `MAXLEN ~`. At a few events per message
/// this is hours of chat, far longer than any reader outage worth surviving
/// without a resync.
const STREAM_MAXLEN: i64 = 100_000;

/// Per-conversation channel capacity. A session further behind than this
/// gets `Lagged` and re-reads from the database.
const CHANNEL_CAPACITY: usize = 128;

const READ_BLOCK_MS: u64 = 5_000;
const READ_COUNT: u64 = 100;
const SWEEP_EVERY: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(10);

/// What travels through the hub. Small on purpose: a message event carries
/// the stored message, everything else is a few fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum HubEvent {
    /// A message that is committed to Postgres.
    Message(ChatMessage),
    /// Ephemeral; never stored.
    PeerTyping {
        role: Role,
    },
    PeerRead {
        role: Role,
        up_to_seq: u32,
    },
    Closed {
        reason: CloseReason,
    },
    /// Local only, never published: this process may have missed events, so
    /// every session re-reads its conversation from the database.
    #[serde(skip)]
    Resync,
}

/// Publishes without a [`Hub`]: for code that only announces events (the
/// ride handlers closing a conversation), not hosting sessions. Only after
/// the transaction committed.
pub async fn publish_to(
    redis: &RedisConnectionPool,
    stream: &str,
    conversation_id: &str,
    event: &HubEvent,
) -> Result<(), AppError> {
    let encoded = serde_json::to_string(event)
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    redis
        .xadd(
            stream,
            vec![("cid", conversation_id), ("ev", encoded.as_str())],
            STREAM_MAXLEN,
        )
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))
}

pub struct Hub {
    redis: Arc<RedisConnectionPool>,
    stream: String,
    routes: DashMap<String, broadcast::Sender<Arc<HubEvent>>>,
}

impl Hub {
    /// A hub on `stream` (`CHAT_EVENTS_STREAM` in production; tests use their
    /// own). Nothing is read until [`Hub::start`].
    pub fn new(
        redis: Arc<RedisConnectionPool>,
        stream: impl Into<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            redis,
            stream: stream.into(),
            routes: DashMap::new(),
        })
    }

    /// Publishes to every replica, this one included (delivery to local
    /// sessions also goes through the stream, so every session sees events
    /// in one order). Call only after the transaction committed.
    pub async fn publish(
        &self,
        conversation_id: &str,
        event: &HubEvent,
    ) -> Result<(), AppError> {
        publish_to(&self.redis, &self.stream, conversation_id, event).await
    }

    /// Events for one conversation from now on.
    pub fn subscribe(
        &self,
        conversation_id: &str,
    ) -> broadcast::Receiver<Arc<HubEvent>> {
        // The receiver is created while the entry's shard is locked, so the
        // sweep cannot drop the sender between lookup and subscribe.
        self.routes
            .entry(conversation_id.to_string())
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0)
            .subscribe()
    }

    /// Anchors the reader at the stream's current end, then starts it and
    /// the sweeper. Await this before accepting chat sockets: an event
    /// published before the anchor would never be read live.
    ///
    /// The handles run for the life of the process; tests abort them.
    pub async fn start(
        self: &Arc<Self>,
    ) -> Result<[JoinHandle<()>; 2], AppError> {
        let anchor =
            self.stream_end().await.map_err(AppError::InternalError)?;
        info!(
            tag = "chat_hub",
            stream = %self.stream,
            from = %anchor,
            "Chat hub reader started"
        );
        let reader = tokio::spawn(self.clone().run_reader(anchor));
        let hub = self.clone();
        let sweeper = tokio::spawn(async move {
            let mut every = tokio::time::interval(SWEEP_EVERY);
            loop {
                every.tick().await;
                hub.sweep();
            }
        });
        Ok([reader, sweeper])
    }

    fn route(&self, conversation_id: &str, event: Arc<HubEvent>) {
        if let Some(tx) = self.routes.get(conversation_id) {
            // No receivers is normal: nobody on this replica is in the chat.
            let _ = tx.send(event);
        }
    }

    fn resync_all(&self) {
        let event = Arc::new(HubEvent::Resync);
        for route in self.routes.iter() {
            let _ = route.value().send(event.clone());
        }
    }

    /// Drops channels nobody listens to any more. Returns how many. Runs
    /// every minute from [`Hub::start`].
    pub fn sweep(&self) -> usize {
        let before = self.routes.len();
        self.routes.retain(|_, tx| tx.receiver_count() > 0);
        before - self.routes.len()
    }

    async fn run_reader(self: Arc<Self>, anchor: String) {
        let mut backoff = Duration::from_millis(250);
        // The id of the last entry routed: reading resumes after it.
        let mut last_id = anchor;

        loop {
            let err = self.read_until_error(&mut last_id).await;
            error!(
                tag = "chat_hub_reader_error",
                stream = %self.stream,
                error = %err,
                retry_in_ms = backoff.as_millis() as u64,
                "Chat hub reader failed; sessions will resync"
            );
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
            // Whatever was published while we were down may since have been
            // trimmed away; the database is the record.
            self.resync_all();
        }
    }

    /// Reads on a dedicated connection until something fails, and returns
    /// what failed. A blocking XREAD holds its connection for up to
    /// `READ_BLOCK_MS`, so it must not share the pool's connections with
    /// ordinary commands.
    async fn read_until_error(&self, last_id: &mut String) -> String {
        let client = self.redis.pool.next().clone_new();
        if let Err(e) = client.init().await {
            return e.to_string();
        }
        loop {
            let response: Result<
                XReadResponse<String, String, String, String>,
                _,
            > = client
                .xread_map(
                    Some(READ_COUNT),
                    Some(READ_BLOCK_MS),
                    self.stream.as_str(),
                    last_id.as_str(),
                )
                .await;
            let response = match response {
                Ok(r) => r,
                // A block that times out returns nil, which fred reports as
                // a failed map conversion: an idle stream, not an error
                // (same as `redis_store::events::run_event_consumer`).
                Err(e) if e.details().contains("Cannot convert to map") => {
                    continue;
                }
                Err(e) => {
                    let _ = client.quit().await;
                    return e.to_string();
                }
            };
            for (_, entries) in response {
                for (id, fields) in entries {
                    self.dispatch(&id, &fields);
                    *last_id = id;
                }
            }
        }
    }

    /// The id of the stream's newest entry, or `0-0` when it is empty, so the
    /// reader starts at "now" without the gap a literal `$` would leave
    /// between consecutive reads.
    async fn stream_end(&self) -> Result<String, String> {
        let newest: Vec<(String, std::collections::HashMap<String, String>)> =
            self.redis
                .pool
                .next()
                .xrevrange(self.stream.as_str(), "+", "-", Some(1))
                .await
                .map_err(|e| e.to_string())?;
        Ok(newest
            .into_iter()
            .next()
            .map(|(id, _)| id)
            .unwrap_or_else(|| "0-0".to_string()))
    }

    fn dispatch(
        &self,
        id: &str,
        fields: &std::collections::HashMap<String, String>,
    ) {
        let (Some(cid), Some(ev)) = (fields.get("cid"), fields.get("ev"))
        else {
            warn!(tag = "chat_hub", entry = %id, "Malformed chat event; skipped");
            return;
        };
        match serde_json::from_str::<HubEvent>(ev) {
            Ok(event) => self.route(cid, Arc::new(event)),
            // Logged without the payload: it may hold a message body.
            Err(e) => warn!(
                tag = "chat_hub",
                entry = %id,
                conversation_id = %cid,
                error = %e,
                "Undecodable chat event; skipped"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::frames::Kind;

    #[test]
    fn events_round_trip_through_their_stream_encoding() {
        let events = [
            HubEvent::Message(ChatMessage {
                conversation_id: "c".into(),
                seq: 3,
                client_msg_id: uuid::Uuid::nil(),
                sender_role: Role::Rider,
                kind: Kind::Text,
                body: "hi".into(),
                quick_reply_code: None,
                created_at: 1,
            }),
            HubEvent::PeerTyping { role: Role::Driver },
            HubEvent::PeerRead {
                role: Role::Rider,
                up_to_seq: 2,
            },
            HubEvent::Closed {
                reason: CloseReason::RideEnded,
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<HubEvent>(&json).unwrap(), event);
        }
    }

    #[test]
    fn resync_is_never_published() {
        assert!(serde_json::to_string(&HubEvent::Resync).is_err());
    }
}
