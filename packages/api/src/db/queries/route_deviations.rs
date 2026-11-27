//! Confirmed route deviations (`ride_route_deviations`). See
//! `tracking::route_deviation` for when one is confirmed and ends.

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, FromQueryResult};
use serde::Serialize;
use utils::gen_strings::ulid_string;

use super::safety::{db_err, stmt};
use crate::tracking::route_deviation::Run;

pub struct NewDeviation<'a> {
    pub ride_id: &'a str,
    pub driver_id: &'a str,
    pub customer_id: &'a str,
    pub run: &'a Run,
}

/// Writes the trip's open deviation. `None` if it already has one: two
/// location updates raced, and the other wrote it.
pub async fn open(
    db: &Database,
    d: &NewDeviation<'_>,
) -> Result<Option<String>, AppError> {
    #[derive(FromQueryResult)]
    struct Id {
        id: String,
    }
    let row = db
        .conn()
        .query_one(stmt(
            "INSERT INTO ride_route_deviations \
               (id, ride_id, driver_id, customer_id, started_at, last_off_at, \
                max_distance_m, start_lat, start_lng, max_lat, max_lng) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
             ON CONFLICT (ride_id) WHERE ended_at IS NULL DO NOTHING \
             RETURNING id",
            vec![
                ulid_string().into(),
                d.ride_id.into(),
                d.driver_id.into(),
                d.customer_id.into(),
                d.run.started_at.into(),
                d.run.last_off_at.into(),
                (d.run.max_m as f32).into(),
                d.run.start.1.into(),
                d.run.start.0.into(),
                d.run.max_pos.1.into(),
                d.run.max_pos.0.into(),
            ],
        ))
        .await
        .map_err(db_err)?;
    row.map(|r| Id::from_query_result(&r, "").map(|i| i.id))
        .transpose()
        .map_err(db_err)
}

/// Moves the open deviation's latest time and furthest point on. Never back.
pub async fn grow(
    db: &Database,
    ride_id: &str,
    run: &Run,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE ride_route_deviations SET \
               last_off_at = GREATEST(last_off_at, $2), \
               max_lat = CASE WHEN $3 > max_distance_m THEN $4 ELSE max_lat END, \
               max_lng = CASE WHEN $3 > max_distance_m THEN $5 ELSE max_lng END, \
               max_distance_m = GREATEST(max_distance_m, $3) \
             WHERE ride_id = $1 AND ended_at IS NULL",
            vec![
                ride_id.into(),
                run.last_off_at.into(),
                (run.max_m as f32).into(),
                run.max_pos.1.into(),
                run.max_pos.0.into(),
            ],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    BackOnRoute,
    RideEnded,
}

impl EndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BackOnRoute => "back_on_route",
            Self::RideEnded => "ride_ended",
        }
    }
}

/// Closes the trip's open deviation, if it has one.
pub async fn end(
    db: &Database,
    ride_id: &str,
    at: DateTime<Utc>,
    reason: EndReason,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE ride_route_deviations \
             SET ended_at = GREATEST($2, started_at), end_reason = $3 \
             WHERE ride_id = $1 AND ended_at IS NULL",
            vec![ride_id.into(), at.into(), reason.as_str().into()],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}

/// Closes deviations on trips no longer in progress (completed, cancelled,
/// or never seen again), as of the last fix known to be off the route.
pub async fn close_finished_rides(db: &Database) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE ride_route_deviations d \
             SET ended_at = d.last_off_at, end_reason = 'ride_ended' \
             FROM ride_requests r \
             WHERE r.id = d.ride_id AND d.ended_at IS NULL \
               AND r.request_status <> 'Inprogress'",
            vec![],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}

/// Marks the rider as told about this deviation, unless they have already
/// been told `max` times on this trip. `true`: send the push.
pub async fn claim_rider_notice(
    db: &Database,
    id: &str,
    ride_id: &str,
    max: i64,
) -> Result<bool, AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE ride_route_deviations SET rider_notified_at = NOW() \
             WHERE id = $1 AND rider_notified_at IS NULL \
               AND (SELECT COUNT(*) FROM ride_route_deviations \
                    WHERE ride_id = $2 AND rider_notified_at IS NOT NULL) < $3",
            vec![id.into(), ride_id.into(), max.into()],
        ))
        .await
        .map(|r| r.rows_affected() == 1)
        .map_err(db_err)
}

/// A deviation as an agent sees it. Positions are rounded to about a
/// kilometre, as on a safety case.
#[derive(Debug, Clone, Serialize, FromQueryResult)]
pub struct DeviationRow {
    pub id: String,
    pub ride_id: String,
    pub driver_id: String,
    pub driver_name: Option<String>,
    pub customer_id: String,
    pub ride_status: String,
    pub started_at: DateTime<FixedOffset>,
    pub confirmed_at: DateTime<FixedOffset>,
    pub last_off_at: DateTime<FixedOffset>,
    pub ended_at: Option<DateTime<FixedOffset>>,
    pub end_reason: Option<String>,
    pub max_distance_m: f32,
    /// Off the route this long so far, or in all.
    pub duration_s: i64,
    pub rider_notified_at: Option<DateTime<FixedOffset>>,
    pub start_area_lat: Option<f64>,
    pub start_area_lng: Option<f64>,
    pub max_area_lat: Option<f64>,
    pub max_area_lng: Option<f64>,
}

const ROW: &str = "SELECT d.id, d.ride_id, d.driver_id, \
       p.first_name || ' ' || LEFT(p.last_name, 1) || '.' AS driver_name, \
       d.customer_id, r.request_status::text AS ride_status, \
       d.started_at, d.confirmed_at, d.last_off_at, d.ended_at, d.end_reason, \
       d.max_distance_m, \
       EXTRACT(EPOCH FROM (COALESCE(d.ended_at, d.last_off_at) - d.started_at))::bigint \
         AS duration_s, \
       d.rider_notified_at, \
       ROUND(d.start_lat::numeric, 2)::float8 AS start_area_lat, \
       ROUND(d.start_lng::numeric, 2)::float8 AS start_area_lng, \
       ROUND(d.max_lat::numeric, 2)::float8 AS max_area_lat, \
       ROUND(d.max_lng::numeric, 2)::float8 AS max_area_lng \
     FROM ride_route_deviations d \
     JOIN ride_requests r ON r.id = d.ride_id \
     LEFT JOIN profile p ON p.id = d.driver_id";

/// Open deviations first, then the latest.
pub async fn list(
    db: &Database,
    open_only: bool,
    limit: u64,
) -> Result<Vec<DeviationRow>, AppError> {
    let rows = db
        .conn()
        .query_all(stmt(
            &format!(
                "{ROW} WHERE (NOT $1 OR d.ended_at IS NULL) \
                 ORDER BY (d.ended_at IS NOT NULL), d.started_at DESC LIMIT $2"
            ),
            vec![open_only.into(), (limit.clamp(1, 500) as i64).into()],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|r| DeviationRow::from_query_result(r, "").map_err(db_err))
        .collect()
}

/// Every deviation on one trip, oldest first.
pub async fn for_ride(
    db: &Database,
    ride_id: &str,
) -> Result<Vec<DeviationRow>, AppError> {
    let rows = db
        .conn()
        .query_all(stmt(
            &format!("{ROW} WHERE d.ride_id = $1 ORDER BY d.started_at"),
            vec![ride_id.into()],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|r| DeviationRow::from_query_result(r, "").map_err(db_err))
        .collect()
}
