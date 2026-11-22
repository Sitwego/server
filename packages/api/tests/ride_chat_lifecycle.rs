//! What the ride handlers' chat hooks do, against real Postgres and Redis: a
//! hub on the test's own stream observes what live sessions would hear.

mod common;

use std::sync::Arc;
use std::time::Duration;

use api::chat::frames::CloseReason;
use api::chat::hub::{Hub, HubEvent};
use api::chat::lifecycle::Chat;
use api::queries::ride_chat::RideChatQueries;
use common::{
    connect, connect_redis, seed_driver, seed_ride_request, seed_rider,
};
use db_store::Database;
use fred::prelude::KeysInterface;
use redis_store::RedisConnectionPool;
use tokio::sync::broadcast::Receiver;
use utils::gen_strings::ulid_string;

struct World {
    db: Arc<Database>,
    redis: Arc<RedisConnectionPool>,
    stream: String,
    hub: Arc<Hub>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    ride_id: String,
    rider_id: String,
    driver_id: String,
}

impl World {
    async fn new() -> Self {
        let db = connect().await;
        let redis = connect_redis().await;
        let stream = format!("test:chat:events:{}", ulid_string());
        let hub = Hub::new(redis.clone(), stream.clone());
        let tasks = hub.start().await.unwrap().into();
        let rider_id = seed_rider(&db).await;
        let driver_id = seed_driver(&db).await;
        let ride_id =
            seed_ride_request(&db, &rider_id, &driver_id, 500, "Accepted")
                .await;
        Self {
            db,
            redis,
            stream,
            hub,
            tasks,
            ride_id,
            rider_id,
            driver_id,
        }
    }

    fn chat(&self) -> Chat<'_> {
        Chat {
            db: &self.db,
            redis: &self.redis,
            stream: &self.stream,
        }
    }

    async fn current(&self) -> api::queries::ride_chat::ConversationRow {
        self.db.chat_current_for_ride(&self.ride_id).await.unwrap().unwrap()
    }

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
        .unwrap()
        .as_ref()
        .clone()
}

async fn silent(rx: &mut Receiver<Arc<HubEvent>>) {
    let got = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
    assert!(got.is_err(), "unexpected {got:?}");
}

#[tokio::test]
async fn accepting_opens_one_conversation_however_often_it_is_retried() {
    let w = World::new().await;
    w.chat().ride_accepted(&w.ride_id, &w.driver_id, &w.rider_id).await;
    let first = w.current().await;
    assert!(first.is_open());
    assert_eq!(
        (first.driver_id.as_str(), first.rider_id.as_str()),
        (w.driver_id.as_str(), w.rider_id.as_str())
    );

    w.chat().ride_accepted(&w.ride_id, &w.driver_id, &w.rider_id).await;
    assert_eq!(w.current().await.id, first.id);
    w.finish().await;
}

#[tokio::test]
async fn the_ride_ending_closes_the_conversation_and_tells_sessions_once() {
    let w = World::new().await;
    w.chat().ride_accepted(&w.ride_id, &w.driver_id, &w.rider_id).await;
    let conv = w.current().await;
    let mut live = w.hub.subscribe(&conv.id);

    w.chat().ride_ended(&w.ride_id).await;
    assert_eq!(
        next(&mut live).await,
        HubEvent::Closed {
            reason: CloseReason::RideEnded
        }
    );
    let closed = w.current().await;
    assert!(!closed.is_open());
    assert_eq!(closed.close_reason(), Some(CloseReason::RideEnded));

    // A retried completion or cancel changes nothing and announces nothing.
    w.chat().ride_ended(&w.ride_id).await;
    silent(&mut live).await;
    w.finish().await;
}

#[tokio::test]
async fn the_trip_starting_closes_the_conversation() {
    let w = World::new().await;
    w.chat().ride_accepted(&w.ride_id, &w.driver_id, &w.rider_id).await;
    let conv = w.current().await;
    let mut live = w.hub.subscribe(&conv.id);

    w.chat().trip_started(&w.ride_id).await;
    assert_eq!(
        next(&mut live).await,
        HubEvent::Closed {
            reason: CloseReason::RideEnded
        }
    );
    assert!(!w.current().await.is_open());

    // Completing the ride later closes nothing more and announces nothing.
    w.chat().ride_ended(&w.ride_id).await;
    silent(&mut live).await;
    w.finish().await;
}

#[tokio::test]
async fn a_ride_that_never_had_a_driver_ends_quietly() {
    let w = World::new().await;
    w.chat().ride_ended(&w.ride_id).await;
    assert_eq!(w.db.chat_current_for_ride(&w.ride_id).await.unwrap(), None);
    w.finish().await;
}

#[tokio::test]
async fn a_new_driver_gets_a_fresh_conversation_and_the_old_one_is_told() {
    let w = World::new().await;
    w.chat().ride_accepted(&w.ride_id, &w.driver_id, &w.rider_id).await;
    let old = w.current().await;
    let mut old_live = w.hub.subscribe(&old.id);

    let new_driver = seed_driver(&w.db).await;
    w.chat().ride_accepted(&w.ride_id, &new_driver, &w.rider_id).await;

    assert_eq!(
        next(&mut old_live).await,
        HubEvent::Closed {
            reason: CloseReason::Reassigned
        }
    );
    let new = w.current().await;
    assert_ne!(new.id, old.id);
    assert_eq!(new.driver_id, new_driver);
    assert!(new.is_open());
    w.finish().await;
}
