//! Share my trip links (`trip_shares`). See `safety::share`.

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, FromQueryResult};
use serde::Serialize;
use utils::gen_strings::ulid_string;

use super::safety::{db_err, stmt};

/// Ride statuses a link can be made for and viewed in.
pub const LIVE_STATUSES: &str =
    "('Accepted', 'Arrived', 'Waitingforrider', 'Inprogress')";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created {
        id: String,
        expires_at: DateTime<Utc>,
    },
    /// Not this driver's trip, or the trip is not live.
    NoLiveTrip,
    /// Already `max_active` live links on this trip.
    TooMany,
}

/// Makes a link for the driver's live trip. The caller made the token and
/// passes its hash; `ride_id` `None` means the driver's current trip.
pub async fn create(
    db: &Database,
    driver_id: &str,
    ride_id: Option<&str>,
    token_hash: &str,
    lifetime_secs: i64,
    max_active: i64,
) -> Result<CreateOutcome, AppError> {
    #[derive(FromQueryResult)]
    struct Made {
        id: Option<String>,
        expires_at: Option<DateTime<FixedOffset>>,
        found: bool,
    }
    // One statement: find the live trip, count its live links, insert.
    let row = db
        .conn()
        .query_one(stmt(
            &format!(
                "WITH trip AS ( \
                   SELECT id FROM ride_requests \
                   WHERE driver_id = $1 AND request_status::text IN {LIVE_STATUSES} \
                     AND ($2::text IS NULL OR id = $2) \
                   ORDER BY updated_at DESC LIMIT 1 \
                 ), live AS ( \
                   SELECT COUNT(*) AS n FROM trip_shares s, trip \
                   WHERE s.ride_id = trip.id AND s.revoked_at IS NULL \
                     AND s.expires_at > NOW() \
                 ), made AS ( \
                   INSERT INTO trip_shares (id, ride_id, driver_id, token_hash, expires_at) \
                   SELECT $3, trip.id, $1, $4, NOW() + make_interval(secs => $5::float8) \
                   FROM trip, live WHERE live.n < $6 \
                   RETURNING id, expires_at \
                 ) \
                 SELECT (SELECT id FROM made) AS id, \
                        (SELECT expires_at FROM made) AS expires_at, \
                        EXISTS (SELECT 1 FROM trip) AS found"
            ),
            vec![
                driver_id.into(),
                ride_id.map(str::to_owned).into(),
                ulid_string().into(),
                token_hash.into(),
                (lifetime_secs as f64).into(),
                max_active.into(),
            ],
        ))
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::InternalError("no row".into()))?;
    let made = Made::from_query_result(&row, "").map_err(db_err)?;
    Ok(match (made.id, made.expires_at) {
        (Some(id), Some(at)) => CreateOutcome::Created {
            id,
            expires_at: at.with_timezone(&Utc),
        },
        _ if !made.found => CreateOutcome::NoLiveTrip,
        _ => CreateOutcome::TooMany,
    })
}

/// A link as its driver sees it. Never the token.
#[derive(Debug, Clone, Serialize, FromQueryResult)]
pub struct ShareRow {
    pub share_id: String,
    pub ride_id: String,
    pub created_at: DateTime<FixedOffset>,
    pub expires_at: DateTime<FixedOffset>,
    pub views: i32,
    pub last_viewed_at: Option<DateTime<FixedOffset>>,
}

/// The driver's links that still work.
pub async fn live_for_driver(
    db: &Database,
    driver_id: &str,
) -> Result<Vec<ShareRow>, AppError> {
    let rows = db
        .conn()
        .query_all(stmt(
            "SELECT id AS share_id, ride_id, created_at, expires_at, views, last_viewed_at \
             FROM trip_shares \
             WHERE driver_id = $1 AND revoked_at IS NULL AND expires_at > NOW() \
             ORDER BY created_at DESC",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|r| ShareRow::from_query_result(r, "").map_err(db_err))
        .collect()
}

/// The driver stops a link. `false` if it is not theirs or already over.
pub async fn revoke_by_driver(
    db: &Database,
    driver_id: &str,
    share_id: &str,
) -> Result<bool, AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE trip_shares SET revoked_at = NOW(), revoke_reason = 'driver' \
             WHERE id = $1 AND driver_id = $2 AND revoked_at IS NULL",
            vec![share_id.into(), driver_id.into()],
        ))
        .await
        .map(|r| r.rows_affected() == 1)
        .map_err(db_err)
}

/// Whether the link is this driver's, live or not.
pub async fn belongs_to(
    db: &Database,
    driver_id: &str,
    share_id: &str,
) -> Result<bool, AppError> {
    db.conn()
        .query_one(stmt(
            "SELECT 1 AS one FROM trip_shares WHERE id = $1 AND driver_id = $2",
            vec![share_id.into(), driver_id.into()],
        ))
        .await
        .map(|r| r.is_some())
        .map_err(db_err)
}

/// A link a viewer may follow, with what is needed to show it.
#[derive(Debug, Clone, FromQueryResult)]
pub struct Viewable {
    pub ride_id: String,
    pub expires_at: DateTime<FixedOffset>,
    /// The trip is still live and still this driver's.
    pub trip_live: bool,
}

/// Looks a token's hash up and counts the view. `None`: unknown, expired or
/// revoked, all alike. A trip that ended or changed driver revokes every link
/// on it, and also answers `None`.
pub async fn open(
    db: &Database,
    token_hash: &str,
) -> Result<Option<Viewable>, AppError> {
    let row = db
        .conn()
        .query_one(stmt(
            &format!(
                "UPDATE trip_shares s SET views = s.views + 1, last_viewed_at = NOW() \
                 FROM ride_requests r \
                 WHERE s.token_hash = $1 AND s.revoked_at IS NULL \
                   AND s.expires_at > NOW() AND r.id = s.ride_id \
                 RETURNING s.ride_id, s.expires_at, \
                   (r.driver_id = s.driver_id \
                    AND r.request_status::text IN {LIVE_STATUSES}) AS trip_live"
            ),
            vec![token_hash.into()],
        ))
        .await
        .map_err(db_err)?;
    let Some(row) = row else { return Ok(None) };
    let found = Viewable::from_query_result(&row, "").map_err(db_err)?;
    if found.trip_live {
        return Ok(Some(found));
    }
    revoke_ended(db, Some(&found.ride_id)).await?;
    Ok(None)
}

/// Revokes links on trips that ended or changed driver: one trip, or all.
pub async fn revoke_ended(
    db: &Database,
    ride_id: Option<&str>,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            &format!(
                "UPDATE trip_shares s SET revoked_at = NOW(), revoke_reason = 'ride_ended' \
                 FROM ride_requests r \
                 WHERE r.id = s.ride_id AND s.revoked_at IS NULL \
                   AND ($1::text IS NULL OR s.ride_id = $1) \
                   AND (r.driver_id <> s.driver_id \
                        OR r.request_status::text NOT IN {LIVE_STATUSES})"
            ),
            vec![ride_id.map(str::to_owned).into()],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}

/// Deletes links made more than `days` ago.
pub async fn delete_older_than(
    db: &Database,
    days: i32,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            "DELETE FROM trip_shares WHERE created_at < NOW() - make_interval(days => $1)",
            vec![days.into()],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}
