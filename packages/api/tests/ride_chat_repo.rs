//! Ride chat storage against the real database: idempotent sends, gapless
//! seq under concurrency, and the conversation lifecycle.
//!
//! Every test seeds its own ride, so tests run concurrently and only assert
//! about their own conversation.

mod common;

use std::sync::Arc;

use api::chat::frames::{CloseReason, Kind, Role};
use api::queries::ride_chat::{
    ConversationRow, NewMessage, OpenOutcome, RideChatQueries, SendOutcome,
};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use futures::future::join_all;
use uuid::Uuid;

struct Ride {
    db: Arc<Database>,
    ride_id: String,
    rider_id: String,
    driver_id: String,
}

impl Ride {
    async fn new() -> Self {
        let db = connect().await;
        let rider_id = seed_rider(&db).await;
        let driver_id = seed_driver(&db).await;
        let ride_id =
            seed_ride_request(&db, &rider_id, &driver_id, 500, "Accepted")
                .await;
        Self {
            db,
            ride_id,
            rider_id,
            driver_id,
        }
    }

    async fn open(&self) -> ConversationRow {
        match self
            .db
            .chat_open_for_assignment(
                &self.ride_id,
                &self.driver_id,
                &self.rider_id,
            )
            .await
            .unwrap()
        {
            OpenOutcome::Opened(c) => c,
            other => panic!("expected a new conversation, got {other:?}"),
        }
    }
}

fn text(body: &str) -> NewMessage {
    NewMessage {
        client_msg_id: Uuid::new_v4(),
        kind: Kind::Text,
        body: body.to_string(),
        quick_reply_code: None,
    }
}

async fn row_count(db: &Database, conversation_id: &str) -> usize {
    db.chat_messages_after(conversation_id, 0, 10_000).await.unwrap().len()
}

#[tokio::test]
async fn a_retried_open_for_the_same_driver_changes_nothing() {
    let ride = Ride::new().await;
    let first = ride.open().await;
    let again = ride
        .db
        .chat_open_for_assignment(
            &ride.ride_id,
            &ride.driver_id,
            &ride.rider_id,
        )
        .await
        .unwrap();
    assert_eq!(again, OpenOutcome::AlreadyOpen(first));
}

#[tokio::test]
async fn concurrent_opens_create_exactly_one_conversation() {
    let ride = Ride::new().await;
    let outcomes = join_all((0..10).map(|_| {
        ride.db.chat_open_for_assignment(
            &ride.ride_id,
            &ride.driver_id,
            &ride.rider_id,
        )
    }))
    .await;
    let opened = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(OpenOutcome::Opened(_))))
        .count();
    let already = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(OpenOutcome::AlreadyOpen(_))))
        .count();
    assert_eq!((opened, already), (1, 9), "{outcomes:?}");
}

#[tokio::test]
async fn a_new_driver_closes_the_old_conversation_as_reassigned() {
    let ride = Ride::new().await;
    let old = ride.open().await;
    let new_driver = seed_driver(&ride.db).await;

    let outcome = ride
        .db
        .chat_open_for_assignment(&ride.ride_id, &new_driver, &ride.rider_id)
        .await
        .unwrap();
    let OpenOutcome::Reassigned { closed, opened } = outcome else {
        panic!("expected a reassignment, got {outcome:?}");
    };
    assert_eq!(closed.id, old.id);
    assert_eq!(closed.close_reason(), Some(CloseReason::Reassigned));
    assert_eq!(opened.driver_id, new_driver);
    assert_ne!(opened.id, old.id);

    // The old driver can no longer write to their conversation, and the
    // ride's current conversation is the new one.
    let sent = ride
        .db
        .chat_send(&old.id, &ride.driver_id, Role::Driver, &text("hi"))
        .await
        .unwrap();
    assert_eq!(sent, SendOutcome::Closed);
    let current =
        ride.db.chat_current_for_ride(&ride.ride_id).await.unwrap().unwrap();
    assert_eq!(current.id, opened.id);
}

#[tokio::test]
async fn closing_is_idempotent_and_stops_writes() {
    let ride = Ride::new().await;
    let conv = ride.open().await;

    let closed = ride
        .db
        .chat_close_for_ride(&ride.ride_id, CloseReason::RideEnded)
        .await
        .unwrap()
        .expect("was open");
    assert_eq!(closed.close_reason(), Some(CloseReason::RideEnded));
    let again = ride
        .db
        .chat_close_for_ride(&ride.ride_id, CloseReason::RideEnded)
        .await
        .unwrap();
    assert_eq!(again, None);

    let sent = ride
        .db
        .chat_send(&conv.id, &ride.rider_id, Role::Rider, &text("late"))
        .await
        .unwrap();
    assert_eq!(sent, SendOutcome::Closed);

    // Still findable for the read-only window.
    let current =
        ride.db.chat_current_for_ride(&ride.ride_id).await.unwrap().unwrap();
    assert_eq!(current.id, conv.id);
    assert!(!current.is_open());
}

#[tokio::test]
async fn a_resent_message_gets_its_original_ack_and_one_row() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    let msg = text("Niko gate");

    let SendOutcome::Sent(stored) = ride
        .db
        .chat_send(&conv.id, &ride.rider_id, Role::Rider, &msg)
        .await
        .unwrap()
    else {
        panic!("first send must store");
    };
    assert_eq!(stored.seq, 1);
    assert_eq!(stored.sender_role, Role::Rider);

    let SendOutcome::Duplicate(ack) = ride
        .db
        .chat_send(&conv.id, &ride.rider_id, Role::Rider, &msg)
        .await
        .unwrap()
    else {
        panic!("second send must be a duplicate");
    };
    assert_eq!(
        (ack.client_msg_id, ack.seq, ack.created_at),
        (msg.client_msg_id, stored.seq, stored.created_at)
    );
    assert_eq!(row_count(&ride.db, &conv.id).await, 1);
}

#[tokio::test]
async fn concurrent_resends_store_once_and_all_ack_the_same_seq() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    let msg = text("same message, many retries");

    let outcomes = join_all((0..20).map(|_| {
        ride.db.chat_send(&conv.id, &ride.rider_id, Role::Rider, &msg)
    }))
    .await;

    let mut sent = 0;
    let mut seqs = Vec::new();
    for outcome in outcomes {
        match outcome.unwrap() {
            SendOutcome::Sent(m) => {
                sent += 1;
                seqs.push(m.seq);
            }
            SendOutcome::Duplicate(a) => seqs.push(a.seq),
            SendOutcome::Closed => panic!("conversation is open"),
        }
    }
    assert_eq!(sent, 1, "exactly one send stores the message");
    assert!(seqs.iter().all(|&s| s == 1), "{seqs:?}");
    assert_eq!(row_count(&ride.db, &conv.id).await, 1);
    let current =
        ride.db.chat_current_for_ride(&ride.ride_id).await.unwrap().unwrap();
    assert_eq!(current.last_seq, 1, "rolled-back claims left no gap");
}

#[tokio::test]
async fn fifty_concurrent_sends_from_both_sides_are_numbered_without_gaps() {
    let ride = Ride::new().await;
    let conv = ride.open().await;

    let sends = (0..50).map(|i| {
        let (sender, role) = if i % 2 == 0 {
            (&ride.rider_id, Role::Rider)
        } else {
            (&ride.driver_id, Role::Driver)
        };
        let msg = text(&format!("message {i}"));
        let db = ride.db.clone();
        let conv_id = conv.id.clone();
        let sender = sender.clone();
        async move { db.chat_send(&conv_id, &sender, role, &msg).await }
    });
    for outcome in join_all(sends).await {
        assert!(matches!(outcome.unwrap(), SendOutcome::Sent(_)));
    }

    let messages =
        ride.db.chat_messages_after(&conv.id, 0, 1000).await.unwrap();
    let seqs: Vec<u32> = messages.iter().map(|m| m.seq).collect();
    assert_eq!(seqs, (1..=50).collect::<Vec<_>>());
}

#[tokio::test]
async fn duplicates_mixed_into_concurrent_sends_leave_no_gaps() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    let messages: Vec<NewMessage> =
        (0..10).map(|i| text(&format!("m{i}"))).collect();

    // Every message sent three times, all at once.
    let sends =
        messages.iter().cycle().take(30).map(|m| {
            ride.db.chat_send(&conv.id, &ride.driver_id, Role::Driver, m)
        });
    let outcomes = join_all(sends).await;
    let stored = outcomes
        .iter()
        .filter(|o| matches!(o, Ok(SendOutcome::Sent(_))))
        .count();
    assert_eq!(stored, 10);

    let seqs: Vec<u32> = ride
        .db
        .chat_messages_after(&conv.id, 0, 1000)
        .await
        .unwrap()
        .iter()
        .map(|m| m.seq)
        .collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
}

#[tokio::test]
async fn messages_after_returns_the_tail_in_order() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    for i in 0..5 {
        ride.db
            .chat_send(
                &conv.id,
                &ride.rider_id,
                Role::Rider,
                &text(&format!("{i}")),
            )
            .await
            .unwrap();
    }
    let tail = ride.db.chat_messages_after(&conv.id, 2, 2).await.unwrap();
    let got: Vec<(u32, &str)> =
        tail.iter().map(|m| (m.seq, m.body.as_str())).collect();
    assert_eq!(got, vec![(3, "2"), (4, "3")]);
}

#[tokio::test]
async fn a_quick_reply_is_stored_as_a_code() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    let msg = NewMessage {
        client_msg_id: Uuid::new_v4(),
        kind: Kind::QuickReply,
        body: String::new(),
        quick_reply_code: Some("DRIVER_ARRIVED".into()),
    };
    let SendOutcome::Sent(stored) = ride
        .db
        .chat_send(&conv.id, &ride.driver_id, Role::Driver, &msg)
        .await
        .unwrap()
    else {
        panic!("must store");
    };
    assert_eq!(stored.kind, Kind::QuickReply);
    assert_eq!(stored.quick_reply_code.as_deref(), Some("DRIVER_ARRIVED"));
    assert_eq!(stored.body, "");
}

#[tokio::test]
async fn read_marks_only_move_forward_and_stop_at_the_last_message() {
    let ride = Ride::new().await;
    let conv = ride.open().await;
    for i in 0..3 {
        ride.db
            .chat_send(
                &conv.id,
                &ride.driver_id,
                Role::Driver,
                &text(&format!("{i}")),
            )
            .await
            .unwrap();
    }
    let db = &ride.db;
    assert_eq!(
        db.chat_mark_read(&conv.id, Role::Rider, 2).await.unwrap(),
        Some(2)
    );
    assert_eq!(
        db.chat_mark_read(&conv.id, Role::Rider, 1).await.unwrap(),
        None
    );
    assert_eq!(
        db.chat_mark_read(&conv.id, Role::Rider, 99).await.unwrap(),
        Some(3)
    );
    assert_eq!(
        db.chat_mark_read(&conv.id, Role::Rider, 99).await.unwrap(),
        None
    );

    let current =
        db.chat_current_for_ride(&ride.ride_id).await.unwrap().unwrap();
    assert_eq!(current.peer_read_seq(Role::Driver), 3);
    assert_eq!(current.peer_read_seq(Role::Rider), 0);

    db.chat_close_for_ride(&ride.ride_id, CloseReason::RideEnded)
        .await
        .unwrap();
    assert_eq!(
        db.chat_mark_read(&conv.id, Role::Driver, 3).await.unwrap(),
        None
    );
}
