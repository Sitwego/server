//! The chat hub against a real Redis: two hubs on one stream stand in for two
//! replicas. Each test uses its own stream key, so tests run concurrently.

mod common;

use std::sync::Arc;
use std::time::Duration;

use api::chat::frames::{CloseReason, Role};
use api::chat::hub::{Hub, HubEvent};
use common::connect_redis;
use fred::prelude::KeysInterface;
use redis_store::RedisConnectionPool;
use tokio::sync::broadcast::Receiver;
use tokio::task::JoinHandle;
use utils::gen_strings::ulid_string;

/// Two "replicas" on one fresh stream.
struct Replicas {
    redis: Arc<RedisConnectionPool>,
    stream: String,
    a: Arc<Hub>,
    b: Arc<Hub>,
    tasks: Vec<JoinHandle<()>>,
}

impl Replicas {
    async fn new() -> Self {
        let redis = connect_redis().await;
        let stream = format!("test:chat:events:{}", ulid_string());
        let a = Hub::new(redis.clone(), stream.clone());
        let b = Hub::new(redis.clone(), stream.clone());
        let mut tasks = Vec::new();
        tasks.extend(a.start().await.unwrap());
        tasks.extend(b.start().await.unwrap());
        Self {
            redis,
            stream,
            a,
            b,
            tasks,
        }
    }
}

impl Replicas {
    /// Stops both hubs and deletes the test stream. Awaited at the end of
    /// each test: cleanup spawned from `Drop` would race the runtime's exit.
    async fn finish(self) {
        for task in &self.tasks {
            task.abort();
        }
        let _: Result<(), _> = self.redis.pool.del(&self.stream).await;
    }
}

async fn next(rx: &mut Receiver<Arc<HubEvent>>) -> HubEvent {
    tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("an event within 3s")
        .expect("channel open")
        .as_ref()
        .clone()
}

fn read(up_to_seq: u32) -> HubEvent {
    HubEvent::PeerRead {
        role: Role::Rider,
        up_to_seq,
    }
}

#[tokio::test]
async fn an_event_published_on_one_replica_reaches_both() {
    let r = Replicas::new().await;
    let mut on_b = r.b.subscribe("conv-1");
    let mut on_a = r.a.subscribe("conv-1");

    let event = HubEvent::Closed {
        reason: CloseReason::RideEnded,
    };
    r.a.publish("conv-1", &event).await.unwrap();

    assert_eq!(next(&mut on_b).await, event);
    assert_eq!(
        next(&mut on_a).await,
        event,
        "the publisher's own sessions too"
    );
    r.finish().await;
}

#[tokio::test]
async fn events_arrive_in_publish_order() {
    let r = Replicas::new().await;
    let mut on_b = r.b.subscribe("conv-1");
    for seq in 1..=100 {
        r.a.publish("conv-1", &read(seq)).await.unwrap();
    }
    for seq in 1..=100 {
        assert_eq!(next(&mut on_b).await, read(seq));
    }
    r.finish().await;
}

#[tokio::test]
async fn a_new_hub_starts_at_now_not_at_the_start_of_the_stream() {
    let redis = connect_redis().await;
    let stream = format!("test:chat:events:{}", ulid_string());
    let early = Hub::new(redis.clone(), stream.clone());
    early.publish("conv-1", &read(1)).await.unwrap();

    let late = Hub::new(redis.clone(), stream.clone());
    let tasks = late.start().await.unwrap();
    let mut rx = late.subscribe("conv-1");
    late.publish("conv-1", &read(2)).await.unwrap();

    assert_eq!(next(&mut rx).await, read(2));
    for task in tasks {
        task.abort();
    }
    let _: Result<(), _> = redis.pool.del(stream).await;
}

#[tokio::test]
async fn subscribers_only_see_their_own_conversation() {
    let r = Replicas::new().await;
    let mut one = r.b.subscribe("conv-1");
    let mut two = r.b.subscribe("conv-2");
    r.a.publish("conv-2", &read(7)).await.unwrap();
    r.a.publish("conv-1", &read(1)).await.unwrap();

    assert_eq!(next(&mut one).await, read(1));
    assert_eq!(next(&mut two).await, read(7));
    assert!(
        one.try_recv().is_err(),
        "conv-2's event must not reach conv-1"
    );
    r.finish().await;
}

#[tokio::test]
async fn the_sweep_drops_channels_nobody_listens_to() {
    let r = Replicas::new().await;
    let kept = r.b.subscribe("kept");
    drop(r.b.subscribe("gone"));
    assert_eq!(r.b.sweep(), 1);

    // A conversation can be subscribed to again after its channel was swept.
    let mut again = r.b.subscribe("gone");
    r.a.publish("gone", &read(3)).await.unwrap();
    assert_eq!(next(&mut again).await, read(3));
    drop(kept);
    r.finish().await;
}
