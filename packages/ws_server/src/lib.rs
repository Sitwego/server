//! Generic WebSocket plumbing for axum handlers.
//!
//! Knows nothing about any feature that uses it. It gives a handler:
//!
//! - **JSON text frames in and out.** [`serve`] turns an upgraded socket into
//!   a stream of decoded inbound frames and a channel for outbound ones. A
//!   binary frame or undecodable text arrives as a [`FrameError`]; what to do
//!   about it is the handler's decision.
//! - **A heartbeat.** The server pings every [`Limits::ping_every`] and closes
//!   the socket if no pong arrives within [`Limits::pong_timeout`]. Clients
//!   answer pings automatically (OkHttp, browsers), so a silent socket is a
//!   dead one.
//! - **Size limits**, applied at upgrade time by [`Limits::apply`].
//! - **Draining.** [`Drain`] tracks live sockets so a server can tell every
//!   handler to wrap up (`Drain::signal`) and wait, bounded, for them to
//!   finish before it exits. axum's own graceful shutdown does not wait for
//!   upgraded connections.
//!
//! Close codes are plain `u16`s; [`close_code`] names the standard ones.

mod drain;
mod socket;

pub use axum::extract::ws::{WebSocket, WebSocketUpgrade};
pub use drain::{Drain, DrainGuard};
pub use socket::{FrameError, Inbound, Limits, Outgoing, serve};

/// Standard WebSocket close codes (RFC 6455 §7.4.1, plus the IANA
/// registrations). Applications use `4000..=4999`.
pub mod close_code {
    pub const NORMAL: u16 = 1000;
    pub const GOING_AWAY: u16 = 1001;
    pub const PROTOCOL_ERROR: u16 = 1002;
    pub const UNSUPPORTED_DATA: u16 = 1003;
    pub const POLICY_VIOLATION: u16 = 1008;
    pub const MESSAGE_TOO_BIG: u16 = 1009;
    pub const INTERNAL_ERROR: u16 = 1011;
    pub const SERVICE_RESTART: u16 = 1012;
    pub const TRY_AGAIN_LATER: u16 = 1013;

    /// Whether `code` is in the range reserved for applications.
    pub fn is_application(code: u16) -> bool {
        (4000..=4999).contains(&code)
    }
}
