//! Chat presence against a real Redis. Each test has its own key prefix.

mod common;

use api::chat::frames::Role;
use api::chat::presence::{MAX_SESSIONS, PRESENCE_TTL, Presence};
use chrono::Utc;
use common::connect_redis;
use fred::prelude::{KeysInterface, SortedSetsInterface};
use utils::gen_strings::ulid_string;

const CONV: &str = "conv-1";

async fn presence() -> (
    Presence,
    String,
    std::sync::Arc<redis_store::RedisConnectionPool>,
) {
    let redis = connect_redis().await;
    let prefix = format!("test:chat:online:{}", ulid_string());
    (
        Presence::with_prefix(redis.clone(), prefix.clone()),
        prefix,
        redis,
    )
}

async fn cleanup(redis: &redis_store::RedisConnectionPool, prefix: &str) {
    for role in ["rider", "driver"] {
        let _: Result<(), _> =
            redis.pool.del(format!("{prefix}:{CONV}:{role}")).await;
    }
}

#[tokio::test]
async fn joining_makes_a_user_online_and_leaving_makes_them_offline() {
    let (p, prefix, redis) = presence().await;
    assert!(!p.is_online(CONV, Role::Rider).await.unwrap());

    let session = p.join(CONV, Role::Rider).await.unwrap().unwrap();
    assert!(p.is_online(CONV, Role::Rider).await.unwrap());
    assert!(
        !p.is_online(CONV, Role::Driver).await.unwrap(),
        "roles are tracked separately"
    );

    p.leave(CONV, Role::Rider, &session).await.unwrap();
    assert!(!p.is_online(CONV, Role::Rider).await.unwrap());
    cleanup(&redis, &prefix).await;
}

#[tokio::test]
async fn an_old_socket_leaving_does_not_hide_the_new_one() {
    let (p, prefix, redis) = presence().await;
    let old = p.join(CONV, Role::Driver).await.unwrap().unwrap();
    let new = p.join(CONV, Role::Driver).await.unwrap().unwrap();

    p.leave(CONV, Role::Driver, &old).await.unwrap();
    assert!(p.is_online(CONV, Role::Driver).await.unwrap());

    p.leave(CONV, Role::Driver, &new).await.unwrap();
    assert!(!p.is_online(CONV, Role::Driver).await.unwrap());
    cleanup(&redis, &prefix).await;
}

#[tokio::test]
async fn a_user_may_hold_at_most_three_sessions() {
    let (p, prefix, redis) = presence().await;
    let mut sessions = Vec::new();
    for _ in 0..MAX_SESSIONS {
        sessions.push(
            p.join(CONV, Role::Rider).await.unwrap().expect("under the cap"),
        );
    }
    assert_eq!(p.join(CONV, Role::Rider).await.unwrap(), None);

    p.leave(CONV, Role::Rider, &sessions[0]).await.unwrap();
    assert!(p.join(CONV, Role::Rider).await.unwrap().is_some());
    cleanup(&redis, &prefix).await;
}

#[tokio::test]
async fn a_session_that_stopped_pinging_expires_on_its_own() {
    let (p, prefix, redis) = presence().await;
    let live = p.join(CONV, Role::Rider).await.unwrap().unwrap();

    // A session on a replica that died: last seen just over a TTL ago, and
    // it will never leave.
    let stale_ms =
        Utc::now().timestamp_millis() - PRESENCE_TTL.as_millis() as i64 - 1_000;
    let _: () = redis
        .pool
        .zadd(
            format!("{prefix}:{CONV}:rider"),
            None,
            None,
            false,
            false,
            (stale_ms as f64, "dead-session"),
        )
        .await
        .unwrap();

    p.leave(CONV, Role::Rider, &live).await.unwrap();
    assert!(
        !p.is_online(CONV, Role::Rider).await.unwrap(),
        "the dead replica's session must not keep the user online"
    );

    // Nor does it take a slot under the cap.
    for _ in 0..MAX_SESSIONS {
        assert!(p.join(CONV, Role::Rider).await.unwrap().is_some());
    }
    cleanup(&redis, &prefix).await;
}

#[tokio::test]
async fn refreshing_keeps_a_session_present() {
    let (p, prefix, redis) = presence().await;
    let session = p.join(CONV, Role::Driver).await.unwrap().unwrap();
    p.refresh(CONV, Role::Driver, &session).await.unwrap();
    assert!(p.is_online(CONV, Role::Driver).await.unwrap());

    let ttl: i64 =
        redis.pool.ttl(format!("{prefix}:{CONV}:driver")).await.unwrap();
    assert!(ttl > 0, "the key expires once everyone is gone");
    cleanup(&redis, &prefix).await;
}
