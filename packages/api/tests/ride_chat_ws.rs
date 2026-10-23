//! Ride chat end to end: real sockets against `chat::ws::router`, with real
//! Postgres and Redis. Two `ChatServer`s on one hub stream stand in for two
//! replicas behind a load balancer.

mod common;

use std::sync::Arc;
use std::time::Duration;

use api::auth_token::Claims;
use api::chat::session::SessionConfig;
use api::chat::ws::{ChatParts, ChatServer, router};
use api::queries::ride_chat::RideChatQueries;
use common::{
    connect, connect_redis, seed_driver, seed_ride_request, seed_rider,
};
use db_store::Database;
use fred::prelude::KeysInterface;
use futures::{SinkExt, StreamExt};
use redis_store::RedisConnectionPool;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use utils::gen_strings::ulid_string;
use uuid::Uuid;
use ws_server::Limits;

const SECRET: &str = "ride-chat-test-secret";

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Replica {
    chat: Arc<ChatServer>,
    addr: std::net::SocketAddr,
}

async fn replica(
    db: &Arc<Database>,
    redis: &Arc<RedisConnectionPool>,
    stream: &str,
    enabled: bool,
) -> Replica {
    replica_with_push(db, redis, stream, enabled, None).await
}

async fn replica_with_push(
    db: &Arc<Database>,
    redis: &Arc<RedisConnectionPool>,
    stream: &str,
    enabled: bool,
    notif: Option<Arc<notif_api::GorushClient>>,
) -> Replica {
    let chat = ChatServer::from_parts(ChatParts {
        db: db.clone(),
        redis: redis.clone(),
        jwt_secret: SECRET.into(),
        stream: stream.into(),
        notif,
        enabled,
        session: SessionConfig::default(),
        limits: Limits::default(),
    })
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(chat.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Replica { chat, addr }
}

struct World {
    db: Arc<Database>,
    redis: Arc<RedisConnectionPool>,
    stream: String,
    a: Replica,
    b: Replica,
    ride_id: String,
    rider_id: String,
    driver_id: String,
    conversation_id: String,
}

impl World {
    async fn new() -> Self {
        let db = connect().await;
        let redis = connect_redis().await;
        let stream = format!("test:chat:events:{}", ulid_string());
        let a = replica(&db, &redis, &stream, true).await;
        let b = replica(&db, &redis, &stream, true).await;
        let rider_id = seed_rider(&db).await;
        let driver_id = seed_driver(&db).await;
        let ride_id =
            seed_ride_request(&db, &rider_id, &driver_id, 500, "Accepted")
                .await;
        let conversation_id = match db
            .chat_open_for_assignment(&ride_id, &driver_id, &rider_id)
            .await
            .unwrap()
        {
            api::queries::ride_chat::OpenOutcome::Opened(c) => c.id,
            other => panic!("{other:?}"),
        };
        Self {
            db,
            redis,
            stream,
            a,
            b,
            ride_id,
            rider_id,
            driver_id,
            conversation_id,
        }
    }

    async fn finish(self) {
        let _: Result<(), _> = self.redis.pool.del(&self.stream).await;
    }
}

fn token(user: &str) -> String {
    Claims::create_token(SECRET, user).unwrap()
}

async fn open(
    replica: &Replica,
    ride_id: &str,
    bearer: Option<&str>,
) -> Socket {
    let url = format!("ws://{}/api/rides/{ride_id}/chat", replica.addr);
    let mut request = url.into_client_request().unwrap();
    if let Some(bearer) = bearer {
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {bearer}").parse().unwrap(),
        );
    }
    connect_async(request).await.unwrap().0
}

async fn send(socket: &mut Socket, frame: Value) {
    socket.send(Message::text(frame.to_string())).await.unwrap();
}

/// The next server frame (answering pings on the way).
async fn frame(socket: &mut Socket) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .expect("a frame within 3s")
            .expect("socket open")
            .unwrap();
        match msg {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).unwrap();
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("expected a frame, got {other:?}"),
        }
    }
}

async fn close_code(socket: &mut Socket) -> Option<u16> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .expect("the socket ends within 3s")
        {
            Some(Ok(Message::Close(frame))) => {
                return frame.map(|f| u16::from(f.code));
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

async fn joined(w: &World, replica: &Replica, user: &str) -> Socket {
    let mut socket = open(replica, &w.ride_id, Some(&token(user))).await;
    send(&mut socket, json!({"t": "join", "ride_id": w.ride_id, "conversation_id": w.conversation_id, "last_seq": 0})).await;
    let joined = frame(&mut socket).await;
    assert_eq!(joined["t"], "joined", "{joined}");
    assert_eq!(joined["conversation_id"], w.conversation_id.as_str());
    socket
}

#[tokio::test]
async fn a_message_sent_on_one_replica_reaches_the_peer_on_the_other() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut driver = joined(&w, &w.b, &w.driver_id).await;

    let id = Uuid::new_v4();
    send(&mut rider, json!({"t": "send", "client_msg_id": id, "kind": "text", "body": "  Niko gate ya pili  "})).await;

    let ack = frame(&mut rider).await;
    assert_eq!(
        (ack["t"].as_str(), ack["seq"].as_u64()),
        (Some("ack"), Some(1))
    );
    let echo = frame(&mut rider).await;
    assert_eq!(echo["t"], "message");

    let got = frame(&mut driver).await;
    assert_eq!(got["t"], "message");
    assert_eq!(got["seq"], 1);
    assert_eq!(got["body"], "Niko gate ya pili", "trimmed");
    assert_eq!(got["sender_role"], "rider");
    assert_eq!(got["client_msg_id"], id.to_string());
    w.finish().await;
}

#[tokio::test]
async fn a_resend_is_acked_identically_and_delivered_once() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut driver = joined(&w, &w.b, &w.driver_id).await;

    let send_frame = json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "quick_reply", "quick_reply_code": "RIDER_COMING_OUT"});
    send(&mut rider, send_frame.clone()).await;
    let first = frame(&mut rider).await;
    frame(&mut rider).await; // echo
    send(&mut rider, send_frame).await;
    assert_eq!(frame(&mut rider).await, first);

    assert_eq!(frame(&mut driver).await["seq"], 1);
    // Prove nothing else is coming: a ping is answered before any second copy.
    send(&mut driver, json!({"t": "ping", "nonce": 1})).await;
    assert_eq!(frame(&mut driver).await, json!({"t": "pong", "nonce": 1}));
    w.finish().await;
}

#[tokio::test]
async fn a_rejoin_after_a_drop_gets_only_what_was_missed() {
    let w = World::new().await;
    let mut driver = joined(&w, &w.a, &w.driver_id).await;
    for n in 0..3 {
        send(&mut driver, json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "text", "body": format!("m{n}")})).await;
        frame(&mut driver).await; // ack
        frame(&mut driver).await; // echo
    }
    drop(driver);

    let mut rider = open(&w.b, &w.ride_id, Some(&token(&w.rider_id))).await;
    send(&mut rider, json!({"t": "join", "ride_id": w.ride_id, "conversation_id": w.conversation_id, "last_seq": 1})).await;
    let joined = frame(&mut rider).await;
    let seqs: Vec<u64> = joined["backlog"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, vec![2, 3]);
    w.finish().await;
}

#[tokio::test]
async fn sockets_without_a_valid_token_are_closed_with_4401() {
    let w = World::new().await;
    let mut none = open(&w.a, &w.ride_id, None).await;
    assert_eq!(close_code(&mut none).await, Some(4401));
    let forged =
        Claims::create_token("some-other-secret", &w.rider_id).unwrap();
    let mut bad = open(&w.a, &w.ride_id, Some(&forged)).await;
    assert_eq!(close_code(&mut bad).await, Some(4401));
    w.finish().await;
}

#[tokio::test]
async fn strangers_and_mismatched_rides_are_refused() {
    let w = World::new().await;
    let stranger = seed_rider(&w.db).await;
    let mut s = open(&w.a, &w.ride_id, Some(&token(&stranger))).await;
    send(&mut s, json!({"t": "join", "ride_id": w.ride_id})).await;
    assert_eq!(close_code(&mut s).await, Some(4403));

    // A participant joining a different ride than the URL names.
    let mut m = open(&w.a, &w.ride_id, Some(&token(&w.rider_id))).await;
    send(&mut m, json!({"t": "join", "ride_id": "some-other-ride"})).await;
    assert_eq!(close_code(&mut m).await, Some(4400));
    w.finish().await;
}

#[tokio::test]
async fn with_the_kill_switch_off_sockets_are_told_to_retry_later() {
    let w = World::new().await;
    let off = replica(&w.db, &w.redis, &w.stream, false).await;
    let mut s = open(&off, &w.ride_id, Some(&token(&w.rider_id))).await;
    assert_eq!(close_code(&mut s).await, Some(1013));
    w.finish().await;
}

#[tokio::test]
async fn draining_tells_every_session_to_reconnect() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut driver = joined(&w, &w.a, &w.driver_id).await;
    assert_eq!(w.a.chat.drain.live(), 2);

    let drain = w.a.chat.drain.clone();
    let drained =
        tokio::spawn(async move { drain.drain(Duration::from_secs(5)).await });
    for socket in [&mut rider, &mut driver] {
        assert_eq!(
            frame(socket).await,
            json!({"t": "closed", "reason": "reconnect"})
        );
        assert_eq!(close_code(socket).await, Some(1012));
    }
    assert_eq!(drained.await.unwrap(), 0);

    // New sockets on a draining replica are refused the same way.
    let mut late = open(&w.a, &w.ride_id, Some(&token(&w.rider_id))).await;
    assert_eq!(close_code(&mut late).await, Some(1012));
    w.finish().await;
}

#[tokio::test]
async fn the_ride_ending_closes_both_sides() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut driver = joined(&w, &w.b, &w.driver_id).await;

    w.db.chat_close_for_ride(
        &w.ride_id,
        api::chat::frames::CloseReason::RideEnded,
    )
    .await
    .unwrap();
    api::chat::hub::publish_to(
        &w.redis,
        &w.stream,
        &w.conversation_id,
        &api::chat::hub::HubEvent::Closed {
            reason: api::chat::frames::CloseReason::RideEnded,
        },
    )
    .await
    .unwrap();

    for socket in [&mut rider, &mut driver] {
        assert_eq!(
            frame(socket).await,
            json!({"t": "closed", "reason": "ride_ended"})
        );
        assert_eq!(close_code(socket).await, Some(1000));
    }
    w.finish().await;
}

/// Gives a profile a device to push to.
async fn give_device(db: &Database, profile_id: &str, token: &str) {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE profile SET device_token = $2, client_device_type = 'android' \
             WHERE id = $1",
            vec![profile_id.into(), token.into()],
        ))
        .await
        .unwrap();
}

/// The push requests Gorush has received so far, once at least `n` arrived
/// (or after 2s).
async fn pushes(gorush: &wiremock::MockServer, n: usize) -> Vec<Value> {
    for _ in 0..40 {
        let got = gorush.received_requests().await.unwrap_or_default();
        if got.len() >= n {
            return got
                .iter()
                .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
                .collect();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gorush
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .collect()
}

#[tokio::test]
async fn an_offline_recipient_is_pushed_and_an_online_one_is_not() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let gorush = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/push"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"counts": 1, "success": "ok"})),
        )
        .mount(&gorush)
        .await;

    let w = World::new().await;
    give_device(&w.db, &w.driver_id, "driver-device-token").await;
    let notif = Arc::new(notif_api::GorushClient::new(gorush.uri()));
    let with_push =
        replica_with_push(&w.db, &w.redis, &w.stream, true, Some(notif)).await;

    // The driver is not connected anywhere.
    let mut rider = joined(&w, &with_push, &w.rider_id).await;
    let long = "x".repeat(150);
    send(&mut rider, json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "text", "body": long})).await;
    frame(&mut rider).await; // ack

    let sent = pushes(&gorush, 1).await;
    assert_eq!(sent.len(), 1, "one push for the offline driver");
    let n = &sent[0]["notifications"][0];
    assert_eq!(n["tokens"], json!(["driver-device-token"]));
    assert_eq!(n["title"], "Message from your rider");
    assert_eq!(n["message"].as_str().unwrap().chars().count(), 100);
    assert_eq!(n["priority"], "high");
    assert_eq!(n["data"]["type"], "ride_chat");
    assert_eq!(n["data"]["ride_id"], w.ride_id.as_str());
    assert_eq!(n["data"]["conversation_id"], w.conversation_id.as_str());
    assert_eq!(n["data"]["seq"], 1);
    assert_eq!(
        n["android"]["notification"]["tag"],
        w.conversation_id.as_str()
    );

    // Typing and read receipts never push, even to an offline driver.
    send(&mut rider, json!({"t": "typing"})).await;
    send(&mut rider, json!({"t": "read", "up_to_seq": 1})).await;

    // Once the driver is connected (on another replica), no more pushes.
    let _driver = joined(&w, &w.b, &w.driver_id).await;
    send(&mut rider, json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "text", "body": "here?"})).await;
    frame(&mut rider).await; // echo of the first message
    frame(&mut rider).await; // ack
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(pushes(&gorush, 1).await.len(), 1);
    w.finish().await;
}

// --- limits over a real socket --------------------------------------------

fn text_send(body: &str) -> Value {
    json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "text", "body": body})
}

/// Sends and returns the server's reply to it (an ack or an error), skipping
/// the echo of an earlier message.
async fn reply_to(socket: &mut Socket, send_frame: Value) -> Value {
    let id = send_frame["client_msg_id"].clone();
    send(socket, send_frame).await;
    loop {
        let f = frame(socket).await;
        if f["client_msg_id"] == id && f["t"] != "message" {
            return f;
        }
    }
}

#[tokio::test]
async fn bad_sends_are_refused_per_message_and_the_socket_stays_open() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;

    let too_long = reply_to(&mut rider, text_send(&"a".repeat(501))).await;
    assert_eq!(
        (too_long["t"].as_str(), too_long["code"].as_str()),
        (Some("error"), Some("too_long"))
    );

    let empty = reply_to(&mut rider, text_send(" \n\u{7} ")).await;
    assert_eq!(empty["code"], "invalid");

    let drivers_code = json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "quick_reply", "quick_reply_code": "DRIVER_ARRIVED"});
    assert_eq!(
        reply_to(&mut rider, drivers_code).await["code"],
        "invalid_quick_reply"
    );

    // Nothing was stored for any of them: the next good message is seq 1.
    let ok = reply_to(&mut rider, text_send("ok")).await;
    assert_eq!(
        (ok["t"].as_str(), ok["seq"].as_u64()),
        (Some("ack"), Some(1))
    );
    w.finish().await;
}

#[tokio::test]
async fn the_eleventh_send_in_ten_seconds_is_rate_limited() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    for n in 1..=10 {
        let ack = reply_to(&mut rider, text_send(&format!("m{n}"))).await;
        assert_eq!(ack["t"], "ack", "send {n}: {ack}");
    }
    let limited = reply_to(&mut rider, text_send("one too many")).await;
    assert_eq!(limited["code"], "rate_limited");
    assert!(limited["retry_after_ms"].as_u64().unwrap() > 0, "{limited}");

    // The budget is per sender: the driver is unaffected.
    let mut driver = joined(&w, &w.b, &w.driver_id).await;
    let ack = reply_to(&mut driver, text_send("still fine")).await;
    assert_eq!(ack["t"], "ack");
    w.finish().await;
}

// --- typing, receipts and sessions across replicas -------------------------

#[tokio::test]
async fn typing_and_read_receipts_cross_replicas_and_only_reach_the_peer() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut driver = joined(&w, &w.b, &w.driver_id).await;

    reply_to(&mut driver, text_send("I'm here")).await; // ack
    assert_eq!(frame(&mut driver).await["seq"], 1); // own echo
    assert_eq!(frame(&mut rider).await["seq"], 1);

    send(&mut rider, json!({"t": "typing"})).await;
    assert_eq!(
        frame(&mut driver).await,
        json!({"t": "peer_typing", "role": "rider"})
    );

    send(&mut rider, json!({"t": "read", "up_to_seq": 1})).await;
    assert_eq!(
        frame(&mut driver).await,
        json!({"t": "peer_read", "role": "rider", "up_to_seq": 1})
    );

    // The rider hears neither their own typing nor their own receipt: the
    // next thing on their socket is the pong.
    send(&mut rider, json!({"t": "ping", "nonce": 5})).await;
    assert_eq!(frame(&mut rider).await, json!({"t": "pong", "nonce": 5}));

    // And the receipt is stored: a fresh join reports it.
    let mut again = joined(&w, &w.a, &w.driver_id).await;
    send(&mut again, json!({"t": "ping", "nonce": 6})).await;
    let _ = frame(&mut again).await;
    let current =
        w.db.chat_current_for_ride(&w.ride_id).await.unwrap().unwrap();
    assert_eq!(current.rider_read_seq, 1);
    w.finish().await;
}

#[tokio::test]
async fn a_fourth_concurrent_session_is_told_to_retry_until_one_leaves() {
    let w = World::new().await;
    let mut open_ones = Vec::new();
    for _ in 0..3 {
        open_ones.push(joined(&w, &w.a, &w.rider_id).await);
    }
    let mut fourth = open(&w.b, &w.ride_id, Some(&token(&w.rider_id))).await;
    send(&mut fourth, json!({"t": "join", "ride_id": w.ride_id})).await;
    assert_eq!(close_code(&mut fourth).await, Some(1013));

    let mut first = open_ones.remove(0);
    first.close(None).await.unwrap();
    // Leaving presence happens as the server notices the close.
    let mut admitted = false;
    for _ in 0..20 {
        let mut s = open(&w.b, &w.ride_id, Some(&token(&w.rider_id))).await;
        send(&mut s, json!({"t": "join", "ride_id": w.ride_id})).await;
        let f = tokio::time::timeout(Duration::from_secs(3), s.next())
            .await
            .unwrap();
        if let Some(Ok(Message::Text(t))) = f {
            assert!(t.as_str().contains("joined"));
            admitted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(admitted, "a slot frees up once a session leaves");
    w.finish().await;
}

#[tokio::test]
async fn the_same_message_from_two_devices_at_once_is_stored_and_delivered_once()
 {
    let w = World::new().await;
    let mut phone = joined(&w, &w.a, &w.rider_id).await;
    let mut tablet = joined(&w, &w.b, &w.rider_id).await;
    let mut driver = joined(&w, &w.b, &w.driver_id).await;

    let same = text_send("from both");
    let (on_phone, on_tablet) = tokio::join!(
        reply_to(&mut phone, same.clone()),
        reply_to(&mut tablet, same)
    );
    assert_eq!(on_phone, on_tablet, "identical acks");
    assert_eq!(on_phone["seq"], 1);

    assert_eq!(frame(&mut driver).await["seq"], 1);
    send(&mut driver, json!({"t": "ping", "nonce": 1})).await;
    assert_eq!(
        frame(&mut driver).await,
        json!({"t": "pong", "nonce": 1}),
        "no second copy"
    );
    let stored =
        w.db.chat_messages_after(&w.conversation_id, 0, 10).await.unwrap();
    assert_eq!(stored.len(), 1);
    w.finish().await;
}

// --- the lifecycle, seen from live sockets ---------------------------------

fn lifecycle(w: &World) -> api::chat::lifecycle::Chat<'_> {
    api::chat::lifecycle::Chat {
        db: &w.db,
        redis: &w.redis,
        stream: &w.stream,
    }
}

#[tokio::test]
async fn a_reassignment_ends_the_old_driver_and_moves_the_rider_to_the_new_one()
{
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    let mut old_driver = joined(&w, &w.b, &w.driver_id).await;
    reply_to(&mut old_driver, text_send("old driver's message")).await;
    frame(&mut old_driver).await; // echo
    frame(&mut rider).await;

    let new_driver = seed_driver(&w.db).await;
    w.db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_requests SET driver_id = $2 WHERE id = $1",
            vec![w.ride_id.clone().into(), new_driver.clone().into()],
        ))
        .await
        .unwrap();
    lifecycle(&w).ride_accepted(&w.ride_id, &new_driver, &w.rider_id).await;

    assert_eq!(
        frame(&mut old_driver).await,
        json!({"t": "closed", "reason": "reassigned"})
    );
    assert_eq!(close_code(&mut old_driver).await, Some(1000));
    assert_eq!(
        frame(&mut rider).await,
        json!({"t": "closed", "reason": "reconnect"})
    );

    // The old driver cannot get back in.
    let mut retry = open(&w.a, &w.ride_id, Some(&token(&w.driver_id))).await;
    send(&mut retry, json!({"t": "join", "ride_id": w.ride_id, "conversation_id": w.conversation_id, "last_seq": 1})).await;
    assert_eq!(
        frame(&mut retry).await,
        json!({"t": "closed", "reason": "reassigned"})
    );

    // The rider's rejoin, still holding the old conversation, lands in the
    // new one from scratch and never sees the old driver's message.
    let mut back = open(&w.a, &w.ride_id, Some(&token(&w.rider_id))).await;
    send(&mut back, json!({"t": "join", "ride_id": w.ride_id, "conversation_id": w.conversation_id, "last_seq": 1})).await;
    let joined_new = frame(&mut back).await;
    assert_eq!(joined_new["t"], "joined");
    assert_ne!(joined_new["conversation_id"], w.conversation_id.as_str());
    assert_eq!(joined_new["backlog"], json!([]));

    // And the new driver can talk to them.
    let mut new = open(&w.b, &w.ride_id, Some(&token(&new_driver))).await;
    send(&mut new, json!({"t": "join", "ride_id": w.ride_id})).await;
    assert_eq!(
        frame(&mut new).await["conversation_id"],
        joined_new["conversation_id"]
    );
    reply_to(&mut new, text_send("new driver here")).await;
    assert_eq!(frame(&mut back).await["body"], "new driver here");
    w.finish().await;
}

#[tokio::test]
async fn after_the_ride_ends_the_chat_is_read_only() {
    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    reply_to(&mut rider, text_send("thanks!")).await;
    frame(&mut rider).await; // echo

    lifecycle(&w).ride_ended(&w.ride_id).await;
    assert_eq!(
        frame(&mut rider).await,
        json!({"t": "closed", "reason": "ride_ended"})
    );
    assert_eq!(close_code(&mut rider).await, Some(1000));

    // Within the read-only window: history, not writable, then the end.
    let mut later = open(&w.b, &w.ride_id, Some(&token(&w.driver_id))).await;
    send(&mut later, json!({"t": "join", "ride_id": w.ride_id})).await;
    let j = frame(&mut later).await;
    assert_eq!(
        (j["t"].as_str(), j["writable"].as_bool()),
        (Some("joined"), Some(false))
    );
    assert_eq!(j["backlog"][0]["body"], "thanks!");
    assert_eq!(
        frame(&mut later).await,
        json!({"t": "closed", "reason": "ride_ended"})
    );

    // A write that races the end is refused by the database, whatever the
    // socket thinks.
    let refused =
        w.db.chat_send(
            &w.conversation_id,
            &w.rider_id,
            api::chat::frames::Role::Rider,
            &api::queries::ride_chat::NewMessage {
                client_msg_id: Uuid::new_v4(),
                kind: api::chat::frames::Kind::Text,
                body: "late".into(),
                quick_reply_code: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(refused, api::queries::ride_chat::SendOutcome::Closed);
    w.finish().await;
}

// --- auth --------------------------------------------------------------

#[tokio::test]
async fn a_revoked_token_is_closed_with_4401() {
    let w = World::new().await;
    // A token issued a minute ago, then every session revoked now.
    let iat = chrono::Utc::now().timestamp() as usize - 60;
    let old = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &Claims {
            sub: w.rider_id.clone(),
            exp: iat + 3600,
            iat,
        },
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap();
    api::queries::session_revocation::revoke_sessions(
        &w.db,
        &w.redis,
        &w.rider_id,
    )
    .await
    .unwrap();
    let mut s = open(&w.a, &w.ride_id, Some(&old)).await;
    assert_eq!(close_code(&mut s).await, Some(4401));

    // A token from after the revocation still works. Minted in the next
    // whole second: `revocation::valid_from_from_db` rounds the epoch
    // (`::BIGINT`) instead of truncating it, so a token from later in the same
    // second can read as revoked. That is a pre-existing bug, reported
    // separately, not something chat should paper over.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let mut fresh = open(&w.a, &w.ride_id, Some(&token(&w.rider_id))).await;
    send(&mut fresh, json!({"t": "join", "ride_id": w.ride_id})).await;
    assert_eq!(frame(&mut fresh).await["t"], "joined");
    w.finish().await;
}

#[tokio::test]
async fn an_expired_token_is_closed_with_4401() {
    let w = World::new().await;
    let past = chrono::Utc::now().timestamp() as usize - 7200;
    let expired = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &Claims {
            sub: w.rider_id.clone(),
            exp: past + 60,
            iat: past,
        },
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap();
    let mut s = open(&w.a, &w.ride_id, Some(&expired)).await;
    assert_eq!(close_code(&mut s).await, Some(4401));
    w.finish().await;
}

// --- history ---------------------------------------------------------------

#[tokio::test]
async fn history_is_a_participants_own_conversation_and_nobody_elses() {
    use api::chat::http::{ListMessagesQuery, history};

    let w = World::new().await;
    let mut rider = joined(&w, &w.a, &w.rider_id).await;
    for n in 1..=3 {
        reply_to(&mut rider, text_send(&format!("m{n}"))).await;
    }
    let q = |after_seq, limit| ListMessagesQuery { after_seq, limit };

    let all =
        history(&w.db, &w.ride_id, &w.driver_id, &q(0, None)).await.unwrap();
    assert_eq!(all.conversation_id, w.conversation_id);
    assert_eq!(
        all.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    let page =
        history(&w.db, &w.ride_id, &w.rider_id, &q(1, Some(1))).await.unwrap();
    assert_eq!(
        page.messages.iter().map(|m| m.seq).collect::<Vec<_>>(),
        vec![2]
    );

    let stranger = seed_rider(&w.db).await;
    let refused = history(&w.db, &w.ride_id, &stranger, &q(0, None)).await;
    assert!(matches!(
        refused,
        Err(redis_store::r_types::AppError::NotFound(_))
    ));
    let no_chat =
        history(&w.db, "no-such-ride", &w.rider_id, &q(0, None)).await;
    assert!(matches!(
        no_chat,
        Err(redis_store::r_types::AppError::NotFound(_))
    ));
    w.finish().await;
}
