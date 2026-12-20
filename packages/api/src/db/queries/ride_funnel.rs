//! Storage for the ride funnel (`crate::ride_funnel`): deliberate searches,
//! booking attempts and their milestones, and the report's aggregates.
//!
//! Searches dedupe on their primary key in one statement, so concurrent
//! retries of one search converge on one row. The milestone writers take a
//! connection rather than `&Database` so the ride code can run them inside
//! the transaction that makes the change they record: an accept and its
//! `accepted_at` commit or roll back together.

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ConnectionTrait, DbBackend, DbErr, FromQueryResult, Statement, Value,
};

use crate::ride_funnel::{AttemptEnd, PickupArea, SearchOutcome};

fn db_err(err: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(err.to_string())
}

fn stmt(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn ts(at: DateTime<Utc>) -> Value {
    Value::ChronoDateTimeUtc(Some(Box::new(at)))
}

/// The attempt a ride id's milestones belong to: its newest. Attempts under
/// one ride id never overlap, because a resend is refused while a search for
/// that id is registered. `$1` is the ride id.
const CURRENT_ATTEMPT: &str = "(SELECT id FROM ride_booking_attempts \
     WHERE ride_id = $1 ORDER BY requested_at DESC, id DESC LIMIT 1)";

/// What recording a search's estimate call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchRecorded {
    /// First call for this search: it now counts.
    New,
    /// A retry or re-render of a search already counted.
    Repeat,
    /// The id belongs to another rider. Nothing was recorded.
    NotOwned,
}

/// The booking attempt a /send-ride-request call recorded.
#[derive(Debug, Clone, FromQueryResult)]
pub struct RecordedAttempt {
    pub id: i64,
    /// `None` when no search id was sent, or the one sent is unknown or
    /// another rider's.
    pub search_id: Option<String>,
}

/// One row of the per-search breakdown: searches in the cohort grouped by
/// where they got to by the cutoff. See `ride_funnel::report`.
#[derive(Debug, Clone, FromQueryResult)]
pub struct SearchCategoryRow {
    pub category: String,
    pub accepted: bool,
    pub cancelled_by: Option<String>,
    pub n: i64,
}

/// Booking attempts of cohort searches, grouped by state at the cutoff.
#[derive(Debug, Clone, FromQueryResult)]
pub struct AttemptStateRow {
    pub state: String,
    pub cancelled_by: Option<String>,
    pub n: i64,
}

/// Why attempts ended without completing: dispatch results and cancel
/// reasons, per attempt.
#[derive(Debug, Clone, FromQueryResult)]
pub struct EndDetailRow {
    pub state: String,
    pub detail: String,
    pub n: i64,
}

/// The cohort and cutoff every report query shares.
#[derive(Debug, Clone)]
pub struct FunnelScope {
    /// Inclusive start of the cohort window (UTC).
    pub start: DateTime<Utc>,
    /// Exclusive end of the cohort window (UTC).
    pub end: DateTime<Utc>,
    /// Milestones after this instant are not counted.
    pub cutoff: DateTime<Utc>,
    pub rider_id: Option<String>,
    /// An attempt with no outcome this long after it was requested is
    /// reported as unresolved rather than still dispatching.
    pub pending_grace_minutes: i32,
}

impl FunnelScope {
    fn values(&self) -> Vec<Value> {
        vec![
            ts(self.start),
            ts(self.end),
            ts(self.cutoff),
            Value::String(self.rider_id.clone().map(Box::new)),
            self.pending_grace_minutes.into(),
        ]
    }
}

/// Searches created in `[start, end)` and no later than the cutoff, plus
/// each linked attempt's state at the cutoff. `$1..$5` as in
/// `FunnelScope::values`.
const COHORT_CTES: &str = "\
WITH s AS (
    SELECT id, outcome FROM ride_searches
    WHERE created_at >= $1 AND created_at < $2 AND created_at <= $3
      AND ($4::text IS NULL OR rider_id = $4)
),
a AS (
    SELECT b.id, b.search_id, b.requested_at, b.cancelled_by, b.end_detail,
           (b.accepted_at IS NOT NULL AND b.accepted_at <= $3) AS accepted,
           CASE
               WHEN b.ended_at <= $3 THEN b.end_state
               WHEN b.accepted_at <= $3 THEN 'in_progress'
               WHEN b.requested_at > $3 - make_interval(mins => $5)
                   THEN 'pending_dispatch'
               ELSE 'dispatch_unresolved'
           END AS state
    FROM ride_booking_attempts b
    JOIN s ON s.id = b.search_id
    WHERE b.requested_at <= $3
)";

pub trait RideFunnelQueries {
    /// Count a search, or recognise a repeat of one. One statement, so
    /// concurrent retries of one search agree on which of them was first.
    fn record_search(
        &self,
        search_id: &str,
        rider_id: &str,
    ) -> impl Future<Output = Result<SearchRecorded, AppError>> + Send;

    /// What the search showed the rider. Only ever ranks up, so a retry that
    /// found options replaces an earlier failure and never the reverse.
    /// `unserved_area` is for a search that showed no vehicles; a retry that
    /// finds some clears it.
    fn finish_search(
        &self,
        search_id: &str,
        rider_id: &str,
        outcome: SearchOutcome,
        options_count: Option<i32>,
        unserved_area: Option<PickupArea>,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// A booking request the backend accepted for dispatch. The search link
    /// is kept only when the search is the rider's own.
    fn record_booking_attempt(
        &self,
        ride_id: &str,
        rider_id: &str,
        search_id: Option<&str>,
        vehicle_category: Option<&str>,
    ) -> impl Future<Output = Result<RecordedAttempt, AppError>> + Send;

    /// Forget an attempt whose dispatch never started.
    fn discard_booking_attempt(
        &self,
        attempt_id: i64,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// End the ride id's current attempt without an acceptance: dispatch gave
    /// up, or the search was cancelled. Never overwrites an earlier end, and
    /// never touches an accepted attempt.
    fn end_attempt_unaccepted(
        &self,
        ride_id: &str,
        end: AttemptEnd,
        detail: Option<&str>,
        cancelled_by: Option<&str>,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;

    fn funnel_tracking_started_at(
        &self,
    ) -> impl Future<Output = Result<DateTime<Utc>, AppError>> + Send;

    fn first_search_at(
        &self,
    ) -> impl Future<Output = Result<Option<DateTime<Utc>>, AppError>> + Send;

    fn funnel_search_categories(
        &self,
        scope: &FunnelScope,
    ) -> impl Future<Output = Result<Vec<SearchCategoryRow>, AppError>> + Send;

    fn funnel_attempt_states(
        &self,
        scope: &FunnelScope,
    ) -> impl Future<Output = Result<Vec<AttemptStateRow>, AppError>> + Send;

    fn funnel_end_details(
        &self,
        scope: &FunnelScope,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<EndDetailRow>, AppError>> + Send;

    /// Attempts requested in the window with no search link: older app
    /// builds, or a search id that failed validation.
    fn funnel_unattributed_attempts(
        &self,
        scope: &FunnelScope,
    ) -> impl Future<Output = Result<i64, AppError>> + Send;
}

impl RideFunnelQueries for Database {
    async fn record_search(
        &self,
        search_id: &str,
        rider_id: &str,
    ) -> Result<SearchRecorded, AppError> {
        // `xmax = 0` is true only for the row this statement inserted. The
        // WHERE on the update arm leaves another rider's row untouched, and
        // then RETURNING yields nothing.
        let row = self
            .conn()
            .query_one(stmt(
                "INSERT INTO ride_searches (id, rider_id) VALUES ($1, $2) \
                 ON CONFLICT (id) DO UPDATE \
                     SET calls = ride_searches.calls + 1, last_call_at = NOW() \
                     WHERE ride_searches.rider_id = EXCLUDED.rider_id \
                 RETURNING (xmax = 0) AS inserted",
                vec![search_id.into(), rider_id.into()],
            ))
            .await
            .map_err(db_err)?;
        Ok(match row {
            None => SearchRecorded::NotOwned,
            Some(row) => {
                if row.try_get::<bool>("", "inserted").map_err(db_err)? {
                    SearchRecorded::New
                } else {
                    SearchRecorded::Repeat
                }
            }
        })
    }

    async fn finish_search(
        &self,
        search_id: &str,
        rider_id: &str,
        outcome: SearchOutcome,
        options_count: Option<i32>,
        unserved_area: Option<PickupArea>,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                "UPDATE ride_searches SET outcome = $3, options_count = $4, \
                     unserved_lat = $5::float8::numeric(5,2), \
                     unserved_lon = $6::float8::numeric(5,2) \
                 WHERE id = $1 AND rider_id = $2 \
                   AND array_position(ARRAY['pending', 'error', \
                         'no_availability', 'options_returned'], outcome) \
                     < array_position(ARRAY['pending', 'error', \
                         'no_availability', 'options_returned'], $3::text)",
                vec![
                    search_id.into(),
                    rider_id.into(),
                    outcome.as_str().into(),
                    options_count.into(),
                    unserved_area.map(|a| a.lat).into(),
                    unserved_area.map(|a| a.lon).into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn record_booking_attempt(
        &self,
        ride_id: &str,
        rider_id: &str,
        search_id: Option<&str>,
        vehicle_category: Option<&str>,
    ) -> Result<RecordedAttempt, AppError> {
        RecordedAttempt::find_by_statement(stmt(
            "INSERT INTO ride_booking_attempts \
                 (ride_id, search_id, rider_id, vehicle_category) \
             VALUES ($1, (SELECT id FROM ride_searches \
                          WHERE id = $2 AND rider_id = $3), $3, $4) \
             RETURNING id, search_id",
            vec![
                ride_id.into(),
                search_id.into(),
                rider_id.into(),
                vehicle_category.into(),
            ],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DatabaseError("insert returned no row".into()))
    }

    async fn discard_booking_attempt(
        &self,
        attempt_id: i64,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                "DELETE FROM ride_booking_attempts \
                 WHERE id = $1 AND accepted_at IS NULL",
                vec![attempt_id.into()],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn end_attempt_unaccepted(
        &self,
        ride_id: &str,
        end: AttemptEnd,
        detail: Option<&str>,
        cancelled_by: Option<&str>,
    ) -> Result<bool, AppError> {
        debug_assert!(!end.needs_acceptance());
        let res = self
            .conn()
            .execute(stmt(
                &format!(
                    "UPDATE ride_booking_attempts \
                     SET ended_at = $2, end_state = $3, end_detail = $4, \
                         cancelled_by = $5 \
                     WHERE id = {CURRENT_ATTEMPT} \
                       AND ended_at IS NULL AND accepted_at IS NULL"
                ),
                vec![
                    ride_id.into(),
                    ts(Utc::now()),
                    end.as_str().into(),
                    detail.into(),
                    cancelled_by.into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    async fn funnel_tracking_started_at(
        &self,
    ) -> Result<DateTime<Utc>, AppError> {
        #[derive(FromQueryResult)]
        struct Meta {
            started_at: DateTime<FixedOffset>,
        }
        Meta::find_by_statement(stmt(
            "SELECT started_at FROM ride_funnel_tracking_meta \
             WHERE id = 'default'",
            vec![],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .map(|meta| meta.started_at.to_utc())
        .ok_or_else(|| {
            AppError::InternalError(
                "ride_funnel_tracking_meta has no row".to_string(),
            )
        })
    }

    async fn first_search_at(&self) -> Result<Option<DateTime<Utc>>, AppError> {
        #[derive(FromQueryResult)]
        struct First {
            first: Option<DateTime<FixedOffset>>,
        }
        Ok(First::find_by_statement(stmt(
            "SELECT MIN(created_at) AS first FROM ride_searches",
            vec![],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .and_then(|row| row.first)
        .map(|at| at.to_utc()))
    }

    async fn funnel_search_categories(
        &self,
        scope: &FunnelScope,
    ) -> Result<Vec<SearchCategoryRow>, AppError> {
        // Each search is classified once, by its decisive attempt: a
        // completed one if any, else an accepted one, else the newest. That
        // is what makes every stage count distinct searches however many
        // attempts a search had.
        let sql = format!(
            "{COHORT_CTES},
            decisive AS (
                SELECT DISTINCT ON (search_id)
                       search_id, state, accepted, cancelled_by
                FROM a
                ORDER BY search_id, (state = 'completed') DESC,
                         accepted DESC, requested_at DESC, id DESC
            )
            SELECT CASE
                       WHEN d.search_id IS NULL THEN 'search:' ||
                           CASE WHEN s.outcome IN ('options_returned',
                                                   'no_availability')
                                THEN s.outcome ELSE 'error_or_unknown' END
                       ELSE d.state
                   END AS category,
                   COALESCE(d.accepted, FALSE) AS accepted,
                   d.cancelled_by,
                   COUNT(*)::BIGINT AS n
            FROM s LEFT JOIN decisive d ON d.search_id = s.id
            GROUP BY 1, 2, 3"
        );
        SearchCategoryRow::find_by_statement(stmt(&sql, scope.values()))
            .all(self.conn())
            .await
            .map_err(db_err)
    }

    async fn funnel_attempt_states(
        &self,
        scope: &FunnelScope,
    ) -> Result<Vec<AttemptStateRow>, AppError> {
        let sql = format!(
            "{COHORT_CTES}
            SELECT state, cancelled_by, COUNT(*)::BIGINT AS n
            FROM a GROUP BY 1, 2"
        );
        AttemptStateRow::find_by_statement(stmt(&sql, scope.values()))
            .all(self.conn())
            .await
            .map_err(db_err)
    }

    async fn funnel_end_details(
        &self,
        scope: &FunnelScope,
        limit: u32,
    ) -> Result<Vec<EndDetailRow>, AppError> {
        let sql = format!(
            "{COHORT_CTES}
            SELECT state, COALESCE(end_detail, '(none)') AS detail,
                   COUNT(*)::BIGINT AS n
            FROM a
            WHERE state IN ('no_acceptance', 'cancelled_before_acceptance',
                            'cancelled_after_acceptance')
            GROUP BY 1, 2
            ORDER BY n DESC, state, detail
            LIMIT {limit}"
        );
        EndDetailRow::find_by_statement(stmt(&sql, scope.values()))
            .all(self.conn())
            .await
            .map_err(db_err)
    }

    async fn funnel_unattributed_attempts(
        &self,
        scope: &FunnelScope,
    ) -> Result<i64, AppError> {
        let row = self
            .conn()
            .query_one(stmt(
                "SELECT COUNT(*)::BIGINT AS n FROM ride_booking_attempts \
                 WHERE search_id IS NULL \
                   AND requested_at >= $1 AND requested_at < $2 \
                   AND requested_at <= $3 \
                   AND ($4::text IS NULL OR rider_id = $4)",
                vec![
                    ts(scope.start),
                    ts(scope.end),
                    ts(scope.cutoff),
                    Value::String(scope.rider_id.clone().map(Box::new)),
                ],
            ))
            .await
            .map_err(db_err)?;
        row.map(|r| r.try_get::<i64>("", "n"))
            .transpose()
            .map_err(db_err)
            .map(Option::unwrap_or_default)
    }
}

/// Inside the accept transaction: the ride id's current attempt was accepted.
/// The first acceptance wins; a repeat changes nothing.
pub async fn mark_accepted<C: ConnectionTrait>(
    conn: &C,
    ride_id: &str,
    driver_id: &str,
    at: DateTime<Utc>,
) -> Result<(), DbErr> {
    conn.execute(stmt(
        &format!(
            "UPDATE ride_booking_attempts \
             SET accepted_at = COALESCE(accepted_at, $2), \
                 accepted_driver_id = COALESCE(accepted_driver_id, $3) \
             WHERE id = {CURRENT_ATTEMPT}"
        ),
        vec![ride_id.into(), ts(at), driver_id.into()],
    ))
    .await?;
    Ok(())
}

/// Inside the completion transaction. Only an accepted attempt can complete.
pub async fn mark_completed<C: ConnectionTrait>(
    conn: &C,
    ride_id: &str,
    at: DateTime<Utc>,
) -> Result<(), DbErr> {
    conn.execute(stmt(
        &format!(
            "UPDATE ride_booking_attempts \
             SET ended_at = $2, end_state = 'completed', end_detail = NULL \
             WHERE id = {CURRENT_ATTEMPT} \
               AND accepted_at IS NOT NULL AND ended_at IS NULL"
        ),
        vec![ride_id.into(), ts(at)],
    ))
    .await?;
    Ok(())
}

/// Inside the cancel transaction. Before or after acceptance is read from
/// the attempt's own `accepted_at`, which the cancel leaves in place.
pub async fn mark_cancelled<C: ConnectionTrait>(
    conn: &C,
    ride_id: &str,
    reason: &str,
    cancelled_by: &str,
    at: DateTime<Utc>,
) -> Result<(), DbErr> {
    conn.execute(stmt(
        &format!(
            "UPDATE ride_booking_attempts \
             SET ended_at = $2, \
                 end_state = CASE WHEN accepted_at IS NULL \
                     THEN 'cancelled_before_acceptance' \
                     ELSE 'cancelled_after_acceptance' END, \
                 end_detail = $3, cancelled_by = $4 \
             WHERE id = {CURRENT_ATTEMPT} AND ended_at IS NULL"
        ),
        vec![ride_id.into(), ts(at), reason.into(), cancelled_by.into()],
    ))
    .await?;
    Ok(())
}
