//! Ride chat storage against the real database: idempotent sends, gapless
//! seq under concurrency, and the conversation lifecycle.
//!
//! Every test seeds its own ride and only asserts about its own
//! conversation. The tests take turns (`SERIAL`): the concurrency tests need
//! most of Postgres' connections for themselves, and the repair sweep touches
//! every open conversation in the shared database.

mod common;

use std::sync::Arc;

use api::chat::frames::{CloseReason, Kind, Role};
use api::queries::ride_chat::{
    ConversationRow, NewMessage, OpenOutcome, RideChatQueries, SendOutcome,
};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use futures::future::join_all;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tokio::sync::Mutex;
use uuid::Uuid;

static SERIAL: Mutex<()> = Mutex::const_new(());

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

    async fn set_status_and_driver(&self, status: &str, driver_id: &str) {
        self.db
            .conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride_requests SET request_status = \
                 $2::ride_request_status, driver_id = $3 WHERE id = $1",
                vec![
                    self.ride_id.clone().into(),
                    status.into(),
                    driver_id.into(),
                ],
            ))
            .await
            .unwrap();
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

async fn latest_for(
    db: &Database,
    ride_id: &str,
    user: String,
) -> Option<String> {
    db.chat_latest_for_participant(ride_id, &user).await.unwrap().map(|c| c.id)
}

async fn row_count(db: &Database, conversation_id: &str) -> usize {
    db.chat_messages_after(conversation_id, 0, 10_000).await.unwrap().len()
}

#[tokio::test]
async fn a_retried_open_for_the_same_driver_changes_nothing() {
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
    let ride = Ride::new().await;
    let old = ride.open().await;
    let new_driver = seed_driver(&ride.db).await;
    // As in production: the ride row changes hands before the hook runs.
    // (Otherwise the repair sweep, if another test runs it now, would
    // rightly close the new driver's conversation.)
    ride.set_status_and_driver("Accepted", &new_driver).await;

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

    // Each participant finds their own latest conversation: the old driver
    // their closed one, the rider the new one, a stranger nothing.
    let db = &ride.db;
    let of = |user: &str| latest_for(db, &ride.ride_id, user.to_string());
    assert_eq!(of(&ride.driver_id).await, Some(old.id.clone()));
    assert_eq!(of(&ride.rider_id).await, Some(opened.id.clone()));
    assert_eq!(of(&new_driver).await, Some(opened.id.clone()));
    assert_eq!(of("stranger").await, None);
    let by_id = db.chat_conversation(&old.id).await.unwrap().unwrap();
    assert_eq!(by_id.close_reason(), Some(CloseReason::Reassigned));
}

#[tokio::test]
async fn closing_is_idempotent_and_stops_writes() {
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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
    let _serial = SERIAL.lock().await;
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

#[tokio::test]
async fn conversations_closed_past_retention_are_deleted_with_their_messages() {
    let _serial = SERIAL.lock().await;
    let old = Ride::new().await;
    let old_conv = old.open().await;
    old.db
        .chat_send(&old_conv.id, &old.rider_id, Role::Rider, &text("old"))
        .await
        .unwrap();
    let recent = Ride::new().await;
    let recent_conv = recent.open().await;
    for ride in [&old, &recent] {
        ride.db
            .chat_close_for_ride(&ride.ride_id, CloseReason::RideEnded)
            .await
            .unwrap();
    }
    let still_open = Ride::new().await;
    let open_conv = still_open.open().await;
    // Backdate one closure past the 90-day window and one inside it.
    for (id, days) in [(&old_conv.id, 91), (&recent_conv.id, 89)] {
        old.db
            .conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride_conversations \
                 SET closed_at = NOW() - make_interval(days => $2) \
                 WHERE id = $1",
                vec![id.clone().into(), days.into()],
            ))
            .await
            .unwrap();
    }

    let deleted = old.db.chat_delete_closed_before(90).await.unwrap();
    assert!(deleted >= 1);

    assert_eq!(
        old.db.chat_current_for_ride(&old.ride_id).await.unwrap(),
        None
    );
    assert_eq!(
        row_count(&old.db, &old_conv.id).await,
        0,
        "messages cascade"
    );
    assert!(
        recent
            .db
            .chat_current_for_ride(&recent.ride_id)
            .await
            .unwrap()
            .is_some()
    );
    let open = still_open
        .db
        .chat_current_for_ride(&still_open.ride_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(open.id, open_conv.id);
}

#[tokio::test]
async fn the_repair_sweep_closes_only_conversations_left_behind() {
    let _serial = SERIAL.lock().await;
    let ended = Ride::new().await;
    let ended_conv = ended.open().await;
    ended.set_status_and_driver("Completed", &ended.driver_id).await;

    let moved = Ride::new().await;
    let moved_conv = moved.open().await;
    let other = seed_driver(&moved.db).await;
    moved.set_status_and_driver("Accepted", &other).await;

    // Chat closes when the rider gets in; a missed start hook is repaired.
    let started = Ride::new().await;
    let started_conv = started.open().await;
    started.set_status_and_driver("Inprogress", &started.driver_id).await;

    let healthy = Ride::new().await;
    let healthy_conv = healthy.open().await;
    healthy.set_status_and_driver("Arrived", &healthy.driver_id).await;

    let repaired = ended.db.chat_close_orphaned().await.unwrap();
    let reason_of = |id: &str| {
        repaired
            .iter()
            .find(|c| c.id == id)
            .and_then(ConversationRow::close_reason)
    };
    assert_eq!(reason_of(&ended_conv.id), Some(CloseReason::RideEnded));
    assert_eq!(reason_of(&moved_conv.id), Some(CloseReason::Reassigned));
    assert_eq!(reason_of(&started_conv.id), Some(CloseReason::RideEnded));
    assert_eq!(reason_of(&healthy_conv.id), None);

    let healthy_now = healthy
        .db
        .chat_current_for_ride(&healthy.ride_id)
        .await
        .unwrap()
        .unwrap();
    assert!(healthy_now.is_open());
}

#[tokio::test]
async fn a_reported_app_version_is_kept_until_a_new_one_arrives() {
    use api::queries::profile::ProfileQueries;
    use api::schemas::profile;
    use sea_orm::EntityTrait;

    let _serial = SERIAL.lock().await;
    let db = connect().await;
    let user = seed_rider(&db).await;
    let version = |db: Arc<Database>, user: String| async move {
        profile::Entity::find_by_id(user)
            .one(db.conn())
            .await
            .unwrap()
            .unwrap()
            .backend_app_version
    };

    db.update_device_info(
        &user,
        "android".into(),
        "t1".into(),
        Some("0.0.78".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        version(db.clone(), user.clone()).await.as_deref(),
        Some("0.0.78")
    );

    // A call without a version (an old build) leaves it alone.
    db.update_device_info(&user, "android".into(), "t2".into(), None, None)
        .await
        .unwrap();
    assert_eq!(
        version(db.clone(), user.clone()).await.as_deref(),
        Some("0.0.78")
    );
}
