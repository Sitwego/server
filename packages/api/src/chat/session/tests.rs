//! The session against an in-memory backend. Publishing loops events back
//! through the fake's own routes, the way the real hub delivers to the
//! publisher's replica too.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use redis_store::r_types::AppError;
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

use super::*;
use crate::chat::frames::{Kind, Read, SendMsg};
use crate::queries::ride_chat::NewMessage;

const RIDER: &str = "rider-1";
const DRIVER: &str = "driver-1";
const RIDE: &str = "ride-1";
const CONV: &str = "conv-1";

type Hook = Box<dyn FnOnce(&Fake) + Send>;

#[derive(Default)]
struct Fake {
    convs: Mutex<Vec<ConversationRow>>,
    messages: Mutex<Vec<ChatMessage>>,
    published: Mutex<Vec<HubEvent>>,
    routes: Mutex<HashMap<String, broadcast::Sender<Arc<HubEvent>>>>,
    presence: Mutex<HashMap<Role, Vec<String>>>,
    rate_limited: Mutex<Option<u32>>,
    /// The seq of every message `notify_if_offline` was asked about.
    pushed: Mutex<Vec<u32>>,
    /// Runs once, inside the first `messages_after`: something that happens
    /// while the session is reading its backlog.
    during_backlog: Mutex<Option<Hook>>,
}

fn conversation(id: &str, driver: &str) -> ConversationRow {
    ConversationRow {
        id: id.into(),
        ride_id: RIDE.into(),
        driver_id: driver.into(),
        rider_id: RIDER.into(),
        last_seq: 0,
        rider_read_seq: 0,
        driver_read_seq: 0,
        opened_at: Utc::now().fixed_offset(),
        closed_at: None,
        close_reason: None,
    }
}

impl Fake {
    fn with_open_conversation() -> Arc<Self> {
        let fake = Fake::default();
        fake.convs.lock().unwrap().push(conversation(CONV, DRIVER));
        Arc::new(fake)
    }

    /// Stores a message from the driver directly, as if another session sent
    /// it. Does not publish.
    fn store(&self, body: &str) -> ChatMessage {
        let mut messages = self.messages.lock().unwrap();
        let seq = messages.iter().filter(|m| m.conversation_id == CONV).count()
            as u32
            + 1;
        let message = ChatMessage {
            conversation_id: CONV.into(),
            seq,
            client_msg_id: Uuid::new_v4(),
            sender_role: Role::Driver,
            kind: Kind::Text,
            body: body.into(),
            quick_reply_code: None,
            created_at: seq as i64,
        };
        messages.push(message.clone());
        message
    }

    fn deliver(&self, conversation_id: &str, event: HubEvent) {
        if let Some(tx) = self.routes.lock().unwrap().get(conversation_id) {
            let _ = tx.send(Arc::new(event));
        }
    }

    fn close(&self, reason: &str) {
        let mut convs = self.convs.lock().unwrap();
        let conv = convs.iter_mut().find(|c| c.id == CONV).unwrap();
        conv.closed_at = Some(Utc::now().fixed_offset());
        conv.close_reason = Some(reason.into());
    }

    fn published_messages(&self) -> usize {
        self.published
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, HubEvent::Message(_)))
            .count()
    }
}

impl ChatBackend for Fake {
    async fn current_for_ride(
        &self,
        ride_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        let convs = self.convs.lock().unwrap();
        Ok(convs
            .iter()
            .filter(|c| c.ride_id == ride_id)
            .max_by_key(|c| (c.closed_at.is_none(), c.opened_at))
            .cloned())
    }

    async fn latest_for_participant(
        &self,
        ride_id: &str,
        user_id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        let convs = self.convs.lock().unwrap();
        Ok(convs
            .iter()
            .rev()
            .find(|c| c.ride_id == ride_id && c.role_of(user_id).is_some())
            .cloned())
    }

    async fn conversation(
        &self,
        id: &str,
    ) -> Result<Option<ConversationRow>, AppError> {
        Ok(self.convs.lock().unwrap().iter().find(|c| c.id == id).cloned())
    }

    async fn messages_after(
        &self,
        id: &str,
        after: u32,
        limit: u32,
    ) -> Result<Vec<ChatMessage>, AppError> {
        let hook = self.during_backlog.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(self);
        }
        let messages = self.messages.lock().unwrap();
        let mut found: Vec<_> = messages
            .iter()
            .filter(|m| m.conversation_id == id && m.seq > after)
            .cloned()
            .collect();
        found.sort_by_key(|m| m.seq);
        found.truncate(limit as usize);
        Ok(found)
    }

    async fn send(
        &self,
        id: &str,
        _sender_id: &str,
        role: Role,
        message: &NewMessage,
    ) -> Result<SendOutcome, AppError> {
        if !self.convs.lock().unwrap().iter().any(|c| c.id == id && c.is_open())
        {
            return Ok(SendOutcome::Closed);
        }
        let mut messages = self.messages.lock().unwrap();
        if let Some(m) =
            messages.iter().find(|m| m.client_msg_id == message.client_msg_id)
        {
            return Ok(SendOutcome::Duplicate(Ack {
                client_msg_id: m.client_msg_id,
                seq: m.seq,
                created_at: m.created_at,
            }));
        }
        let seq = messages.iter().filter(|m| m.conversation_id == id).count()
            as u32
            + 1;
        let stored = ChatMessage {
            conversation_id: id.into(),
            seq,
            client_msg_id: message.client_msg_id,
            sender_role: role,
            kind: message.kind,
            body: message.body.clone(),
            quick_reply_code: message.quick_reply_code.clone(),
            created_at: seq as i64,
        };
        messages.push(stored.clone());
        Ok(SendOutcome::Sent(stored))
    }

    async fn mark_read(
        &self,
        _id: &str,
        _role: Role,
        up_to: u32,
    ) -> Result<Option<u32>, AppError> {
        Ok(Some(up_to))
    }

    async fn publish(&self, id: &str, event: HubEvent) -> Result<(), AppError> {
        self.published.lock().unwrap().push(event.clone());
        self.deliver(id, event);
        Ok(())
    }

    fn subscribe(&self, id: &str) -> broadcast::Receiver<Arc<HubEvent>> {
        self.routes
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert_with(|| broadcast::channel(4).0)
            .subscribe()
    }

    async fn presence_join(
        &self,
        _id: &str,
        role: Role,
    ) -> Result<Option<String>, AppError> {
        let mut presence = self.presence.lock().unwrap();
        let sessions = presence.entry(role).or_default();
        if sessions.len() >= 3 {
            return Ok(None);
        }
        let id = Uuid::new_v4().to_string();
        sessions.push(id.clone());
        Ok(Some(id))
    }

    async fn presence_refresh(
        &self,
        _id: &str,
        _role: Role,
        _session: &str,
    ) -> Result<(), AppError> {
        Ok(())
    }

    async fn presence_leave(
        &self,
        _id: &str,
        role: Role,
        session: &str,
    ) -> Result<(), AppError> {
        if let Some(sessions) = self.presence.lock().unwrap().get_mut(&role) {
            sessions.retain(|s| s != session);
        }
        Ok(())
    }

    async fn admit_send(&self, _sender: &str) -> Result<Option<u32>, AppError> {
        Ok(*self.rate_limited.lock().unwrap())
    }

    async fn notify_if_offline(
        &self,
        _conv: &ConversationRow,
        message: &ChatMessage,
    ) {
        self.pushed.lock().unwrap().push(message.seq);
    }
}

/// A running session and the two ends a client would hold.
struct Client {
    to_server: UnboundedSender<Result<ClientFrame, String>>,
    from_server: mpsc::Receiver<Outgoing>,
    stop: Option<oneshot::Sender<()>>,
    done: tokio::task::JoinHandle<Ended>,
}

fn connect(fake: &Arc<Fake>, user: &str) -> Client {
    connect_with(fake, user, Utc::now() + chrono::Duration::days(90))
}

fn connect_with(
    fake: &Arc<Fake>,
    user: &str,
    token_expires_at: DateTime<Utc>,
) -> Client {
    let (to_server, inbound) = unbounded();
    let (out, from_server) = mpsc::channel(256);
    let (stop, stopped) = oneshot::channel::<()>();
    let fake = fake.clone();
    let caller = Caller {
        user_id: user.into(),
        token_expires_at,
    };
    let config = SessionConfig {
        join_timeout: Duration::from_millis(200),
        ..SessionConfig::default()
    };
    let done = tokio::spawn(async move {
        run(&*fake, &config, &caller, inbound, &out, async {
            let _ = stopped.await;
        })
        .await
    });
    Client {
        to_server,
        from_server,
        stop: Some(stop),
        done,
    }
}

impl Client {
    fn send(&self, frame: ClientFrame) {
        self.to_server.unbounded_send(Ok(frame)).unwrap();
    }

    fn join(&self, conversation_id: Option<&str>, last_seq: u32) {
        self.send(ClientFrame::Join(Join {
            ride_id: RIDE.into(),
            conversation_id: conversation_id.map(str::to_string),
            last_seq,
        }));
    }

    async fn next(&mut self) -> Outgoing {
        tokio::time::timeout(Duration::from_secs(1), self.from_server.recv())
            .await
            .expect("an item within 1s")
            .expect("session still running")
    }

    async fn frame(&mut self) -> ServerFrame {
        match self.next().await {
            Outgoing::Frame(frame) => frame,
            other => panic!("expected a frame, got {other:?}"),
        }
    }

    async fn joined(&mut self) -> Joined {
        match self.frame().await {
            ServerFrame::Joined(joined) => joined,
            other => panic!("expected joined, got {other:?}"),
        }
    }

    async fn message(&mut self) -> ChatMessage {
        match self.frame().await {
            ServerFrame::Message(m) => m,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    async fn ended(self) -> Ended {
        tokio::time::timeout(Duration::from_secs(1), self.done)
            .await
            .expect("session ends within 1s")
            .unwrap()
    }

    /// Nothing more arrives for a moment.
    async fn quiet(&mut self) {
        let next = tokio::time::timeout(
            Duration::from_millis(100),
            self.from_server.recv(),
        )
        .await;
        assert!(next.is_err(), "unexpected {next:?}");
    }
}

fn text(body: &str) -> SendMsg {
    SendMsg {
        client_msg_id: Uuid::new_v4(),
        kind: Kind::Text,
        body: body.into(),
        quick_reply_code: None,
    }
}

// --- joining ---------------------------------------------------------------

#[tokio::test]
async fn the_first_frame_must_be_join() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.send(ClientFrame::Typing);
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Protocol));
    assert_eq!(c.ended().await, Ended::Closed(CloseCode::Protocol));
}

#[tokio::test]
async fn a_socket_that_never_joins_is_closed() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Protocol));
}

#[tokio::test]
async fn an_undecodable_first_frame_is_a_protocol_error() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.to_server.unbounded_send(Err("not json".into())).unwrap();
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Protocol));
}

#[tokio::test]
async fn a_stranger_is_forbidden() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, "someone-else");
    c.join(None, 0);
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Forbidden));
}

#[tokio::test]
async fn joining_before_the_conversation_exists_is_retried_later() {
    let fake = Arc::new(Fake::default());
    let mut c = connect(&fake, RIDER);
    c.join(None, 0);
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::TryAgainLater));
}

#[tokio::test]
async fn join_sends_only_what_the_client_has_not_seen() {
    let fake = Fake::with_open_conversation();
    for i in 1..=5 {
        fake.store(&format!("m{i}"));
    }
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 3);
    let joined = c.joined().await;
    assert_eq!(joined.conversation_id, CONV);
    let seqs: Vec<u32> = joined.backlog.iter().map(|m| m.seq).collect();
    assert_eq!(seqs, vec![4, 5]);
    assert!(joined.writable);
    assert_eq!(joined.ping_interval_secs, PING_INTERVAL_SECS);
}

#[tokio::test]
async fn a_client_holding_another_conversation_gets_all_of_this_one() {
    let fake = Fake::with_open_conversation();
    for i in 1..=3 {
        fake.store(&format!("m{i}"));
    }
    let mut c = connect(&fake, RIDER);
    c.join(Some("an-old-conversation"), 99);
    assert_eq!(c.joined().await.backlog.len(), 3);
}

#[tokio::test]
async fn a_message_committed_while_joining_is_delivered_exactly_once() {
    let fake = Fake::with_open_conversation();
    fake.store("before");
    // While the session reads its backlog (already subscribed), another
    // session commits and publishes a message.
    *fake.during_backlog.lock().unwrap() = Some(Box::new(|fake: &Fake| {
        let m = fake.store("during");
        fake.deliver(CONV, HubEvent::Message(m));
    }));

    let mut c = connect(&fake, RIDER);
    c.join(None, 0);
    let seqs: Vec<u32> =
        c.joined().await.backlog.iter().map(|m| m.seq).collect();
    assert_eq!(seqs, vec![1, 2], "the backlog already has it");
    c.quiet().await;
}

#[tokio::test]
async fn a_user_at_the_session_cap_is_told_to_retry() {
    let fake = Fake::with_open_conversation();
    let mut open = Vec::new();
    for _ in 0..3 {
        let mut c = connect(&fake, RIDER);
        c.join(Some(CONV), 0);
        c.joined().await;
        open.push(c);
    }
    let mut fourth = connect(&fake, RIDER);
    fourth.join(Some(CONV), 0);
    assert_eq!(
        fourth.next().await,
        Outgoing::Close(CloseCode::TryAgainLater)
    );
}

// --- closed conversations --------------------------------------------------

#[tokio::test]
async fn a_recently_ended_ride_is_readable_but_not_writable() {
    let fake = Fake::with_open_conversation();
    fake.store("last words");
    fake.close("ride_ended");

    let mut c = connect(&fake, RIDER);
    c.join(None, 0);
    let joined = c.joined().await;
    assert!(!joined.writable);
    assert_eq!(joined.backlog.len(), 1);
    assert_eq!(
        c.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::RideEnded
        })
    );
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Normal));
}

#[tokio::test]
async fn past_the_read_only_window_only_the_end_is_reported() {
    let fake = Fake::with_open_conversation();
    fake.store("old");
    fake.close("ride_ended");
    fake.convs.lock().unwrap()[0].closed_at =
        Some((Utc::now() - chrono::Duration::hours(25)).fixed_offset());

    let mut c = connect(&fake, RIDER);
    c.join(None, 0);
    assert_eq!(
        c.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::RideEnded
        })
    );
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Normal));
}

#[tokio::test]
async fn a_reassigned_driver_cannot_rejoin() {
    let fake = Fake::with_open_conversation();
    fake.close("reassigned");
    fake.convs.lock().unwrap().push(conversation("conv-2", "driver-2"));

    let mut old = connect(&fake, DRIVER);
    old.join(Some(CONV), 0);
    assert_eq!(
        old.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::Reassigned
        })
    );
    assert_eq!(old.next().await, Outgoing::Close(CloseCode::Normal));

    // The rider lands in the new driver's conversation, from scratch.
    let mut rider = connect(&fake, RIDER);
    rider.join(Some(CONV), 7);
    assert_eq!(rider.joined().await.conversation_id, "conv-2");
}

// --- sending ---------------------------------------------------------------

#[tokio::test]
async fn a_send_is_acked_published_once_and_echoed_once() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let msg = text("Niko gate");
    c.send(ClientFrame::Send(msg.clone()));
    assert_eq!(
        c.frame().await,
        ServerFrame::Ack(Ack {
            client_msg_id: msg.client_msg_id,
            seq: 1,
            created_at: 1
        })
    );
    let echo = c.message().await;
    assert_eq!((echo.seq, echo.body.as_str()), (1, "Niko gate"));
    assert_eq!(fake.published_messages(), 1);
    c.quiet().await;
}

#[tokio::test]
async fn a_resent_message_is_acked_again_but_never_rebroadcast() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let msg = text("once");
    c.send(ClientFrame::Send(msg.clone()));
    let first = c.frame().await;
    c.message().await;
    c.send(ClientFrame::Send(msg));
    assert_eq!(c.frame().await, first, "the same ack");
    assert_eq!(fake.published_messages(), 1);
    c.quiet().await;
}

#[tokio::test]
async fn bad_sends_get_an_error_and_the_socket_stays_open() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, DRIVER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let long = text(&"a".repeat(501));
    c.send(ClientFrame::Send(long.clone()));
    assert_eq!(
        c.frame().await,
        ServerFrame::Error(ChatError {
            client_msg_id: Some(long.client_msg_id),
            code: ErrorCode::TooLong,
            retry_after_ms: None,
        })
    );

    let wrong_code = SendMsg {
        client_msg_id: Uuid::new_v4(),
        kind: Kind::QuickReply,
        body: String::new(),
        quick_reply_code: Some("RIDER_COMING_OUT".into()),
    };
    c.send(ClientFrame::Send(wrong_code.clone()));
    assert_eq!(
        c.frame().await,
        ServerFrame::Error(ChatError {
            client_msg_id: Some(wrong_code.client_msg_id),
            code: ErrorCode::InvalidQuickReply,
            retry_after_ms: None,
        })
    );

    *fake.rate_limited.lock().unwrap() = Some(1_500);
    let limited = text("too fast");
    c.send(ClientFrame::Send(limited.clone()));
    assert_eq!(
        c.frame().await,
        ServerFrame::Error(ChatError {
            client_msg_id: Some(limited.client_msg_id),
            code: ErrorCode::RateLimited,
            retry_after_ms: Some(1_500),
        })
    );
    assert_eq!(fake.published_messages(), 0);

    c.send(ClientFrame::Ping(crate::chat::frames::Ping { nonce: 9 }));
    assert_eq!(c.frame().await, ServerFrame::Pong(Pong { nonce: 9 }));
}

#[tokio::test]
async fn a_send_after_the_ride_ended_is_refused_and_the_session_ends() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;
    fake.close("ride_ended");

    let late = text("late");
    c.send(ClientFrame::Send(late.clone()));
    assert_eq!(
        c.frame().await,
        ServerFrame::Error(ChatError {
            client_msg_id: Some(late.client_msg_id),
            code: ErrorCode::Closed,
            retry_after_ms: None,
        })
    );
    assert_eq!(
        c.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::RideEnded
        })
    );
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Normal));
}

// --- live events -----------------------------------------------------------

#[tokio::test]
async fn messages_from_the_peer_arrive_and_out_of_order_ones_are_filled_in() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let one = fake.store("one");
    fake.deliver(CONV, HubEvent::Message(one));
    assert_eq!(c.message().await.seq, 1);

    // 2 and 3 committed, but 3's event arrives first.
    let two = fake.store("two");
    let three = fake.store("three");
    fake.deliver(CONV, HubEvent::Message(three));
    assert_eq!(c.message().await.seq, 2, "filled in from the database");
    assert_eq!(c.message().await.seq, 3);
    fake.deliver(CONV, HubEvent::Message(two));
    c.quiet().await;
}

#[tokio::test]
async fn a_lagging_session_catches_up_from_the_database() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;
    // The fake's channels hold 4 events. The test runtime is single-threaded
    // and this loop never yields, so the session cannot read in between: its
    // subscription overflows and it must catch up from the database.
    for i in 0..50 {
        let m = fake.store(&format!("m{i}"));
        fake.deliver(CONV, HubEvent::Message(m));
    }
    let mut seqs = Vec::new();
    while seqs.len() < 50 {
        seqs.push(c.message().await.seq);
    }
    assert_eq!(seqs, (1..=50).collect::<Vec<_>>());
    c.quiet().await;
}

#[tokio::test]
async fn typing_and_read_receipts_reach_only_the_peer() {
    let fake = Fake::with_open_conversation();
    let mut rider = connect(&fake, RIDER);
    rider.join(Some(CONV), 0);
    rider.joined().await;
    let mut driver = connect(&fake, DRIVER);
    driver.join(Some(CONV), 0);
    driver.joined().await;

    rider.send(ClientFrame::Typing);
    assert_eq!(
        driver.frame().await,
        ServerFrame::PeerTyping(PeerTyping { role: Role::Rider })
    );
    rider.send(ClientFrame::Typing); // throttled
    rider.send(ClientFrame::Read(Read { up_to_seq: 4 }));
    assert_eq!(
        driver.frame().await,
        ServerFrame::PeerRead(PeerRead {
            role: Role::Rider,
            up_to_seq: 4
        })
    );
    rider.quiet().await;
    driver.quiet().await;
}

#[tokio::test]
async fn the_ride_ending_closes_live_sessions() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, DRIVER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let last = fake.store("see you");
    fake.close("ride_ended");
    // The close event can overtake the last message's event.
    fake.deliver(
        CONV,
        HubEvent::Closed {
            reason: CloseReason::RideEnded,
        },
    );
    assert_eq!(c.message().await, last);
    assert_eq!(
        c.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::RideEnded
        })
    );
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Normal));
    assert_eq!(c.ended().await, Ended::Closed(CloseCode::Normal));
}

#[tokio::test]
async fn a_reassignment_ends_the_old_driver_and_sends_the_rider_back() {
    let fake = Fake::with_open_conversation();
    let mut rider = connect(&fake, RIDER);
    rider.join(Some(CONV), 0);
    rider.joined().await;
    let mut driver = connect(&fake, DRIVER);
    driver.join(Some(CONV), 0);
    driver.joined().await;

    fake.close("reassigned");
    fake.deliver(
        CONV,
        HubEvent::Closed {
            reason: CloseReason::Reassigned,
        },
    );
    assert_eq!(
        driver.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::Reassigned
        })
    );
    assert_eq!(
        rider.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::Reconnect
        })
    );
}

// --- ending ----------------------------------------------------------------

#[tokio::test]
async fn draining_tells_the_client_to_reconnect() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;
    let _ = c.stop.take().unwrap().send(());
    assert_eq!(
        c.frame().await,
        ServerFrame::Closed(Closed {
            reason: CloseReason::Reconnect
        })
    );
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::ServiceRestart));
    assert!(
        fake.presence.lock().unwrap()[&Role::Rider].is_empty(),
        "left presence"
    );
}

#[tokio::test]
async fn the_session_ends_when_the_token_expires() {
    let fake = Fake::with_open_conversation();
    let mut c = connect_with(
        &fake,
        RIDER,
        Utc::now() + chrono::Duration::milliseconds(300),
    );
    c.join(Some(CONV), 0);
    c.joined().await;
    assert_eq!(c.next().await, Outgoing::Close(CloseCode::Unauthenticated));
}

#[tokio::test]
async fn a_client_that_goes_away_leaves_presence() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, DRIVER);
    c.join(Some(CONV), 0);
    c.joined().await;
    assert_eq!(fake.presence.lock().unwrap()[&Role::Driver].len(), 1);
    let Client {
        to_server, done, ..
    } = c;
    drop(to_server);
    let ended = tokio::time::timeout(Duration::from_secs(1), done)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended, Ended::ClientGone);
    assert!(fake.presence.lock().unwrap()[&Role::Driver].is_empty());
}

#[tokio::test]
async fn only_a_newly_stored_message_is_considered_for_push() {
    let fake = Fake::with_open_conversation();
    let mut c = connect(&fake, RIDER);
    c.join(Some(CONV), 0);
    c.joined().await;

    let msg = text("are you close?");
    c.send(ClientFrame::Send(msg.clone()));
    c.frame().await; // ack
    c.message().await; // echo
    c.send(ClientFrame::Send(msg)); // duplicate
    c.frame().await;
    c.send(ClientFrame::Typing);
    c.send(ClientFrame::Read(Read { up_to_seq: 1 }));
    c.send(ClientFrame::Ping(crate::chat::frames::Ping { nonce: 1 }));
    assert_eq!(c.frame().await, ServerFrame::Pong(Pong { nonce: 1 }));

    assert_eq!(*fake.pushed.lock().unwrap(), vec![1]);
}
