//! One client's chat session: from its `join` frame to the socket closing.
//!
//! Transport-free on purpose. It reads decoded [`ClientFrame`]s from a stream
//! and writes [`Outgoing`] items to a channel; `chat::ws` turns those into
//! WebSocket frames and close codes. Everything else goes through
//! [`ChatBackend`], so the whole flow is tested against an in-memory fake.
//!
//! The order of a join is what keeps delivery exactly-once:
//!
//! 1. authorise the caller against the ride's conversation;
//! 2. SUBSCRIBE to the hub;
//! 3. then read the backlog after the client's `last_seq`;
//! 4. send `joined`, then live events, skipping any `seq` at or below the
//!    high-water mark `hw` (the newest seq this socket has sent).
//!
//! A message committed between 2 and 3 is both in the backlog and queued on
//! the subscription; the `hw` check drops the second copy. Subscribing after
//! the backlog instead would lose it. Any gap (a live `seq` above `hw + 1`)
//! or lagging subscription is repaired by re-reading from Postgres.

use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

use super::backend::ChatBackend;
use super::frames::{
    Ack, ChatError, ChatMessage, ClientFrame, CloseReason, Closed, ErrorCode,
    Join, Joined, PeerRead, PeerTyping, Pong, Role, SendMsg, ServerFrame,
};
use super::hub::HubEvent;
use super::limits::{self, TypingThrottle};
use crate::queries::ride_chat::{ConversationRow, SendOutcome};

/// Sent to clients in `joined`: how often to send `ping`.
pub const PING_INTERVAL_SECS: u32 = 20;

/// Backlog and resync reads are paged so one huge conversation cannot hold a
/// connection or a frame hostage.
const PAGE: u32 = 500;

/// How a session ends its socket. `chat::ws` maps these to close codes; see
/// the table in PROTOCOL.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCode {
    /// 1000, after a `closed` frame.
    Normal,
    /// 1012: the server is draining; reconnect.
    ServiceRestart,
    /// 1013: chat unavailable right now; reconnect with backoff.
    TryAgainLater,
    /// 4400: the client broke the protocol.
    Protocol,
    /// 4401: token invalid, expired or revoked.
    Unauthenticated,
    /// 4403: not a participant.
    Forbidden,
}

impl CloseCode {
    pub fn code(self) -> u16 {
        match self {
            CloseCode::Normal => 1000,
            CloseCode::ServiceRestart => 1012,
            CloseCode::TryAgainLater => 1013,
            CloseCode::Protocol => 4400,
            CloseCode::Unauthenticated => 4401,
            CloseCode::Forbidden => 4403,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    Frame(ServerFrame),
    Close(CloseCode),
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub ping_interval_secs: u32,
    /// How long after a conversation closes its participants may still read it.
    pub readonly_window: chrono::Duration,
    /// How long a new socket may take to send `join`.
    pub join_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            ping_interval_secs: PING_INTERVAL_SECS,
            readonly_window: chrono::Duration::hours(24),
            join_timeout: Duration::from_secs(10),
        }
    }
}

/// The authenticated caller.
#[derive(Debug, Clone)]
pub struct Caller {
    pub user_id: String,
    /// The JWT's `exp`: the session ends with 4401 when it passes.
    pub token_expires_at: DateTime<Utc>,
}

/// How a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The client went away (stream ended or the outgoing channel closed).
    ClientGone,
    /// The server closed the socket with this code.
    Closed(CloseCode),
}

/// Runs one session to its end. `shutdown` resolving means the server is
/// draining: the client is told to reconnect elsewhere.
pub async fn run<B, S, E, F>(
    backend: &B,
    config: &SessionConfig,
    caller: &Caller,
    mut inbound: S,
    out: &mpsc::Sender<Outgoing>,
    shutdown: F,
) -> Ended
where
    B: ChatBackend,
    S: Stream<Item = Result<ClientFrame, E>> + Unpin + Send,
    E: Display,
    F: Future<Output = ()> + Send,
{
    tokio::pin!(shutdown);
    let until_expiry = (caller.token_expires_at - Utc::now())
        .to_std()
        .unwrap_or(Duration::ZERO);
    let expiry = tokio::time::sleep(until_expiry);
    tokio::pin!(expiry);

    // 1. The first frame must be `join`.
    let first = tokio::select! {
        biased;
        _ = &mut shutdown => return draining(out).await,
        _ = &mut expiry => return close(out, CloseCode::Unauthenticated).await,
        first = tokio::time::timeout(config.join_timeout, inbound.next()) => first,
    };
    let join = match first {
        Ok(Some(Ok(ClientFrame::Join(join)))) => join,
        Ok(None) => return Ended::ClientGone,
        Ok(Some(Err(err))) => {
            debug!(tag = "chat_session", error = %err, "Undecodable first frame");
            return close(out, CloseCode::Protocol).await;
        }
        Ok(Some(Ok(_))) | Err(_) => {
            return close(out, CloseCode::Protocol).await;
        }
    };

    // 2. Authorise against the ride's conversation.
    let conv = match authorise(backend, &join, caller).await {
        Ok(conv) => conv,
        Err(code) => return close(out, code).await,
    };
    let Some(role) = conv.role_of(&caller.user_id) else {
        return close(out, CloseCode::Forbidden).await;
    };

    if !conv.is_open() {
        return join_closed(backend, config, out, &join, &conv, role).await;
    }

    let session_id = match backend.presence_join(&conv.id, role).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            warn!(
                tag = "chat_session_cap",
                conversation_id = %conv.id,
                ride_id = %conv.ride_id,
                role = ?role,
                "Too many concurrent sessions; refused"
            );
            return close(out, CloseCode::TryAgainLater).await;
        }
        Err(err) => {
            warn!(tag = "chat_session", error = %err, "Presence unavailable");
            return close(out, CloseCode::TryAgainLater).await;
        }
    };
    info!(
        tag = "chat_session_open",
        conversation_id = %conv.id,
        ride_id = %conv.ride_id,
        role = ?role,
        "Chat session opened"
    );

    let mut active = Active {
        backend,
        out,
        live: backend.subscribe(&conv.id),
        hw: 0,
        typing: TypingThrottle::default(),
        user_id: &caller.user_id,
        session_id: &session_id,
        role,
        conv,
    };
    let ended = match active.open(config, &join).await {
        Err(ended) => ended,
        Ok(()) => active.serve(&mut inbound, &mut shutdown, &mut expiry).await,
    };

    let conv = &active.conv;
    if let Err(err) = backend.presence_leave(&conv.id, role, &session_id).await
    {
        // The member expires on its own after the presence TTL.
        warn!(tag = "chat_session", error = %err, "Presence leave failed");
    }
    info!(
        tag = "chat_session_close",
        conversation_id = %conv.id,
        ride_id = %conv.ride_id,
        role = ?role,
        ended = ?ended,
        "Chat session closed"
    );
    ended
}

/// Finds the conversation the caller may join on this ride.
async fn authorise<B: ChatBackend>(
    backend: &B,
    join: &Join,
    caller: &Caller,
) -> Result<ConversationRow, CloseCode> {
    match backend.latest_for_participant(&join.ride_id, &caller.user_id).await {
        Ok(Some(conv)) => Ok(conv),
        // Not a participant. If the ride has a conversation, they are a
        // stranger to it; if it has none, it is probably about to be opened
        // (the driver just accepted), so the client should retry.
        Ok(None) => match backend.current_for_ride(&join.ride_id).await {
            Ok(Some(_)) => Err(CloseCode::Forbidden),
            Ok(None) => Err(CloseCode::TryAgainLater),
            Err(err) => Err(backend_error("join lookup", &join.ride_id, &err)),
        },
        Err(err) => Err(backend_error("join lookup", &join.ride_id, &err)),
    }
}

/// Joining a conversation that is already closed.
async fn join_closed<B: ChatBackend>(
    backend: &B,
    config: &SessionConfig,
    out: &mpsc::Sender<Outgoing>,
    join: &Join,
    conv: &ConversationRow,
    role: Role,
) -> Ended {
    let reason = conv.close_reason().unwrap_or(CloseReason::RideEnded);
    if reason == CloseReason::Reassigned {
        // The previous driver: terminal, and they never see more of it.
        return closed(out, reason_for(role, reason)).await;
    }
    let within_window = conv.closed_at.is_some_and(|at| {
        Utc::now() - at.with_timezone(&Utc) < config.readonly_window
    });
    if within_window {
        let after = resume_from(join, conv);
        let backlog = match load_after(backend, &conv.id, after).await {
            Ok(backlog) => backlog,
            Err(_) => return close(out, CloseCode::TryAgainLater).await,
        };
        let joined = ServerFrame::Joined(Joined {
            conversation_id: conv.id.clone(),
            backlog,
            peer_read_seq: conv.peer_read_seq(role),
            writable: false,
            ping_interval_secs: config.ping_interval_secs,
        });
        if out.send(Outgoing::Frame(joined)).await.is_err() {
            return Ended::ClientGone;
        }
    }
    closed(out, CloseReason::RideEnded).await
}

struct Active<'a, B> {
    backend: &'a B,
    out: &'a mpsc::Sender<Outgoing>,
    live: broadcast::Receiver<Arc<HubEvent>>,
    /// The newest seq this socket has sent.
    hw: u32,
    typing: TypingThrottle,
    user_id: &'a str,
    session_id: &'a str,
    role: Role,
    conv: ConversationRow,
}

impl<B: ChatBackend> Active<'_, B> {
    /// Steps 3 and 4: the backlog (the subscription already exists), then
    /// `joined`.
    async fn open(
        &mut self,
        config: &SessionConfig,
        join: &Join,
    ) -> Result<(), Ended> {
        let after = resume_from(join, &self.conv);
        let backlog = match load_after(self.backend, &self.conv.id, after).await
        {
            Ok(backlog) => backlog,
            Err(_) => {
                return Err(close(self.out, CloseCode::TryAgainLater).await);
            }
        };
        self.hw = backlog.last().map_or(after, |m| m.seq);
        self.emit(ServerFrame::Joined(Joined {
            conversation_id: self.conv.id.clone(),
            backlog,
            peer_read_seq: self.conv.peer_read_seq(self.role),
            writable: true,
            ping_interval_secs: config.ping_interval_secs,
        }))
        .await
    }

    async fn serve<S, E>(
        &mut self,
        inbound: &mut S,
        shutdown: &mut (impl Future<Output = ()> + Unpin),
        expiry: &mut (impl Future<Output = ()> + Unpin),
    ) -> Ended
    where
        S: Stream<Item = Result<ClientFrame, E>> + Unpin + Send,
        E: Display,
    {
        loop {
            let step = tokio::select! {
                biased;
                _ = &mut *shutdown => return draining(self.out).await,
                _ = &mut *expiry => return close(self.out, CloseCode::Unauthenticated).await,
                frame = inbound.next() => match frame {
                    None => return Ended::ClientGone,
                    Some(Err(err)) => {
                        debug!(tag = "chat_session", error = %err, "Undecodable frame");
                        return close(self.out, CloseCode::Protocol).await;
                    }
                    Some(Ok(frame)) => self.on_frame(frame).await,
                },
                event = self.live.recv() => match event {
                    Ok(event) => self.on_event(&event).await,
                    Err(RecvError::Lagged(skipped)) => {
                        info!(
                            tag = "chat_lagged_resync",
                            conversation_id = %self.conv.id,
                            skipped,
                            "Session fell behind the hub; resyncing"
                        );
                        self.resync().await
                    }
                    // Cannot happen while this receiver lives (the sweep only drops
                    // channels with none), but if it does, reconnecting fixes it.
                    Err(RecvError::Closed) => {
                        warn!(
                            tag = "chat_backend_error",
                            what = "hub channel closed",
                            about = %self.conv.id,
                            "Chat backend failed; closing with 1013"
                        );
                        return close(self.out, CloseCode::TryAgainLater).await;
                    }
                },
            };
            if let Err(ended) = step {
                return ended;
            }
        }
    }

    async fn on_frame(&mut self, frame: ClientFrame) -> Result<(), Ended> {
        match frame {
            ClientFrame::Send(send) => self.on_send(send).await,
            ClientFrame::Typing => {
                if self.typing.allow(Instant::now()) {
                    // Ephemeral: a lost typing event is not worth a reconnect.
                    let _ = self
                        .backend
                        .publish(
                            &self.conv.id,
                            HubEvent::PeerTyping { role: self.role },
                        )
                        .await;
                }
                Ok(())
            }
            ClientFrame::Read(read) => {
                match self
                    .backend
                    .mark_read(&self.conv.id, self.role, read.up_to_seq)
                    .await
                {
                    Ok(Some(up_to_seq)) => {
                        let _ = self
                            .backend
                            .publish(
                                &self.conv.id,
                                HubEvent::PeerRead {
                                    role: self.role,
                                    up_to_seq,
                                },
                            )
                            .await;
                        Ok(())
                    }
                    Ok(None) => Ok(()),
                    Err(err) => {
                        let code =
                            backend_error("read receipt", &self.conv.id, &err);
                        Err(close(self.out, code).await)
                    }
                }
            }
            ClientFrame::Ping(ping) => {
                if let Err(err) = self
                    .backend
                    .presence_refresh(&self.conv.id, self.role, self.session_id)
                    .await
                {
                    warn!(tag = "chat_session", error = %err, "Presence refresh failed");
                }
                self.emit(ServerFrame::Pong(Pong { nonce: ping.nonce })).await
            }
            // A second join, or a frame kind from a newer client: ignored.
            ClientFrame::Join(_) | ClientFrame::Unknown => Ok(()),
        }
    }

    async fn on_send(&mut self, send: SendMsg) -> Result<(), Ended> {
        let id = send.client_msg_id;
        let refuse = |code, retry_after_ms| {
            ServerFrame::Error(ChatError {
                client_msg_id: Some(id),
                code,
                retry_after_ms,
            })
        };
        let message = match limits::normalize(self.role, &send) {
            Ok(message) => message,
            Err(code) => return self.emit(refuse(code, None)).await,
        };
        // The limiter is fail-open by policy; an error here is treated the
        // same way.
        if let Ok(Some(retry_after_ms)) =
            self.backend.admit_send(self.user_id).await
        {
            return self
                .emit(refuse(ErrorCode::RateLimited, Some(retry_after_ms)))
                .await;
        }
        match self
            .backend
            .send(&self.conv.id, self.user_id, self.role, &message)
            .await
        {
            Ok(SendOutcome::Sent(stored)) => {
                info!(
                    tag = "chat_send",
                    conversation_id = %self.conv.id,
                    ride_id = %self.conv.ride_id,
                    seq = stored.seq,
                    "Chat message stored"
                );
                self.emit(ServerFrame::Ack(Ack {
                    client_msg_id: id,
                    seq: stored.seq,
                    created_at: stored.created_at,
                }))
                .await?;
                // Committed; now every replica may hear of it. The sender's
                // own copy arrives back through the hub like everyone else's.
                let _ = self
                    .backend
                    .publish(&self.conv.id, HubEvent::Message(stored.clone()))
                    .await;
                self.backend.notify_if_offline(&self.conv, &stored).await;
                Ok(())
            }
            // Acknowledged again, never re-broadcast.
            Ok(SendOutcome::Duplicate(ack)) => {
                self.emit(ServerFrame::Ack(ack)).await
            }
            Ok(SendOutcome::Closed) => {
                self.emit(refuse(ErrorCode::Closed, None)).await?;
                // The conversation closed under us: deliver what is left and
                // tell the client why.
                self.resync().await
            }
            Err(err) => {
                let code = backend_error("send", &self.conv.id, &err);
                Err(close(self.out, code).await)
            }
        }
    }

    async fn on_event(&mut self, event: &HubEvent) -> Result<(), Ended> {
        match event {
            HubEvent::Message(message) => self.on_message(message).await,
            HubEvent::PeerTyping { role } if *role != self.role => {
                self.emit(ServerFrame::PeerTyping(PeerTyping { role: *role }))
                    .await
            }
            HubEvent::PeerRead { role, up_to_seq } if *role != self.role => {
                self.emit(ServerFrame::PeerRead(PeerRead {
                    role: *role,
                    up_to_seq: *up_to_seq,
                }))
                .await
            }
            // Our own typing or read state, echoed back: nothing to tell.
            HubEvent::PeerTyping { .. } | HubEvent::PeerRead { .. } => Ok(()),
            // Messages committed before the close may still be in flight.
            HubEvent::Closed { .. } | HubEvent::Resync => self.resync().await,
        }
    }

    async fn on_message(&mut self, message: &ChatMessage) -> Result<(), Ended> {
        if message.seq <= self.hw {
            // Already sent, from the backlog or a resync.
            Ok(())
        } else if message.seq == self.hw + 1 {
            self.hw = message.seq;
            self.emit(ServerFrame::Message(message.clone())).await?;
            // Commit (the server clock's created_at) to handing the frame to
            // this socket: what the delivery-latency alert watches.
            info!(
                tag = "chat_delivery",
                conversation_id = %self.conv.id,
                seq = message.seq,
                to = ?self.role,
                latency_ms = Utc::now().timestamp_millis() - message.created_at,
                "Chat message delivered"
            );
            Ok(())
        } else {
            // Events can arrive out of seq order (two senders publish in a
            // different order than they committed); fill the gap from the
            // database, which already has everything up to this seq.
            self.resync().await
        }
    }

    /// Sends everything after `hw` from the database, then ends the session
    /// if the conversation has closed.
    async fn resync(&mut self) -> Result<(), Ended> {
        let missing =
            match load_after(self.backend, &self.conv.id, self.hw).await {
                Ok(missing) => missing,
                Err(_) => {
                    return Err(close(self.out, CloseCode::TryAgainLater).await);
                }
            };
        for message in missing {
            self.hw = message.seq;
            self.emit(ServerFrame::Message(message)).await?;
        }
        match self.backend.conversation(&self.conv.id).await {
            Ok(Some(conv)) if !conv.is_open() => {
                let reason =
                    conv.close_reason().unwrap_or(CloseReason::RideEnded);
                Err(closed(self.out, reason_for(self.role, reason)).await)
            }
            Ok(_) => Ok(()),
            Err(err) => {
                let code = backend_error("resync", &self.conv.id, &err);
                Err(close(self.out, code).await)
            }
        }
    }

    async fn emit(&self, frame: ServerFrame) -> Result<(), Ended> {
        self.out
            .send(Outgoing::Frame(frame))
            .await
            .map_err(|_| Ended::ClientGone)
    }
}

/// Where the backlog starts: the client's `last_seq`, unless it was keeping
/// a different conversation, in which case it gets all of this one.
fn resume_from(join: &Join, conv: &ConversationRow) -> u32 {
    if join.conversation_id.as_deref() == Some(conv.id.as_str()) {
        join.last_seq
    } else {
        0
    }
}

async fn load_after<B: ChatBackend>(
    backend: &B,
    conversation_id: &str,
    after: u32,
) -> Result<Vec<ChatMessage>, ()> {
    let mut all = Vec::new();
    let mut after = after;
    loop {
        let page = backend
            .messages_after(conversation_id, after, PAGE)
            .await
            .map_err(|err| {
            backend_error("message read", conversation_id, &err);
        })?;
        let full = page.len() == PAGE as usize;
        if let Some(last) = page.last() {
            after = last.seq;
        }
        all.extend(page);
        if !full {
            return Ok(all);
        }
    }
}

/// Logs a backend failure that ends a session, and returns the close code it
/// ends with: 1013, so the client reconnects with backoff (and resends what
/// its outbox still holds). `about` is a ride or conversation id, never a body.
fn backend_error(
    what: &'static str,
    about: &str,
    err: &redis_store::r_types::AppError,
) -> CloseCode {
    warn!(
        tag = "chat_backend_error",
        what,
        about,
        error = %err,
        "Chat backend failed; closing with 1013"
    );
    CloseCode::TryAgainLater
}

/// `reassigned` is terminal only for the driver who lost the ride. The rider
/// is told to reconnect, and their next join finds the new conversation.
fn reason_for(role: Role, reason: CloseReason) -> CloseReason {
    match (role, reason) {
        (Role::Rider, CloseReason::Reassigned) => CloseReason::Reconnect,
        (_, reason) => reason,
    }
}

/// A `closed` frame, then a normal close.
async fn closed(out: &mpsc::Sender<Outgoing>, reason: CloseReason) -> Ended {
    if out
        .send(Outgoing::Frame(ServerFrame::Closed(Closed { reason })))
        .await
        .is_err()
    {
        return Ended::ClientGone;
    }
    close(out, CloseCode::Normal).await
}

async fn draining(out: &mpsc::Sender<Outgoing>) -> Ended {
    let _ = out
        .send(Outgoing::Frame(ServerFrame::Closed(Closed {
            reason: CloseReason::Reconnect,
        })))
        .await;
    close(out, CloseCode::ServiceRestart).await
}

async fn close(out: &mpsc::Sender<Outgoing>, code: CloseCode) -> Ended {
    let _ = out.send(Outgoing::Close(code)).await;
    Ended::Closed(code)
}

#[cfg(test)]
mod tests;
