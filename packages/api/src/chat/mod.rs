//! In-ride chat between a rider and their assigned driver.
//!
//! Plan: `docs/ride-chat/PLAN.md`. Wire contract: `docs/ride-chat/PROTOCOL.md`.
//!
//! The shape, in one paragraph: a **conversation** is one ride assignment
//! (ride + driver). Messages are numbered by a server-assigned `seq` that is
//! gapless per conversation, and a send is idempotent on the sender's
//! `client_msg_id`. Postgres is the source of truth; an event is published to
//! the Redis hub only after its transaction commits, and every replica reads
//! every event. Clients talk to it over one WebSocket per ride, carrying JSON
//! text frames (the client library cannot receive binary frames).

pub mod availability;
pub mod backend;
pub mod frames;
pub mod http;
pub mod hub;
pub mod lifecycle;
pub mod limits;
pub mod presence;
pub mod push;
pub mod quick_replies;
pub mod session;
pub mod ws;
