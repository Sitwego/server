use std::fmt;
use std::future::Future;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use futures::channel::mpsc as fmpsc;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::debug;

use crate::close_code;

/// Per-socket limits and timings.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Largest message (and frame) accepted from the client, in bytes.
    pub max_message_size: usize,
    /// How often the server pings.
    pub ping_every: Duration,
    /// How long after a ping the client has to pong before the socket is
    /// considered dead and closed.
    pub pong_timeout: Duration,
    /// Decoded inbound frames waiting for the handler. A client that gets
    /// this far ahead of its handler is closed (1008) rather than buffered
    /// without bound.
    pub inbound_buffer: usize,
    /// Outbound frames waiting for the socket.
    pub outbound_buffer: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_message_size: 16 * 1024,
            ping_every: Duration::from_secs(20),
            pong_timeout: Duration::from_secs(10),
            inbound_buffer: 256,
            outbound_buffer: 256,
        }
    }
}

impl Limits {
    /// Applies the size limits to an upgrade, before `on_upgrade`.
    pub fn apply(&self, upgrade: WebSocketUpgrade) -> WebSocketUpgrade {
        upgrade
            .max_message_size(self.max_message_size)
            .max_frame_size(self.max_message_size)
    }
}

/// An inbound frame that could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// A binary frame: this server speaks JSON text only.
    Binary,
    /// Text that is not valid JSON for the expected type. The message says
    /// where it failed, never what the text was.
    Decode(String),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Binary => write!(f, "binary frame"),
            FrameError::Decode(err) => write!(f, "undecodable frame: {err}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// What a handler sends to its socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing<T> {
    /// Encoded as one JSON text frame.
    Frame(T),
    /// Sends a close frame and ends the socket. Anything queued after it is
    /// dropped.
    Close(u16, String),
}

/// Decoded inbound frames, in arrival order. Ends when the client closes or
/// the socket fails.
pub type Inbound<In> = fmpsc::Receiver<Result<In, FrameError>>;

/// Runs `handler` on an upgraded socket until both are done.
///
/// The handler reads decoded frames from its [`Inbound`] stream and writes
/// [`Outgoing`] items to its sender. When the handler returns (dropping the
/// sender), the socket is closed with 1000 unless the handler already closed
/// it. When the client goes away, the inbound stream ends.
pub async fn serve<In, Out, H, Fut>(
    socket: WebSocket,
    limits: Limits,
    handler: H,
) where
    In: DeserializeOwned + Send + 'static,
    Out: Serialize + Send + 'static,
    H: FnOnce(Inbound<In>, mpsc::Sender<Outgoing<Out>>) -> Fut,
    Fut: Future<Output = ()> + Send,
{
    let (in_tx, in_rx) = fmpsc::channel(limits.inbound_buffer);
    let (out_tx, out_rx) = mpsc::channel(limits.outbound_buffer);
    tokio::join!(
        handler(in_rx, out_tx),
        drive(socket, &limits, in_tx, out_rx)
    );
}

async fn drive<In, Out>(
    mut socket: WebSocket,
    limits: &Limits,
    mut inbound: fmpsc::Sender<Result<In, FrameError>>,
    mut outbound: mpsc::Receiver<Outgoing<Out>>,
) where
    In: DeserializeOwned,
    Out: Serialize,
{
    let mut ping = tokio::time::interval_at(
        Instant::now() + limits.ping_every,
        limits.ping_every,
    );
    // When the oldest unanswered ping was sent.
    let mut unanswered_since: Option<Instant> = None;

    loop {
        let pong_overdue = async {
            match unanswered_since {
                Some(sent) => {
                    tokio::time::sleep_until(sent + limits.pong_timeout).await
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            out = outbound.recv() => match out {
                Some(Outgoing::Frame(frame)) => {
                    let text = match serde_json::to_string(&frame) {
                        Ok(text) => text,
                        Err(err) => {
                            debug!(tag = "ws_server", error = %err, "Unencodable frame dropped");
                            continue;
                        }
                    };
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                Some(Outgoing::Close(code, reason)) => return close(socket, code, reason).await,
                None => return close(socket, close_code::NORMAL, String::new()).await,
            },
            message = socket.recv() => {
                let decoded = match message {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    Some(Ok(Message::Pong(_))) => {
                        unanswered_since = None;
                        continue;
                    }
                    // Answered by the protocol layer.
                    Some(Ok(Message::Ping(_))) => continue,
                    Some(Ok(Message::Binary(_))) => Err(FrameError::Binary),
                    Some(Ok(Message::Text(text))) => serde_json::from_str::<In>(text.as_str())
                        .map_err(|e| FrameError::Decode(e.to_string())),
                };
                match inbound.try_send(decoded) {
                    Ok(()) => {}
                    Err(err) if err.is_full() => {
                        debug!(tag = "ws_server", "Client outran its handler; closing");
                        return close(socket, close_code::POLICY_VIOLATION, "too many frames".into()).await;
                    }
                    // The handler stopped reading; it is finishing up and
                    // will close the socket through `outbound`.
                    Err(_) => {}
                }
            },
            _ = ping.tick() => {
                unanswered_since.get_or_insert_with(Instant::now);
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            },
            _ = pong_overdue => {
                debug!(tag = "ws_server", "No pong in time; closing");
                return close(socket, close_code::GOING_AWAY, "no pong".into()).await;
            },
        }
    }
}

async fn close(mut socket: WebSocket, code: u16, reason: String) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}
