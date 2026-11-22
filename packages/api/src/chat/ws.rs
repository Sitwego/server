//! `GET /api/rides/{ride_id}/chat`: the chat WebSocket.
//!
//! The route is deliberately NOT behind `auth_middleware`. The client library
//! cannot see an HTTP status on a failed upgrade (PLAN.md §1.5), so every
//! refusal happens after the upgrade, as a close code the app can act on:
//!
//! | refusal                         | close |
//! |---------------------------------|-------|
//! | chat switched off (kill switch) | 1013  |
//! | server draining                 | 1012  |
//! | token missing/invalid/revoked   | 4401  |
//!
//! Authentication itself is the same as `auth_middleware`'s: the JWT, then
//! the session-revocation check.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, header::AUTHORIZATION};
use axum::response::Response;
use axum::routing::get;
use chrono::DateTime;
use futures::StreamExt;
use tokio::sync::mpsc;
use tracing::{debug, error, info};
use ws_server::{Drain, FrameError, Limits, WebSocketUpgrade, close_code};

use super::backend::LiveBackend;
use super::frames::{ClientFrame, ServerFrame};
use super::hub::{CHAT_EVENTS_STREAM, Hub};
use super::presence::Presence;
use super::session::{self, Caller, CloseCode, Outgoing, SessionConfig};
use crate::APIContext;
use crate::auth_token::Claims;
use db_store::Database;
use notif_api::GorushClient;
use redis_store::RedisConnectionPool;

type SocketOut = ws_server::Outgoing<ServerFrame>;

/// Everything the chat routes need.
pub struct ChatServer {
    pub db: Arc<Database>,
    pub redis: Arc<RedisConnectionPool>,
    pub jwt_secret: String,
    pub backend: Arc<LiveBackend>,
    pub drain: Drain,
    pub session: SessionConfig,
    pub limits: Limits,
    /// The kill switch, read at boot.
    pub enabled: bool,
}

/// How a [`ChatServer`] is put together. Production uses
/// [`ChatServer::start`]; tests build one directly to use their own stream.
pub struct ChatParts {
    pub db: Arc<Database>,
    pub redis: Arc<RedisConnectionPool>,
    pub jwt_secret: String,
    pub stream: String,
    /// Push for offline recipients; `None` turns it off.
    pub notif: Option<Arc<GorushClient>>,
    pub enabled: bool,
    pub session: SessionConfig,
    pub limits: Limits,
}

impl ChatServer {
    /// The production chat server, configured from the API's config.
    pub async fn start(ctx: Arc<APIContext>) -> Arc<Self> {
        if !ctx.config.ride_chat_enabled {
            info!(tag = "chat", "Ride chat disabled (RIDE_CHAT_ENABLED)");
        }
        Self::from_parts(ChatParts {
            db: ctx.db.clone(),
            redis: ctx.redis.clone(),
            jwt_secret: ctx.config.jwt_secrete_key.clone(),
            stream: CHAT_EVENTS_STREAM.to_string(),
            notif: Some(ctx.notif.clone()),
            enabled: ctx.config.ride_chat_enabled,
            session: SessionConfig {
                readonly_window: chrono::Duration::hours(
                    ctx.config.chat_readonly_window_hours,
                ),
                ..SessionConfig::default()
            },
            limits: Limits::default(),
        })
        .await
    }

    /// Builds the server and, when enabled, starts the hub reader. Await this
    /// before serving: an event published before the reader anchors would
    /// never reach a live session. If the hub cannot start (Redis down at
    /// boot), chat runs disabled rather than failing the whole API.
    pub async fn from_parts(parts: ChatParts) -> Arc<Self> {
        let hub = Hub::new(parts.redis.clone(), parts.stream);
        let mut enabled = parts.enabled;
        if enabled {
            match hub.start().await {
                // The reader and sweeper run for the life of the process.
                Ok(_tasks) => info!(tag = "chat", "Ride chat enabled"),
                Err(err) => {
                    error!(
                        tag = "chat_hub_reader_error",
                        error = %err,
                        "Chat hub failed to start; ride chat DISABLED"
                    );
                    enabled = false;
                }
            }
        }
        let backend = Arc::new(LiveBackend {
            db: parts.db.clone(),
            presence: Presence::new(parts.redis.clone()),
            limiter: redis_store::rate_limit::RedisLimiter::new(&parts.redis),
            hub,
            notif: parts.notif,
        });
        Arc::new(Self {
            db: parts.db,
            redis: parts.redis,
            jwt_secret: parts.jwt_secret,
            backend,
            drain: Drain::new(),
            session: parts.session,
            limits: parts.limits,
            enabled,
        })
    }
}

/// The public (self-authenticating) chat routes.
pub fn router(chat: Arc<ChatServer>) -> Router {
    Router::new()
        .route("/api/rides/{ride_id}/chat", get(connect))
        .with_state(chat)
}

pub async fn connect(
    State(chat): State<Arc<ChatServer>>,
    Path(ride_id): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let caller = authenticate(&chat, &headers).await;
    let limits = chat.limits.clone();
    limits.apply(upgrade).on_upgrade(move |socket| async move {
        let limits = chat.limits.clone();
        ws_server::serve(socket, limits, move |inbound, out| {
            handle(chat, ride_id, caller, inbound, out)
        })
        .await
    })
}

async fn handle(
    chat: Arc<ChatServer>,
    ride_id: String,
    caller: Option<Caller>,
    inbound: ws_server::Inbound<ClientFrame>,
    out: mpsc::Sender<SocketOut>,
) {
    let refuse = |code: u16, reason: &str| {
        let out = out.clone();
        let reason = reason.to_string();
        async move {
            let _ = out.send(SocketOut::Close(code, reason)).await;
        }
    };
    if !chat.enabled {
        return refuse(close_code::TRY_AGAIN_LATER, "chat unavailable").await;
    }
    let Some(_guard) = chat.drain.guard() else {
        return refuse(close_code::SERVICE_RESTART, "restarting").await;
    };
    let Some(caller) = caller else {
        return refuse(CloseCode::Unauthenticated.code(), "unauthenticated")
            .await;
    };

    // The socket is for one ride: a join for another one is a protocol error.
    let inbound = inbound.map(move |frame| match frame {
        Ok(ClientFrame::Join(join)) if join.ride_id != ride_id => {
            Err(FrameError::Decode("join is for another ride".into()))
        }
        other => other,
    });

    let (session_tx, mut session_rx) = mpsc::channel::<Outgoing>(64);
    let session = async move {
        session::run(
            &*chat.backend,
            &chat.session,
            &caller,
            inbound,
            &session_tx,
            chat.drain.signal(),
        )
        .await
        // `session_tx` drops here, which ends the forwarder.
    };
    let forward = async move {
        while let Some(item) = session_rx.recv().await {
            let (item, last) = match item {
                Outgoing::Frame(frame) => (SocketOut::Frame(frame), false),
                Outgoing::Close(code) => {
                    (SocketOut::Close(code.code(), reason(code).into()), true)
                }
            };
            if out.send(item).await.is_err() || last {
                break;
            }
        }
    };
    let (ended, ()) = tokio::join!(session, forward);
    debug!(tag = "chat_ws", ended = ?ended, "Chat socket finished");
}

/// The caller, if the bearer token is valid, unexpired and not revoked.
async fn authenticate(
    chat: &ChatServer,
    headers: &HeaderMap,
) -> Option<Caller> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .trim();
    let claims = Claims::decode_token(token, &chat.jwt_secret).ok()?;
    if crate::auth_middleware::session_revoked(&chat.db, &chat.redis, &claims)
        .await
    {
        return None;
    }
    let token_expires_at = DateTime::from_timestamp(claims.exp as i64, 0)?;
    Some(Caller {
        user_id: claims.sub,
        token_expires_at,
    })
}

fn reason(code: CloseCode) -> &'static str {
    match code {
        CloseCode::Normal => "",
        CloseCode::ServiceRestart => "restarting",
        CloseCode::TryAgainLater => "try again later",
        CloseCode::Protocol => "protocol error",
        CloseCode::Unauthenticated => "unauthenticated",
        CloseCode::Forbidden => "forbidden",
    }
}
