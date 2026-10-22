//! Who is connected to a conversation right now, across all replicas.
//!
//! One sorted set per conversation and role, `chat:online:{cid}:{role}`,
//! whose members are session ids scored by when each session was last seen.
//! A member counts as present for `PRESENCE_TTL` after its last ping.
//!
//! It is a set rather than a flag because reconnects overlap: the new socket
//! joins before the old one notices it is dead, and the old one leaving must
//! not mark a connected user offline. It is a SORTED set (the spec says a
//! plain set) so that each member expires on its own: with a plain set and a
//! key-level EXPIRE, a session on a replica that died never leaves, and stays
//! "online" for as long as any other session keeps refreshing the key. That
//! would silence push notifications to someone who is really offline.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use fred::interfaces::{KeysInterface, SortedSetsInterface};
use redis_store::RedisConnectionPool;
use redis_store::r_types::AppError;
use utils::gen_strings::ulid_string;

use super::frames::Role;

/// How long a session counts as present after its last ping. Clients ping
/// every 20s (`ping_interval_secs`), so this tolerates two missed pings.
pub const PRESENCE_TTL: Duration = Duration::from_secs(60);

/// At most this many concurrent sessions per user per conversation.
pub const MAX_SESSIONS: u64 = 3;

#[derive(Clone)]
pub struct Presence {
    redis: Arc<RedisConnectionPool>,
    prefix: String,
}

impl Presence {
    pub fn new(redis: Arc<RedisConnectionPool>) -> Self {
        Self::with_prefix(redis, "chat:online")
    }

    /// For tests, so they cannot see each other's keys.
    pub fn with_prefix(
        redis: Arc<RedisConnectionPool>,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            redis,
            prefix: prefix.into(),
        }
    }

    /// Registers a new session. Returns its id, or `None` when the user
    /// already has `MAX_SESSIONS` live sessions on this conversation.
    ///
    /// Adds first and checks after, so two joins racing at the cap both see
    /// too many and both back out: the cap can be undershot by a race, never
    /// exceeded.
    pub async fn join(
        &self,
        conversation_id: &str,
        role: Role,
    ) -> Result<Option<String>, AppError> {
        let key = self.key(conversation_id, role);
        let session_id = ulid_string();
        let client = self.redis.pool.next();
        self.prune(&key).await?;
        let _: () = client
            .zadd(
                &key,
                None,
                None,
                false,
                false,
                (now_ms() as f64, session_id.as_str()),
            )
            .await
            .map_err(redis_err)?;
        self.touch(&key).await?;
        let live: u64 = client.zcard(&key).await.map_err(redis_err)?;
        if live > MAX_SESSIONS {
            let _: () = client
                .zrem(&key, session_id.as_str())
                .await
                .map_err(redis_err)?;
            return Ok(None);
        }
        Ok(Some(session_id))
    }

    /// Marks the session as still present. Called on every client ping.
    pub async fn refresh(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> Result<(), AppError> {
        let key = self.key(conversation_id, role);
        let _: () = self
            .redis
            .pool
            .next()
            .zadd(
                &key,
                None,
                None,
                false,
                false,
                (now_ms() as f64, session_id),
            )
            .await
            .map_err(redis_err)?;
        self.touch(&key).await
    }

    pub async fn leave(
        &self,
        conversation_id: &str,
        role: Role,
        session_id: &str,
    ) -> Result<(), AppError> {
        let _: () = self
            .redis
            .pool
            .next()
            .zrem(self.key(conversation_id, role), session_id)
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    /// Whether anyone in `role` has a live session on the conversation.
    pub async fn is_online(
        &self,
        conversation_id: &str,
        role: Role,
    ) -> Result<bool, AppError> {
        let live: u64 = self
            .redis
            .pool
            .next()
            .zcount(
                self.key(conversation_id, role),
                (now_ms() - ttl_ms()) as f64,
                f64::INFINITY,
            )
            .await
            .map_err(redis_err)?;
        Ok(live > 0)
    }

    fn key(&self, conversation_id: &str, role: Role) -> String {
        let role = match role {
            Role::Rider => "rider",
            Role::Driver => "driver",
            Role::System => "system",
        };
        format!("{}:{conversation_id}:{role}", self.prefix)
    }

    /// Drops members not seen within the TTL.
    async fn prune(&self, key: &str) -> Result<(), AppError> {
        let _: () = self
            .redis
            .pool
            .next()
            .zremrangebyscore(
                key,
                f64::NEG_INFINITY,
                (now_ms() - ttl_ms()) as f64,
            )
            .await
            .map_err(redis_err)?;
        Ok(())
    }

    /// The whole key outlives its newest member by one TTL, so a
    /// conversation everyone left cleans itself up.
    async fn touch(&self, key: &str) -> Result<(), AppError> {
        let _: () = self
            .redis
            .pool
            .next()
            .expire(key, 2 * PRESENCE_TTL.as_secs() as i64, None)
            .await
            .map_err(redis_err)?;
        Ok(())
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn ttl_ms() -> i64 {
    PRESENCE_TTL.as_millis() as i64
}

fn redis_err(err: fred::error::Error) -> AppError {
    AppError::InternalError(err.to_string())
}
