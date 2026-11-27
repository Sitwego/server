//! Driver safety numbers, with what each rate is divided by stated in it.
//!
//! Counts cases received in the window, drills excluded. A trip-linked rate
//! is per started trip; cases outside a trip have no such denominator and are
//! only ever counted.

use chrono::{DateTime, FixedOffset};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::FromQueryResult;
use serde::Serialize;

use super::safety::{db_err, stmt};

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct CaseNumbers {
    pub received: i64,
    pub sos: i64,
    pub reports: i64,
    pub delayed: i64,
    pub trip_linked: i64,
    pub off_trip: i64,
    pub acknowledged: i64,
    pub unacknowledged: i64,
    pub resolved: i64,
    /// Cases re-opened at least once.
    pub reopened: i64,
    pub escalated: i64,
    pub false_alarms: i64,
    /// Seconds between the driver acting and us receiving it. Large values
    /// are time offline.
    pub receipt_s_median: Option<f64>,
    pub receipt_s_p90: Option<f64>,
    /// Seconds from receipt to the first acknowledgement.
    pub ack_s_median: Option<f64>,
    pub ack_s_p90: Option<f64>,
    pub critical_ack_s_median: Option<f64>,
    pub critical_ack_s_p90: Option<f64>,
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct DeliveryNumbers {
    pub pages_sent: i64,
    pub pages_failed: i64,
    pub pages_answered: i64,
    pub pages_unanswered: i64,
    /// Submissions that took the app more than one try. Those that never
    /// arrived are known only to the phones holding them.
    pub submissions_retried: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Metrics {
    pub from: DateTime<FixedOffset>,
    pub to: DateTime<FixedOffset>,
    pub cases: CaseNumbers,
    pub delivery: DeliveryNumbers,
    /// The denominator of the rate below.
    pub started_trips: i64,
    /// `None` when no trip started: there is nothing to divide by.
    pub trip_linked_per_1000_started_trips: Option<f64>,
}

pub async fn metrics(
    db: &Database,
    from: DateTime<FixedOffset>,
    to: DateTime<FixedOffset>,
) -> Result<Metrics, AppError> {
    let none = || AppError::InternalError("metrics returned no row".into());
    // The first acknowledgement ever, from the timeline: the column on the
    // case is cleared when it is re-opened.
    let cases = CaseNumbers::find_by_statement(stmt(
        "WITH c AS ( \
            SELECT c.*, ( \
                SELECT MIN(e.created_at) FROM safety_case_events e \
                WHERE e.case_id = c.id AND e.actor_type = 'admin' \
                  AND e.kind IN ('ack', 'investigating', 'action', 'resolved') \
            ) AS first_ack \
            FROM safety_cases c \
            WHERE c.received_at >= $1 AND c.received_at < $2 AND NOT c.is_drill \
         ), t AS ( \
            SELECT *, EXTRACT(EPOCH FROM (first_ack - received_at))::float8 \
                        AS ack_s, \
                GREATEST(0, EXTRACT(EPOCH FROM \
                    (received_at - triggered_at)))::float8 AS receipt_s \
            FROM c \
         ) \
         SELECT COUNT(*) AS received, \
            COUNT(*) FILTER (WHERE kind = 'sos') AS sos, \
            COUNT(*) FILTER (WHERE kind = 'report') AS reports, \
            COUNT(*) FILTER (WHERE delayed) AS delayed, \
            COUNT(*) FILTER (WHERE ride_id IS NOT NULL) AS trip_linked, \
            COUNT(*) FILTER (WHERE ride_id IS NULL) AS off_trip, \
            COUNT(first_ack) AS acknowledged, \
            COUNT(*) FILTER (WHERE first_ack IS NULL) AS unacknowledged, \
            COUNT(*) FILTER (WHERE status = 'resolved') AS resolved, \
            COUNT(*) FILTER (WHERE reopen_count > 0) AS reopened, \
            COUNT(*) FILTER (WHERE escalation_level > 0) AS escalated, \
            COUNT(*) FILTER (WHERE outcome = 'false_alarm') AS false_alarms, \
            PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY receipt_s) \
                AS receipt_s_median, \
            PERCENTILE_CONT(0.9) WITHIN GROUP (ORDER BY receipt_s) \
                AS receipt_s_p90, \
            PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY ack_s) AS ack_s_median, \
            PERCENTILE_CONT(0.9) WITHIN GROUP (ORDER BY ack_s) AS ack_s_p90, \
            PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY ack_s) \
                FILTER (WHERE severity = 'critical') AS critical_ack_s_median, \
            PERCENTILE_CONT(0.9) WITHIN GROUP (ORDER BY ack_s) \
                FILTER (WHERE severity = 'critical') AS critical_ack_s_p90 \
         FROM t",
        vec![from.into(), to.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)?
    .ok_or_else(none)?;

    let delivery = DeliveryNumbers::find_by_statement(stmt(
        "SELECT \
            COUNT(*) FILTER (WHERE e.kind = 'paged') AS pages_sent, \
            COUNT(*) FILTER (WHERE e.kind = 'page_failed') AS pages_failed, \
            COUNT(*) FILTER (WHERE e.kind = 'page_answered') \
                AS pages_answered, \
            COUNT(*) FILTER (WHERE e.kind = 'page_unanswered') \
                AS pages_unanswered, \
            COUNT(*) FILTER (WHERE e.actor_type = 'driver' \
                AND (e.data->>'attempts')::int > 1) AS submissions_retried \
         FROM safety_case_events e \
         JOIN safety_cases c ON c.id = e.case_id AND NOT c.is_drill \
         WHERE e.created_at >= $1 AND e.created_at < $2",
        vec![from.into(), to.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)?
    .ok_or_else(none)?;

    #[derive(FromQueryResult)]
    struct Trips {
        n: i64,
    }
    let started_trips = Trips::find_by_statement(stmt(
        "SELECT COUNT(*) AS n FROM ride \
         WHERE trip_start_time >= $1 AND trip_start_time < $2",
        vec![from.into(), to.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)?
    .ok_or_else(none)?
    .n;

    Ok(Metrics {
        from,
        to,
        trip_linked_per_1000_started_trips: (started_trips > 0)
            .then(|| cases.trip_linked as f64 * 1000.0 / started_trips as f64),
        cases,
        delivery,
        started_trips,
    })
}
