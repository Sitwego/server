//! Making a JWT stop working before it expires.
//!
//! Needs a REAL PostgreSQL and a REAL Redis — the point of the design is the
//! interaction between them (write-through on revoke, negative caching on
//! read), which a mock would assert nothing about. Set `TEST_REDIS_PORT` to
//! point at a throwaway instance.
//!
//! Tokens live 90 days and carry no server-side state, so before this a logout
//! did not log anybody out and a stolen handset could not be cut off at all.

mod common;

use api::queries::session_revocation::{
    is_revoked, revoke_sessions, tokens_valid_from,
};
use utils::gen_strings::ulid_string;

use common::{connect, connect_redis, seed_driver};

/// Seconds since the epoch, the unit `iat` is in.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_secs() as i64
}

/// The state every account is in until something revokes it.
#[tokio::test]
async fn an_account_that_was_never_revoked_has_no_epoch() {
    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;

    assert_eq!(tokens_valid_from(&db, &redis, &driver).await.unwrap(), None);
}

/// The whole feature: a token minted before the cut stops working, and one
/// minted after it does not.
#[tokio::test]
async fn revoking_cuts_off_tokens_issued_before_it() {
    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;

    let old_token_iat = now_secs() - 60;
    revoke_sessions(&db, &redis, &driver).await.unwrap();

    let valid_from = tokens_valid_from(&db, &redis, &driver)
        .await
        .unwrap()
        .expect("an epoch must be recorded");

    assert!(
        is_revoked(old_token_iat, valid_from),
        "a token from before the revocation must be refused"
    );
    assert!(
        !is_revoked(valid_from + 60, valid_from),
        "a token issued afterwards must still work"
    );
}

/// The revocation has to be visible to every API instance at once, so it is
/// written through to the shared cache rather than waiting for a TTL. This
/// asserts the read immediately after a revoke sees it — the failure mode being
/// a cached "never revoked" that outlives the revocation.
#[tokio::test]
async fn a_revocation_is_visible_immediately_after_it_is_written() {
    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;

    // Populate the cache with the negative answer first — this is the entry a
    // naive implementation would keep serving.
    assert_eq!(tokens_valid_from(&db, &redis, &driver).await.unwrap(), None);

    revoke_sessions(&db, &redis, &driver).await.unwrap();

    assert!(
        tokens_valid_from(&db, &redis, &driver).await.unwrap().is_some(),
        "the cached 'never revoked' must not survive the revocation"
    );
}

/// Revoking twice is not an error, and moves the line forward. Support will do
/// this — a driver reports a stolen phone, then reports it again.
#[tokio::test]
async fn revoking_twice_moves_the_epoch_forward() {
    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;

    revoke_sessions(&db, &redis, &driver).await.unwrap();
    let first = tokens_valid_from(&db, &redis, &driver).await.unwrap().unwrap();

    // NOW() has microsecond resolution but `iat` is seconds, so wait past a
    // second boundary or the two reads can land in the same one.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    revoke_sessions(&db, &redis, &driver).await.unwrap();
    let second =
        tokens_valid_from(&db, &redis, &driver).await.unwrap().unwrap();

    assert!(
        second > first,
        "second={second} must be after first={first}"
    );
}

/// Revocation is per account. Signing one driver out must not touch anyone
/// else — the bug that would turn a support action into an outage.
#[tokio::test]
async fn revoking_one_driver_leaves_others_alone() {
    let db = connect().await;
    let redis = connect_redis().await;
    let revoked = seed_driver(&db).await;
    let untouched = seed_driver(&db).await;

    revoke_sessions(&db, &redis, &revoked).await.unwrap();

    assert!(tokens_valid_from(&db, &redis, &revoked).await.unwrap().is_some());
    assert_eq!(
        tokens_valid_from(&db, &redis, &untouched).await.unwrap(),
        None,
        "another driver's session must be untouched"
    );
}

/// Revoking an id that does not exist is a no-op rather than an error, and must
/// not leave a cache entry answering for a row that is not there.
#[tokio::test]
async fn revoking_an_unknown_profile_is_a_no_op() {
    let db = connect().await;
    let redis = connect_redis().await;
    let ghost = ulid_string();

    revoke_sessions(&db, &redis, &ghost).await.unwrap();

    assert_eq!(tokens_valid_from(&db, &redis, &ghost).await.unwrap(), None);
}

/// Postgres is what survives a Redis flush. If the cache is wiped the answer
/// must still be correct, or a restart would silently un-revoke everyone.
#[tokio::test]
async fn the_answer_survives_losing_the_cache() {
    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;

    revoke_sessions(&db, &redis, &driver).await.unwrap();
    let before = tokens_valid_from(&db, &redis, &driver).await.unwrap();

    // Drop just this key, the way an eviction or a partial flush would.
    redis
        .delete_key(&format!("auth:valid_from:{driver}"))
        .await
        .expect("drop the cache entry");

    assert_eq!(
        tokens_valid_from(&db, &redis, &driver).await.unwrap(),
        before,
        "the durable record must still answer once the cache is gone"
    );
}

/// Regression: the epoch is truncated to whole seconds, like `iat`. It used to
/// be rounded, so a revocation in the second half of a second revoked a token
/// minted later in that same second (the logout-then-login case).
#[tokio::test]
async fn the_epoch_is_truncated_not_rounded() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let db = connect().await;
    let redis = connect_redis().await;
    let driver = seed_driver(&db).await;
    let second = now_secs() - 3_600;
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE profile SET tokens_valid_from = to_timestamp($2) WHERE id = $1",
            vec![driver.clone().into(), (second as f64 + 0.9).into()],
        ))
        .await
        .unwrap();

    let valid_from =
        tokens_valid_from(&db, &redis, &driver).await.unwrap().unwrap();
    assert_eq!(valid_from, second);
    assert!(
        !is_revoked(second, valid_from),
        "a token from that same second survives"
    );
    assert!(is_revoked(second - 1, valid_from));
}
