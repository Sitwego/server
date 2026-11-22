//! Making a JWT stop working before it expires.
//!
//! Tokens live 90 days and carry no server-side state, so until this existed
//! logging out did not log anybody out, revoking an activation left full read
//! access to profile PII and earnings for the rest of the token's life, and a
//! stolen handset could not be cut off at all — the only lever was rotating
//! `JWT_SECRETE_KEY`, which signs out the entire fleet.
//!
//! The check is `iat < tokens_valid_from`. Every token already carries `iat`,
//! so this revokes the ~90 days of tokens already in circulation rather than
//! only ones issued from here on. See the migration for why an epoch beats a
//! `jti` denylist here.
//!
//! ## Cost
//!
//! One Redis GET on every authenticated request, and a Postgres read only on a
//! cache miss. That is proportionate: the rate limiter already does Redis work
//! on the same requests. The cache lives in Redis rather than in-process
//! precisely so a revocation lands on every API instance at once — a per-process
//! cache would leave other instances honouring a cut session until their entry
//! aged out.

use std::sync::Arc;

use db_store::Database;
use redis_store::RedisConnectionPool;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement, Value};
use utils::Result;

/// How long a lookup is cached. Only a memory bound, not a correctness one:
/// revoking writes through to Redis, so a cut session is refused everywhere
/// immediately rather than after this elapses.
const CACHE_TTL_SECS: i64 = 300;

/// Sentinel for "this account has never been revoked", so the common case is
/// answered from cache instead of re-reading Postgres every five minutes for
/// every driver.
const NEVER_REVOKED: i64 = 0;

fn cache_key(profile_id: &str) -> String {
    format!("auth:valid_from:{profile_id}")
}

/// Whether a token minted at `iat` has been revoked.
///
/// Pure, and separated from the lookup so the boundary condition is testable
/// without a database. A token issued in the same second as the revocation
/// survives — deliberately: logging out and immediately logging back in must
/// not invalidate the token the login just handed over.
pub fn is_revoked(iat: i64, valid_from: i64) -> bool {
    iat < valid_from
}

#[derive(Debug, FromQueryResult)]
struct ValidFromRow {
    valid_from: Option<i64>,
}

/// Reads the revocation epoch straight from Postgres, bypassing the cache.
async fn valid_from_from_db(
    db: &Database,
    profile_id: &str,
) -> Result<Option<i64>> {
    let row = ValidFromRow::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        // EXTRACT gives seconds since the epoch, the same unit as `iat`, so the
        // comparison never depends on how a timestamp is decoded in Rust.
        // FLOOR, not a bare `::BIGINT` cast: the cast ROUNDS, so a revocation
        // at hh:mm:ss.7 became ss+1 and revoked a token minted later in that
        // same second, exactly the logout-then-login case `is_revoked` keeps.
        r#"
        SELECT FLOOR(EXTRACT(EPOCH FROM tokens_valid_from))::BIGINT AS valid_from
          FROM profile
         WHERE id = $1
        "#,
        vec![Value::String(Some(Box::new(profile_id.to_string())))],
    ))
    .one(db.conn())
    .await?;

    Ok(row.and_then(|r| r.valid_from))
}

/// The instant before which this account's tokens are no longer valid.
///
/// Returns `None` when the account has never been revoked, which is every
/// account until something revokes one.
///
/// Redis first, Postgres on a miss. A Redis failure is not fatal — it falls
/// through to Postgres — and a Postgres failure propagates for the caller to
/// decide about.
pub async fn tokens_valid_from(
    db: &Database,
    redis: &Arc<RedisConnectionPool>,
    profile_id: &str,
) -> Result<Option<i64>> {
    let key = cache_key(profile_id);

    if let Ok(Some(cached)) = redis.get_key_as_str(&key).await
        && let Ok(secs) = cached.parse::<i64>()
    {
        return Ok((secs != NEVER_REVOKED).then_some(secs));
    }

    let from_db = valid_from_from_db(db, profile_id).await?;

    // Cache the negative answer too. Without it every request from every driver
    // who has never been revoked — which is all of them — would read Postgres.
    let to_cache = from_db.unwrap_or(NEVER_REVOKED);
    let _ = redis
        .set_key_as_str(&key, &to_cache.to_string(), CACHE_TTL_SECS as u32)
        .await;

    Ok(from_db)
}

/// Cuts every session this account currently holds.
///
/// Writes Postgres first and Redis second, in that order on purpose: Postgres
/// is what survives a Redis flush, and a cache write that lands before a failed
/// database write would revoke a session that the durable record says is still
/// valid.
///
/// The cache write is best-effort. If it fails the revocation still holds — the
/// stale entry expires within `CACHE_TTL_SECS` and the next read comes from
/// Postgres.
pub async fn revoke_sessions(
    db: &Database,
    redis: &Arc<RedisConnectionPool>,
    profile_id: &str,
) -> Result<()> {
    let updated = db
        .conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE profile SET tokens_valid_from = NOW() WHERE id = $1",
            vec![Value::String(Some(Box::new(profile_id.to_string())))],
        ))
        .await?;

    if updated.rows_affected() == 0 {
        // No such profile. Nothing to revoke, and nothing to cache either —
        // caching a value here would answer for a row that does not exist.
        return Ok(());
    }

    let now = valid_from_from_db(db, profile_id).await?.unwrap_or_default();
    let _ = redis
        .set_key_as_str(
            &cache_key(profile_id),
            &now.to_string(),
            CACHE_TTL_SECS as u32,
        )
        .await;

    tracing::info!(
        "tag=sessions_revoked profile_id={profile_id} valid_from={now}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_revoked;

    #[test]
    fn a_token_from_before_the_cut_is_revoked() {
        assert!(is_revoked(100, 200));
    }

    #[test]
    fn a_token_from_after_the_cut_survives() {
        assert!(!is_revoked(300, 200));
    }

    /// The boundary that matters: logging out sets the epoch to now, and the
    /// login that immediately follows mints a token in the same second. If that
    /// counted as revoked, a driver could never log back in within a second of
    /// logging out.
    #[test]
    fn a_token_from_the_same_second_survives() {
        assert!(!is_revoked(200, 200));
    }
}
