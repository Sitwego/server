//! Smoke test of ride chat against the REAL `api` binary: its own router,
//! middleware, migration runner, lifecycle hooks and SIGTERM handling, none of
//! which the in-process tests go through.
//!
//! Ignored by default: run it with `packages/api/tests/ride_chat_smoke.sh`, which builds
//! and starts the binary on a fresh database and passes in:
//!
//! - `CHAT_SMOKE_BASE`: the binary's base URL, e.g. `http://127.0.0.1:18090`;
//! - `CHAT_SMOKE_PID`: its pid, so the last step can SIGTERM it;
//! - `TEST_DATABASE_URL`: the same fresh database, for seeding;
//! - `JWT_SECRETE_KEY`: the secret the binary verifies tokens with.

mod common;

use std::time::{Duration, Instant};

use api::auth_token::Claims;
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("{name} must be set (run packages/api/tests/ride_chat_smoke.sh)")
    })
}

fn token(user: &str) -> String {
    Claims::create_token(&env("JWT_SECRETE_KEY"), user).unwrap()
}

fn step(n: u32, what: &str) {
    println!("[smoke] {n:>2}. {what}");
}

async fn open(ride_id: &str, user: Option<&str>) -> Socket {
    let ws_base = env("CHAT_SMOKE_BASE").replacen("http", "ws", 1);
    let mut request = format!("{ws_base}/api/rides/{ride_id}/chat")
        .into_client_request()
        .unwrap();
    if let Some(user) = user {
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", token(user)).parse().unwrap(),
        );
    }
    connect_async(request).await.expect("upgrade accepted").0
}

async fn send(socket: &mut Socket, frame: Value) {
    socket.send(Message::text(frame.to_string())).await.unwrap();
}

async fn frame(socket: &mut Socket) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("a frame within 5s")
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
        match tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("the socket ends within 5s")
        {
            Some(Ok(Message::Close(f))) => return f.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

async fn join(ride_id: &str, user: &str) -> Socket {
    let mut s = open(ride_id, Some(user)).await;
    send(&mut s, json!({"t": "join", "ride_id": ride_id})).await;
    let j = frame(&mut s).await;
    assert_eq!(j["t"], "joined", "{j}");
    s
}

#[tokio::test]
#[ignore = "needs the real binary running; see packages/api/tests/ride_chat_smoke.sh"]
async fn ride_chat_against_the_real_binary() {
    let base = env("CHAT_SMOKE_BASE");
    let http = reqwest::Client::new();
    let db = connect().await;

    step(1, "the binary is up");
    let health = http.get(format!("{base}/")).send().await.unwrap();
    assert!(health.status().is_success());

    step(2, "the migration runner created the chat tables");
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let tables = db
        .conn()
        .query_one(Statement::from_string(
            DbBackend::Postgres,
            "SELECT count(*)::int AS n FROM information_schema.tables \
             WHERE table_name IN ('ride_conversations', 'ride_conversation_messages')",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tables.try_get::<i32>("", "n").unwrap(), 2);

    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;

    step(
        3,
        "a socket with no token is closed 4401 by the mounted route",
    );
    let mut anon = open(&ride_id, None).await;
    assert_eq!(close_code(&mut anon).await, Some(4401));

    step(
        4,
        "before the driver's accept hook ran, a join is told to retry (1013)",
    );
    let mut early = open(&ride_id, Some(&rider)).await;
    send(&mut early, json!({"t": "join", "ride_id": ride_id})).await;
    assert_eq!(close_code(&mut early).await, Some(1013));

    step(
        5,
        "the real accept route (idempotent retry path) opens the conversation",
    );
    let accept = http
        .post(format!("{base}/accept-ride-request/{ride_id}/Swift/accept"))
        .bearer_auth(token(&driver))
        .send()
        .await
        .unwrap();
    // The response itself may fail later on (no cached route for a seeded
    // ride); the hook runs before that.
    println!("[smoke]     accept answered {}", accept.status());

    step(6, "both sides join and talk");
    let mut r = join(&ride_id, &rider).await;
    let mut d = join(&ride_id, &driver).await;
    let id = Uuid::new_v4();
    send(&mut r, json!({"t": "send", "client_msg_id": id, "kind": "text", "body": "Niko gate ya pili"})).await;
    let ack = frame(&mut r).await;
    assert_eq!(
        (ack["t"].as_str(), ack["seq"].as_u64()),
        (Some("ack"), Some(1)),
        "{ack}"
    );
    assert_eq!(frame(&mut r).await["t"], "message"); // own echo
    let got = frame(&mut d).await;
    assert_eq!(
        (got["body"].as_str(), got["sender_role"].as_str()),
        (Some("Niko gate ya pili"), Some("rider"))
    );
    send(&mut d, json!({"t": "send", "client_msg_id": Uuid::new_v4(), "kind": "quick_reply", "quick_reply_code": "DRIVER_ON_THE_WAY"})).await;
    assert_eq!(frame(&mut d).await["t"], "ack");
    frame(&mut d).await; // echo
    let qr = frame(&mut r).await;
    assert_eq!(
        (qr["seq"].as_u64(), qr["quick_reply_code"].as_str()),
        (Some(2), Some("DRIVER_ON_THE_WAY"))
    );
    send(&mut r, json!({"t": "typing"})).await;
    assert_eq!(
        frame(&mut d).await,
        json!({"t": "peer_typing", "role": "rider"})
    );
    send(&mut r, json!({"t": "read", "up_to_seq": 2})).await;
    assert_eq!(
        frame(&mut d).await,
        json!({"t": "peer_read", "role": "rider", "up_to_seq": 2})
    );

    step(7, "the history route behind auth_middleware");
    let hist: Value = http
        .get(format!(
            "{base}/api/rides/{ride_id}/chat/messages?after_seq=1"
        ))
        .bearer_auth(token(&driver))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hist["messages"].as_array().unwrap().len(), 1, "{hist}");
    assert_eq!(hist["messages"][0]["seq"], 2);
    let stranger = seed_rider(&db).await;
    let refused = http
        .get(format!("{base}/api/rides/{ride_id}/chat/messages"))
        .bearer_auth(token(&stranger))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 404);
    let anon_hist = http
        .get(format!("{base}/api/rides/{ride_id}/chat/messages"))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_hist.status(), 401);

    step(8, "device-info stores the reported app version");
    let put = http
        .put(format!("{base}/api/profile/device-info"))
        .bearer_auth(token(&driver))
        .json(&json!({"device_type": "android", "device_token": "smoke-token", "app_version": "0.0.78"}))
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success(), "{}", put.status());
    let stored = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT backend_app_version FROM profile WHERE id = $1",
            vec![driver.clone().into()],
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored
            .try_get::<Option<String>>("", "backend_app_version")
            .unwrap()
            .as_deref(),
        Some("0.0.78")
    );

    step(
        9,
        "the real cancel route closes the chat for both live sockets",
    );
    let cancel = http
        .post(format!("{base}/api/cancel-ride/{ride_id}?account_type=customer"))
        .bearer_auth(token(&rider))
        .json(&json!({"ride_path_id": ride_id, "reason": "smoke test", "note": null}))
        .send()
        .await
        .unwrap();
    assert!(
        cancel.status().is_success(),
        "cancel answered {}",
        cancel.status()
    );
    for s in [&mut r, &mut d] {
        assert_eq!(
            frame(s).await,
            json!({"t": "closed", "reason": "ride_ended"})
        );
        assert_eq!(close_code(s).await, Some(1000));
    }
    let mut after = open(&ride_id, Some(&rider)).await;
    send(&mut after, json!({"t": "join", "ride_id": ride_id})).await;
    let j = frame(&mut after).await;
    assert_eq!(
        (
            j["writable"].as_bool(),
            j["backlog"].as_array().map(Vec::len)
        ),
        (Some(false), Some(2))
    );

    step(
        10,
        "SIGTERM: live sessions are told to reconnect and the process exits",
    );
    let ride2 = seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
    let accept2 = http
        .post(format!("{base}/accept-ride-request/{ride2}/Swift/accept"))
        .bearer_auth(token(&driver))
        .send()
        .await
        .unwrap();
    println!("[smoke]     accept answered {}", accept2.status());
    let mut live = join(&ride2, &rider).await;
    let pid = env("CHAT_SMOKE_PID");
    let started = Instant::now();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(killed.success());
    assert_eq!(
        frame(&mut live).await,
        json!({"t": "closed", "reason": "reconnect"})
    );
    assert_eq!(close_code(&mut live).await, Some(1012));
    let proc_path = format!("/proc/{pid}");
    while std::path::Path::new(&proc_path).exists()
        && started.elapsed() < Duration::from_secs(20)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A zombie (exited, not yet reaped by the script) has no `exe` link.
    let still_running = std::fs::read_link(format!("{proc_path}/exe")).is_ok();
    assert!(!still_running, "the binary must exit after SIGTERM");
    println!(
        "[smoke]     exited {:.1}s after SIGTERM",
        started.elapsed().as_secs_f64()
    );
}

/// Seeds `CHAT_SEED_RIDES` accepted rides, each with its open conversation,
/// into `TEST_DATABASE_URL`, and writes `[{ride_id, rider_token,
/// driver_token}]` to `CHAT_SEED_OUT` for the k6 chat scripts
/// (notif_test/loadtest/k6/ride_chat.js). Tokens are signed with
/// `JWT_SECRETE_KEY`.
#[tokio::test]
#[ignore = "seeding helper for the chat edge/load tests"]
async fn seed_rides_for_load() {
    use api::queries::ride_chat::RideChatQueries;

    let n: usize = env("CHAT_SEED_RIDES").parse().expect("a number");
    let out = env("CHAT_SEED_OUT");
    let db = connect().await;
    let mut rides = Vec::with_capacity(n);
    for _ in 0..n {
        let rider = seed_rider(&db).await;
        let driver = seed_driver(&db).await;
        let ride_id =
            seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
        db.chat_open_for_assignment(&ride_id, &driver, &rider).await.unwrap();
        rides.push(json!({
            "ride_id": ride_id,
            "rider_token": token(&rider),
            "driver_token": token(&driver),
        }));
    }
    std::fs::write(&out, serde_json::to_vec(&rides).unwrap()).unwrap();
    println!("[seed] {n} rides -> {out}");
}
