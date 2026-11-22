//! `serve` over a real socket: an axum server on a loopback port and a
//! tokio-tungstenite client.

use std::time::Duration;

use axum::Router;
use axum::extract::WebSocketUpgrade;
use axum::response::Response;
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use ws_server::{
    Drain, FrameError, Inbound, Limits, Outgoing, close_code, serve,
};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Echoes `{"n": ...}` frames, reports decode errors as `{"error": ...}`,
/// and obeys `{"close": code}` and `{"stop": true}`. Ends on drain with 1012.
async fn echo(
    mut inbound: Inbound<Value>,
    out: mpsc::Sender<Outgoing<Value>>,
    drain: Drain,
    done: Option<oneshot::Sender<()>>,
) {
    let _guard = drain.guard();
    let signal = drain.signal();
    tokio::pin!(signal);
    loop {
        tokio::select! {
            _ = &mut signal => {
                let _ = out.send(Outgoing::Close(close_code::SERVICE_RESTART, "draining".into())).await;
                break;
            }
            frame = inbound.next() => match frame {
                None => break,
                Some(Err(FrameError::Binary)) => {
                    let _ = out.send(Outgoing::Frame(json!({"error": "binary"}))).await;
                }
                Some(Err(FrameError::Decode(_))) => {
                    let _ = out.send(Outgoing::Frame(json!({"error": "decode"}))).await;
                }
                Some(Ok(v)) if v.get("close").is_some() => {
                    let code = v["close"].as_u64().unwrap() as u16;
                    let _ = out.send(Outgoing::Close(code, "asked".into())).await;
                    break;
                }
                Some(Ok(v)) if v.get("stop").is_some() => break,
                Some(Ok(v)) => {
                    let _ = out.send(Outgoing::Frame(v)).await;
                }
            },
        }
    }
    if let Some(done) = done {
        let _ = done.send(());
    }
}

struct Server {
    url: String,
    drain: Drain,
    /// Fires when a handler finishes (one per test is enough).
    done: Option<oneshot::Receiver<()>>,
}

async fn server(limits: Limits) -> Server {
    let drain = Drain::new();
    let (done_tx, done_rx) = oneshot::channel();
    let done_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(done_tx)));
    let route_drain = drain.clone();
    let app = Router::new().route(
        "/ws",
        get(move |upgrade: WebSocketUpgrade| {
            let limits = limits.clone();
            let drain = route_drain.clone();
            let done = done_tx.lock().unwrap().take();
            async move {
                let upgrade: Response = limits.apply(upgrade).on_upgrade(
                    move |socket| async move {
                        serve(socket, limits, move |inbound, out| {
                            echo(inbound, out, drain, done)
                        })
                        .await
                    },
                );
                upgrade
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        url: format!("ws://{addr}/ws"),
        drain,
        done: Some(done_rx),
    }
}

async fn connect(server: &Server) -> Client {
    connect_async(&server.url).await.unwrap().0
}

/// The next text frame as JSON, answering pings along the way.
async fn next_json(client: &mut Client) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(2), client.next())
            .await
            .expect("a frame within 2s")
            .expect("socket open")
            .unwrap();
        match msg {
            Message::Text(text) => {
                return serde_json::from_str(text.as_str()).unwrap();
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("expected text, got {other:?}"),
        }
    }
}

/// The close code the server ends with (None if the TCP connection just
/// dropped).
async fn close_code_of(client: &mut Client) -> Option<u16> {
    loop {
        match tokio::time::timeout(Duration::from_secs(2), client.next())
            .await
            .expect("the socket ends within 2s")
        {
            Some(Ok(Message::Close(frame))) => {
                return frame.map(|f| u16::from(f.code));
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

#[tokio::test]
async fn frames_echo_back_in_order() {
    let s = server(Limits::default()).await;
    let mut c = connect(&s).await;
    for n in 0..100 {
        c.send(Message::text(json!({ "n": n }).to_string())).await.unwrap();
    }
    for n in 0..100 {
        assert_eq!(next_json(&mut c).await, json!({ "n": n }));
    }
}

#[tokio::test]
async fn binary_and_undecodable_frames_reach_the_handler_as_errors() {
    let s = server(Limits::default()).await;
    let mut c = connect(&s).await;
    c.send(Message::binary(vec![1, 2, 3])).await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"error": "binary"}));
    c.send(Message::text("{not json")).await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"error": "decode"}));
    // Still open.
    c.send(Message::text(r#"{"n":1}"#)).await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"n": 1}));
}

#[tokio::test]
async fn an_oversized_message_ends_the_socket() {
    let s = server(Limits {
        max_message_size: 1024,
        ..Limits::default()
    })
    .await;
    let mut c = connect(&s).await;
    let big = json!({ "n": "x".repeat(2048) }).to_string();
    c.send(Message::text(big)).await.unwrap();
    let code = close_code_of(&mut c).await;
    assert!(
        matches!(code, None | Some(close_code::MESSAGE_TOO_BIG)),
        "{code:?}"
    );
}

#[tokio::test]
async fn the_handler_chooses_the_close_code() {
    let s = server(Limits::default()).await;
    let mut c = connect(&s).await;
    c.send(Message::text(r#"{"close":4403}"#)).await.unwrap();
    assert_eq!(close_code_of(&mut c).await, Some(4403));
}

#[tokio::test]
async fn a_handler_that_returns_closes_normally() {
    let s = server(Limits::default()).await;
    let mut c = connect(&s).await;
    c.send(Message::text(r#"{"stop":true}"#)).await.unwrap();
    assert_eq!(close_code_of(&mut c).await, Some(close_code::NORMAL));
}

#[tokio::test]
async fn a_client_that_stops_answering_pings_is_closed() {
    let mut s = server(Limits {
        ping_every: Duration::from_millis(100),
        pong_timeout: Duration::from_millis(100),
        ..Limits::default()
    })
    .await;
    // A client that never reads never answers a ping.
    let _silent = connect(&s).await;
    tokio::time::timeout(Duration::from_secs(2), s.done.take().unwrap())
        .await
        .expect("the server gives up on the socket")
        .unwrap();
}

#[tokio::test]
async fn a_client_that_answers_pings_stays_connected() {
    let s = server(Limits {
        ping_every: Duration::from_millis(50),
        pong_timeout: Duration::from_millis(50),
        ..Limits::default()
    })
    .await;
    let mut c = connect(&s).await;
    // Reading lets tungstenite answer pings; well past several timeouts.
    let reader = async {
        while let Some(Ok(msg)) = c.next().await {
            if let Message::Text(_) = msg {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(500), reader).await;
    c.send(Message::text(r#"{"n":7}"#)).await.unwrap();
    assert_eq!(next_json(&mut c).await, json!({"n": 7}));
}

#[tokio::test]
async fn draining_closes_every_socket_and_waits_for_them() {
    let s = server(Limits::default()).await;
    let mut a = connect(&s).await;
    let mut b = connect(&s).await;
    // Make sure both handlers are running before draining.
    for c in [&mut a, &mut b] {
        c.send(Message::text(r#"{"n":0}"#)).await.unwrap();
        next_json(c).await;
    }
    assert_eq!(s.drain.live(), 2);

    let drained = tokio::spawn({
        let drain = s.drain.clone();
        async move { drain.drain(Duration::from_secs(2)).await }
    });
    assert_eq!(
        close_code_of(&mut a).await,
        Some(close_code::SERVICE_RESTART)
    );
    assert_eq!(
        close_code_of(&mut b).await,
        Some(close_code::SERVICE_RESTART)
    );
    assert_eq!(drained.await.unwrap(), 0);
}

#[tokio::test]
async fn the_handler_sees_the_client_leave() {
    let mut s = server(Limits::default()).await;
    let mut c = connect(&s).await;
    c.close(None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), s.done.take().unwrap())
        .await
        .expect("the handler ends")
        .unwrap();
}
