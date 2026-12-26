//! What Standby alerts led to. The cohort is every request that ran out of
//! drivers in the period, each counted once, by its first check. `live` and
//! `dry_run` requests are kept apart: comparing them is an observation about
//! different days, not an experiment.

use chrono::{DateTime, TimeDelta, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, FromQueryResult, Value};
use serde::Serialize;

use super::safety::{db_err, stmt};

#[derive(Debug, Clone)]
pub struct Scope {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub area_id: Option<String>,
    pub vehicle_category: Option<String>,
}

impl Scope {
    fn values(&self) -> Vec<Value> {
        vec![
            self.start.into(),
            self.end.into(),
            self.area_id.clone().into(),
            self.vehicle_category.clone().into(),
        ]
    }
}

/// `cohort`: one row per request. `sent`: the alerts that went out for them,
/// or may have.
const COHORT: &str = "\
    WITH cohort AS ( \
        SELECT c.*, b.requested_at, b.accepted_at, b.accepted_driver_id, \
            b.end_state, b.cancelled_by \
        FROM standby_checks c \
        LEFT JOIN LATERAL ( \
            SELECT * FROM ride_booking_attempts \
            WHERE ride_id = c.request_id AND requested_at <= c.checked_at \
            ORDER BY requested_at DESC, id DESC LIMIT 1 \
        ) b ON TRUE \
        WHERE c.batch = 1 AND c.checked_at >= $1 AND c.checked_at < $2 \
          AND ($3::text IS NULL OR c.area_id = $3) \
          AND ($4::text IS NULL \
               OR $4 = ANY(string_to_array(c.vehicle_categories, ','))) \
    ), sent AS ( \
        SELECT l.* FROM standby_alerts l \
        WHERE l.mode = 'live' AND l.result IN ('accepted', 'unknown') \
          AND l.request_id IN (SELECT request_id FROM cohort) \
    ) ";

#[derive(Debug, Clone, PartialEq, Serialize, FromQueryResult)]
pub struct Requests {
    pub mode: String,
    pub requests: i64,
    /// Nobody had been offered it before it ran out of drivers.
    pub no_supply_at_first: i64,
    /// At least one alert went out for it.
    pub alerted: i64,
    pub accepted: i64,
    pub completed: i64,
    pub cancelled_by_rider: i64,
    /// From booking to acceptance, for the accepted ones.
    pub median_secs_to_accept: Option<f64>,
    /// Dispatch offered it to a driver who was alerted for it.
    pub offered_to_alerted: i64,
    /// Such a driver accepted, before the search was due to end.
    pub accepted_by_alerted: i64,
    pub completed_by_alerted: i64,
    /// The first completed ride ever for that driver.
    pub first_rides: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromQueryResult)]
pub struct Count {
    pub mode: String,
    pub reason: String,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, FromQueryResult)]
pub struct Recipients {
    /// Alerts that went out, or may have.
    pub alerts: i64,
    pub drivers: i64,
    pub opened: i64,
    /// Drivers who went online within five minutes of an alert.
    pub went_online: i64,
    /// Time those shifts spent waiting for a ride.
    pub idle_minutes: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromQueryResult)]
pub struct Drivers {
    /// On Standby now, for this area if one is chosen.
    pub on_standby_now: i64,
    /// Turned it off themselves in the period and haven't turned it on since.
    pub opted_out: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub requests: Vec<Requests>,
    /// What the first look at each request came to.
    pub outcomes: Vec<Count>,
    /// Why drivers on Standby were left out, once per request and driver.
    pub held_back: Vec<Count>,
    /// What became of each alert that was chosen.
    pub sends: Vec<Count>,
    pub recipients: Recipients,
    pub drivers: Drivers,
}

pub async fn report(db: &Database, scope: &Scope) -> Result<Report, AppError> {
    let requests = all(
        db,
        "SELECT mode, COUNT(*) AS requests, \
             COUNT(*) FILTER (WHERE NOT after_declines) \
                 AS no_supply_at_first, \
             COUNT(*) FILTER (WHERE EXISTS (SELECT 1 FROM sent s \
                 WHERE s.request_id = c.request_id)) AS alerted, \
             COUNT(accepted_at) AS accepted, \
             COUNT(*) FILTER (WHERE end_state = 'completed') AS completed, \
             COUNT(*) FILTER (WHERE end_state LIKE 'cancelled%' \
                 AND cancelled_by = 'customer') AS cancelled_by_rider, \
             (PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY \
                 EXTRACT(EPOCH FROM accepted_at - requested_at)))::float8 \
                 AS median_secs_to_accept, \
             COUNT(*) FILTER (WHERE EXISTS (SELECT 1 FROM sent s \
                 WHERE s.request_id = c.request_id \
                   AND s.offered_at IS NOT NULL)) AS offered_to_alerted, \
             COUNT(*) FILTER (WHERE by_alerted) AS accepted_by_alerted, \
             COUNT(*) FILTER (WHERE by_alerted \
                 AND end_state = 'completed') AS completed_by_alerted, \
             COUNT(*) FILTER (WHERE by_alerted AND end_state = 'completed' \
                 AND NOT EXISTS (SELECT 1 FROM ride r \
                     WHERE r.driver_id = c.accepted_driver_id \
                       AND r.id <> c.request_id \
                       AND r.trip_end_time < c.accepted_at)) AS first_rides \
         FROM (SELECT cohort.*, EXISTS (SELECT 1 FROM sent s \
                   WHERE s.request_id = cohort.request_id \
                     AND s.driver_id = cohort.accepted_driver_id \
                     AND cohort.accepted_at <= s.expires_at) AS by_alerted \
               FROM cohort) c \
         GROUP BY mode ORDER BY mode",
        scope,
    )
    .await?;
    let outcomes = all(
        db,
        "SELECT mode, outcome AS reason, COUNT(*) AS count FROM cohort \
         GROUP BY 1, 2 ORDER BY 1, 3 DESC, 2",
        scope,
    )
    .await?;
    let held_back = all(
        db,
        "SELECT mode, r.key AS reason, SUM(r.value::bigint)::bigint AS count \
         FROM cohort, jsonb_each_text(held_back) r \
         GROUP BY 1, 2 ORDER BY 1, 3 DESC, 2",
        scope,
    )
    .await?;
    let sends = all(
        db,
        "SELECT mode, CONCAT_WS(': ', COALESCE(result, \
                 CASE mode WHEN 'dry_run' THEN 'would send' \
                           ELSE 'not finished' END), detail) AS reason, \
             COUNT(*) AS count \
         FROM standby_alerts \
         WHERE request_id IN (SELECT request_id FROM cohort) \
         GROUP BY 1, 2 ORDER BY 1, 3 DESC, 2",
        scope,
    )
    .await?;
    let mut recipients: Vec<Recipients> = all(
        db,
        "SELECT COUNT(*) AS alerts, COUNT(DISTINCT s.driver_id) AS drivers, \
             COUNT(s.opened_at) AS opened, \
             COUNT(DISTINCT o.driver_id) AS went_online, \
             (SELECT COALESCE(SUM(EXTRACT(EPOCH FROM \
                      COALESCE(i.ended_at, NOW()) - i.started_at)), 0) / 60 \
              FROM driver_activity_intervals i \
              WHERE i.state = 'AVAILABLE' AND i.session_id = ANY( \
                  ARRAY_AGG(o.id) FILTER (WHERE o.id IS NOT NULL)) \
             )::float8 AS idle_minutes \
         FROM sent s \
         LEFT JOIN LATERAL ( \
             SELECT id, driver_id FROM driver_online_sessions \
             WHERE driver_id = s.driver_id AND started_at >= s.sent_at \
               AND started_at <= s.sent_at + INTERVAL '5 minutes' \
             ORDER BY started_at LIMIT 1 \
         ) o ON TRUE",
        scope,
    )
    .await?;
    let mut drivers: Vec<Drivers> = all(
        db,
        "SELECT COUNT(*) FILTER (WHERE enabled) AS on_standby_now, \
             COUNT(*) FILTER (WHERE off_reason = 'driver' \
                 AND first_enabled_at IS NOT NULL \
                 AND updated_at >= $1 AND updated_at < $2) AS opted_out \
         FROM driver_standby s \
         WHERE $3::text IS NULL OR EXISTS (SELECT 1 FROM driver_standby_areas \
             WHERE driver_id = s.driver_id AND area_id = $3)",
        scope,
    )
    .await?;
    let missing = || AppError::DatabaseError("no totals".into());
    Ok(Report {
        requests,
        outcomes,
        held_back,
        sends,
        recipients: recipients.pop().ok_or_else(missing)?,
        drivers: drivers.pop().ok_or_else(missing)?,
    })
}

async fn all<T: FromQueryResult>(
    db: &Database,
    sql: &str,
    scope: &Scope,
) -> Result<Vec<T>, AppError> {
    T::find_by_statement(stmt(&format!("{COHORT}{sql}"), scope.values()))
        .all(db.conn())
        .await
        .map_err(db_err)
}

/// Drivers a one-time invitation to set Standby up could be for: activated,
/// worked before, not online for a week, and never answered Standby.
///
/// SitWeGo records no permission to contact drivers about anything but their
/// rides and account, so none of these can be messaged on the strength of this
/// count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromQueryResult)]
pub struct Audience {
    pub drivers: i64,
    /// Of them, those whose phone could show a notification.
    pub with_push: i64,
}

pub async fn invitation_audience(
    db: &Database,
    now: DateTime<Utc>,
) -> Result<Audience, AppError> {
    let row = db
        .conn()
        .query_one(stmt(
            "SELECT COUNT(*) AS drivers, \
                 COUNT(*) FILTER (WHERE p.push_permission \
                     AND COALESCE(btrim(p.device_token), '') <> '') \
                     AS with_push \
             FROM driver d JOIN profile p ON p.id = d.id \
             WHERE d.activated \
               AND COALESCE((SELECT bool_and(is_plan_active) \
                   FROM subscriptions WHERE driver_id = d.id), TRUE) \
               AND (SELECT MAX(COALESCE(ended_at, 'infinity')) \
                    FROM driver_online_sessions \
                    WHERE driver_id = d.id) < $1 \
               AND NOT EXISTS (SELECT 1 FROM ride_requests \
                   WHERE driver_id = d.id \
                     AND request_status IN ('Accepted', 'Arrived', \
                         'Waitingforrider', 'Inprogress')) \
               AND NOT EXISTS (SELECT 1 FROM driver_standby s \
                   WHERE s.driver_id = d.id \
                     AND (s.first_enabled_at IS NOT NULL \
                          OR s.declined_at IS NOT NULL))",
            vec![(now - TimeDelta::days(7)).into()],
        ))
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DatabaseError("no audience".into()))?;
    Audience::from_query_result(&row, "").map_err(db_err)
}
