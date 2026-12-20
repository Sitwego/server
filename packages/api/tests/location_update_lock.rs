//! The per-driver location lock: a second update for the same driver waits
//! for the first instead of failing (which the driver app answers with up to
//! five retries). Needs a local Redis; see `common::connect_redis`.

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use api::cache::read_writer::{with_redis_lock, with_redis_lock_waiting};
use redis_store::r_types::AppError;
use utils::gen_strings::ulid_string;

fn test_key() -> String {
    format!("test::location-lock::{}", ulid_string())
}

/// Two updates arriving together both run, one after the other.
#[tokio::test]
async fn concurrent_updates_wait_and_run_one_at_a_time() {
    let redis = common::connect_redis().await;
    let key = test_key();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));

    let work = |(in_flight, max_in_flight): (
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    )| async move {
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok::<_, AppError>(())
    };

    let run = || {
        with_redis_lock_waiting(
            redis.clone(),
            (in_flight.clone(), max_in_flight.clone()),
            work,
            &key,
            60,
            Duration::from_secs(2),
        )
    };
    let (a, b) = tokio::join!(run(), run());

    assert!(a.is_ok(), "first update failed: {a:?}");
    assert!(b.is_ok(), "second update failed: {b:?}");
    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "updates overlapped"
    );
}

/// A lock that stays busy past the wait still ends in LockContention (a 409),
/// not an internal error.
#[tokio::test]
async fn busy_past_the_wait_is_lock_contention() {
    let redis = common::connect_redis().await;
    let key = test_key();
    let holder = "held-by-test";
    assert!(redis.acquire_lock(&key, holder, 60).await.unwrap());

    let res = with_redis_lock_waiting(
        redis.clone(),
        (),
        |()| async { Ok::<_, AppError>(()) },
        &key,
        60,
        Duration::from_millis(100),
    )
    .await;

    redis.release_lock(&key, holder).await.unwrap();
    assert!(
        matches!(res, Err(AppError::LockContention)),
        "expected LockContention, got {res:?}"
    );
}

/// The non-waiting form keeps failing fast for its existing callers.
#[tokio::test]
async fn non_waiting_lock_fails_fast_when_busy() {
    let redis = common::connect_redis().await;
    let key = test_key();
    let holder = "held-by-test";
    assert!(redis.acquire_lock(&key, holder, 60).await.unwrap());

    let started = std::time::Instant::now();
    let res = with_redis_lock(
        redis.clone(),
        (),
        |()| async { Ok::<_, AppError>(()) },
        &key,
        60,
    )
    .await;

    redis.release_lock(&key, holder).await.unwrap();
    assert!(matches!(res, Err(AppError::LockContention)), "got {res:?}");
    assert!(started.elapsed() < Duration::from_millis(500), "it waited");
}
