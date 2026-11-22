//! Driver online sessions and activity intervals: storage and the transitions
//! of `crate::online_time`, applied under a per-driver row lock.
//!
//! Every transition locks the driver's open session (`SELECT ... FOR UPDATE`)
//! in a READ COMMITTED transaction, decides with the pure rules, then closes
//! the open interval and opens the next before committing. Two simultaneous
//! events for one driver therefore queue: the second re-reads what the first
//! wrote, so a retry or a duplicate is a no-op instead of an overlap. Opening
//! a session uses `ON CONFLICT DO NOTHING` against the one-open-session index,
//! so two racing `go-online` calls converge on the same session.
//!
//! Instants are truncated to whole seconds before they are written. Reports
//! count in seconds, and whole-second boundaries keep
//! `online = available + pickup + waiting + on trip` exact.

use std::future::Future;
use std::str::FromStr;

use chrono::{DateTime, FixedOffset, SubsecRound, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbBackend, FromQueryResult,
    IsolationLevel, Statement, TransactionTrait, Value,
};
use serde::Serialize;
use tracing::{info, warn};
use utils::gen_strings::ulid_string;

use crate::dispatch::presence::PRESENCE_WINDOW;
use crate::online_time::{
    Activity, IntervalSpan, OpenActivity, Progress, RideOutcome, SessionEnd,
    SessionSpan, on_ride_progress, ride_end_closes,
};
use crate::schemas::ride_request::RideRequestStatus;

const SESSION_COLUMNS: &str = "id, driver_id, started_at, ended_at, \
    end_reason, end_inferred, last_seen_at, offline_requested_at, \
    offline_requested_reason";

const INTERVAL_COLUMNS: &str = "id, session_id, driver_id, state, \
    ride_request_id, started_at, ended_at, end_reason, end_inferred, \
    gap_detected_at, had_gap";

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct SessionRow {
    pub id: String,
    pub driver_id: String,
    pub started_at: DateTime<FixedOffset>,
    pub ended_at: Option<DateTime<FixedOffset>>,
    pub end_reason: Option<String>,
    pub end_inferred: bool,
    pub last_seen_at: DateTime<FixedOffset>,
    pub offline_requested_at: Option<DateTime<FixedOffset>>,
    pub offline_requested_reason: Option<String>,
}

impl SessionRow {
    pub fn span(&self) -> SessionSpan {
        SessionSpan {
            start: self.started_at.to_utc(),
            end: self.ended_at.map(|at| at.to_utc()),
            end_inferred: self.end_inferred,
        }
    }
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct IntervalRow {
    pub id: i64,
    pub session_id: String,
    pub driver_id: String,
    pub state: String,
    pub ride_request_id: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub ended_at: Option<DateTime<FixedOffset>>,
    pub end_reason: Option<String>,
    pub end_inferred: bool,
    pub gap_detected_at: Option<DateTime<FixedOffset>>,
    pub had_gap: bool,
}

impl IntervalRow {
    /// The stored state. The CHECK constraint makes an unknown value
    /// impossible, so failing to parse is a corrupted row.
    pub fn activity(&self) -> Result<Activity, AppError> {
        self.state.parse().map_err(AppError::InternalError)
    }

    fn open(&self) -> Result<OpenActivity<'_>, AppError> {
        Ok(OpenActivity {
            state: self.activity()?,
            ride_id: self.ride_request_id.as_deref(),
        })
    }

    /// When this open ride interval's time stops counting: one presence
    /// window after the session's last ping, while a gap is flagged.
    pub fn unknown_from(
        &self,
        last_seen_at: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        (self.ended_at.is_none() && self.gap_detected_at.is_some()).then(|| {
            (last_seen_at + PRESENCE_WINDOW).max(self.started_at.to_utc())
        })
    }

    pub fn span(
        &self,
        last_seen_at: DateTime<Utc>,
    ) -> Result<IntervalSpan, AppError> {
        Ok(IntervalSpan {
            state: self.activity()?,
            ride_id: self.ride_request_id.clone(),
            start: self.started_at.to_utc(),
            end: self.ended_at.map(|at| at.to_utc()),
            end_reason: self.end_reason.clone(),
            end_inferred: self.end_inferred,
            had_gap: self.had_gap,
            unknown_from: self.unknown_from(last_seen_at),
        })
    }
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct RideStatusRow {
    pub id: String,
    pub driver_id: String,
    pub request_status: String,
    pub updated_at: DateTime<FixedOffset>,
}

impl RideStatusRow {
    pub fn status(&self) -> Result<RideRequestStatus, AppError> {
        RideRequestStatus::from_str(&self.request_status)
            .map_err(|err| AppError::InternalError(err.to_string()))
    }
}

/// When a transition happened, and whether that instant was observed or
/// reconstructed afterwards.
#[derive(Debug, Clone, Copy)]
pub struct At {
    pub at: DateTime<Utc>,
    pub inferred: bool,
}

impl At {
    pub fn observed(at: DateTime<Utc>) -> Self {
        Self {
            at: at.trunc_subsecs(0),
            inferred: false,
        }
    }

    pub fn inferred(at: DateTime<Utc>) -> Self {
        Self {
            at: at.trunc_subsecs(0),
            inferred: true,
        }
    }

    /// Never before `floor`: a late event must not reach back before the
    /// interval it closes and overlap it.
    fn not_before(self, floor: DateTime<Utc>) -> Self {
        Self {
            at: self.at.max(floor),
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfflineOutcome {
    Ended,
    /// A ride is open: it stays tracked and the session ends with it.
    Deferred,
    NoSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RideEndOutcome {
    /// Whether the driver should go back into the dispatch pool. False when
    /// they asked to go offline during the ride, are already on another, or
    /// have no open session (offline, holding a ride that was never tracked).
    pub stay_online: bool,
}

/// A driver's open session and its open interval.
pub type OpenState = (SessionRow, Option<IntervalRow>);

/// Sessions, and intervals with their reporting spans, over a period.
pub type Spans = (Vec<SessionRow>, Vec<(IntervalRow, IntervalSpan)>);

fn db_err(err: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(err.to_string())
}

fn stmt(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn text_array(items: impl IntoIterator<Item = String>) -> Value {
    Value::from(items.into_iter().collect::<Vec<String>>())
}

/// Runs `f` in a READ COMMITTED transaction: waiters on the session row lock
/// queue and then read the winner's committed rows, instead of aborting as
/// they would under SERIALIZABLE (see `queries::promotions`).
async fn read_committed<F, Fut, T>(db: &Database, f: F) -> Result<T, AppError>
where
    F: FnOnce(DatabaseTransaction) -> Fut,
    Fut: Future<Output = (DatabaseTransaction, Result<T, AppError>)>,
{
    let tx = db
        .conn()
        .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
        .await
        .map_err(db_err)?;
    let (tx, result) = f(tx).await;
    match result {
        Ok(value) => {
            tx.commit().await.map_err(db_err)?;
            Ok(value)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

async fn lock_open_session(
    tx: &DatabaseTransaction,
    driver_id: &str,
) -> Result<Option<SessionRow>, AppError> {
    SessionRow::find_by_statement(stmt(
        &format!(
            "SELECT {SESSION_COLUMNS} FROM driver_online_sessions \
             WHERE driver_id = $1 AND ended_at IS NULL FOR UPDATE"
        ),
        vec![driver_id.into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)
}

async fn open_interval(
    conn: &impl ConnectionTrait,
    driver_id: &str,
) -> Result<Option<IntervalRow>, AppError> {
    IntervalRow::find_by_statement(stmt(
        &format!(
            "SELECT {INTERVAL_COLUMNS} FROM driver_activity_intervals \
             WHERE driver_id = $1 AND ended_at IS NULL"
        ),
        vec![driver_id.into()],
    ))
    .one(conn)
    .await
    .map_err(db_err)
}

/// The driver's open session, opening one if there is none. The second value
/// is whether this call opened it.
async fn lock_or_open_session(
    tx: &DatabaseTransaction,
    driver_id: &str,
    at: At,
    started_reason: &str,
) -> Result<(SessionRow, bool), AppError> {
    if let Some(session) = lock_open_session(tx, driver_id).await? {
        return Ok((session, false));
    }
    let inserted = SessionRow::find_by_statement(stmt(
        &format!(
            "INSERT INTO driver_online_sessions \
             (id, driver_id, started_at, started_reason, last_seen_at) \
             VALUES ($1, $2, $3, $4, $3) \
             ON CONFLICT (driver_id) WHERE ended_at IS NULL DO NOTHING \
             RETURNING {SESSION_COLUMNS}"
        ),
        vec![
            ulid_string().into(),
            driver_id.into(),
            at.at.into(),
            started_reason.into(),
        ],
    ))
    .one(tx)
    .await
    .map_err(db_err)?;
    match inserted {
        Some(session) => Ok((session, true)),
        // A concurrent call opened it first; its row is committed now.
        None => lock_open_session(tx, driver_id)
            .await?
            .map(|session| (session, false))
            .ok_or_else(|| {
                AppError::InternalError(format!(
                    "open session for {driver_id} vanished"
                ))
            }),
    }
}

async fn close_interval(
    tx: &DatabaseTransaction,
    interval_id: i64,
    at: At,
    reason: &str,
) -> Result<(), AppError> {
    tx.execute(stmt(
        "UPDATE driver_activity_intervals \
         SET ended_at = GREATEST($2, started_at), end_reason = $3, \
             end_inferred = $4, gap_detected_at = NULL \
         WHERE id = $1 AND ended_at IS NULL",
        vec![
            interval_id.into(),
            at.at.into(),
            reason.into(),
            at.inferred.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn insert_interval(
    tx: &DatabaseTransaction,
    session: &SessionRow,
    state: Activity,
    ride_id: Option<&str>,
    at: At,
) -> Result<(), AppError> {
    tx.execute(stmt(
        "INSERT INTO driver_activity_intervals \
         (session_id, driver_id, state, ride_request_id, started_at) \
         VALUES ($1, $2, $3, $4, $5)",
        vec![
            session.id.as_str().into(),
            session.driver_id.as_str().into(),
            state.as_str().into(),
            ride_id.map(str::to_owned).into(),
            at.at.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn ride_interval_exists(
    tx: &DatabaseTransaction,
    ride_id: &str,
    state: Activity,
) -> Result<bool, AppError> {
    let row = tx
        .query_one(stmt(
            "SELECT 1 FROM driver_activity_intervals \
             WHERE ride_request_id = $1 AND state = $2",
            vec![ride_id.into(), state.as_str().into()],
        ))
        .await
        .map_err(db_err)?;
    Ok(row.is_some())
}

async fn end_session(
    tx: &DatabaseTransaction,
    session: &SessionRow,
    open: Option<&IntervalRow>,
    at: At,
    reason: SessionEnd,
) -> Result<(), AppError> {
    let at = at.not_before(session.started_at.to_utc());
    let at = match open {
        Some(interval) => {
            close_interval(tx, interval.id, at, "session_ended").await?;
            at.not_before(interval.started_at.to_utc())
        }
        None => at,
    };
    tx.execute(stmt(
        "UPDATE driver_online_sessions \
         SET ended_at = $2, end_reason = $3, end_inferred = $4, \
             updated_at = NOW() \
         WHERE id = $1 AND ended_at IS NULL",
        vec![
            session.id.as_str().into(),
            at.at.into(),
            reason.as_str().into(),
            at.inferred.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The driver's open session, opening one in the activity of the ride they
/// hold (else AVAILABLE) if there is none. The second value is whether this
/// call opened it.
async fn open_with_initial_activity(
    tx: &DatabaseTransaction,
    driver_id: &str,
    at: At,
    started_reason: &str,
) -> Result<(SessionRow, bool), AppError> {
    let (session, opened) =
        lock_or_open_session(tx, driver_id, at, started_reason).await?;
    if opened {
        let (state, ride) = match active_ride(tx, driver_id).await? {
            // Already recorded once and since closed: the ride status is
            // stale (a ride left in progress), and replaying the activity
            // would count its time twice and break the one-interval-per-
            // ride-state rule. The driver starts AVAILABLE instead.
            Some((ride, state))
                if ride_interval_exists(tx, &ride, state).await? =>
            {
                warn!(
                    tag = "online_time",
                    driver_id,
                    ride_id = ride,
                    state = state.as_str(),
                    "held ride's activity was already recorded; starting available"
                );
                (Activity::Available, None)
            }
            Some((ride, state)) => (state, Some(ride)),
            None => (Activity::Available, None),
        };
        insert_interval(tx, &session, state, ride.as_deref(), at).await?;
    }
    Ok((session, opened))
}

/// The ride this driver currently holds, if any, and the activity it implies.
async fn active_ride(
    tx: &DatabaseTransaction,
    driver_id: &str,
) -> Result<Option<(String, Activity)>, AppError> {
    let rows = active_rides_in(tx, &[driver_id.to_owned()]).await?;
    rows.into_iter()
        .next()
        .map(|row| {
            let status = row.status()?;
            Ok(Activity::for_ride_status(status).map(|state| (row.id, state)))
        })
        .transpose()
        .map(Option::flatten)
}

async fn active_rides_in(
    conn: &impl ConnectionTrait,
    driver_ids: &[String],
) -> Result<Vec<RideStatusRow>, AppError> {
    RideStatusRow::find_by_statement(stmt(
        "SELECT DISTINCT ON (driver_id) id, driver_id, \
                request_status::text AS request_status, updated_at \
         FROM ride_requests \
         WHERE driver_id = ANY($1) \
           AND request_status IN ('Accepted', 'Arrived', 'Waitingforrider', 'Inprogress') \
         ORDER BY driver_id, updated_at DESC",
        vec![text_array(driver_ids.iter().cloned())],
    ))
    .all(conn)
    .await
    .map_err(db_err)
}

pub trait OnlineTrackingQueries {
    /// Opens the driver's session, or returns the open one and cancels any
    /// pending offline request. A new session starts in the activity of the
    /// ride the driver holds, if any, else AVAILABLE.
    fn tracking_go_online(
        &self,
        driver_id: &str,
        at: At,
    ) -> impl Future<Output = Result<SessionRow, AppError>> + Send;

    /// Opens a session for a driver who is demonstrably online (in the pool
    /// and pinging) but has none, starting now: the sessions that predate
    /// tracking, and any whose `go-online` hook failed. Never alters an open
    /// session. Returns whether one was opened.
    fn tracking_adopt(
        &self,
        driver_id: &str,
        at: At,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;

    /// Ends the session, or defers the end until the open ride finishes.
    fn tracking_go_offline(
        &self,
        driver_id: &str,
        reason: SessionEnd,
        at: At,
    ) -> impl Future<Output = Result<OfflineOutcome, AppError>> + Send;

    /// Records an accept, arrival or trip start the server has accepted.
    fn tracking_ride_progress(
        &self,
        driver_id: &str,
        ride_id: &str,
        target: Activity,
        at: At,
    ) -> impl Future<Output = Result<Progress, AppError>> + Send;

    /// Records a ride completing or being cancelled, and moves the driver to
    /// AVAILABLE or ends the session if they asked to go offline. Never opens
    /// a session: with none open, it records nothing and keeps them offline.
    fn tracking_ride_ended(
        &self,
        driver_id: &str,
        ride_id: &str,
        outcome: RideOutcome,
        at: At,
    ) -> impl Future<Output = Result<RideEndOutcome, AppError>> + Send;

    fn tracking_current(
        &self,
        driver_id: &str,
    ) -> impl Future<Output = Result<Option<OpenState>, AppError>> + Send;

    fn tracking_open_sessions(
        &self,
    ) -> impl Future<Output = Result<Vec<OpenState>, AppError>> + Send;

    /// Advances `last_seen_at` for the given sessions. Never moves it back.
    fn tracking_touch_last_seen(
        &self,
        seen: &[(String, DateTime<Utc>)],
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// Ends a session whose pings stopped at `seen`, if it is still open, has
    /// not been seen since, and holds no ride. Returns whether it ended.
    fn tracking_close_stale(
        &self,
        session_id: &str,
        seen: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;

    /// Flags (`Some`) or clears (`None`) a heartbeat gap on an open interval.
    fn tracking_set_gap(
        &self,
        interval_id: i64,
        detected_at: Option<DateTime<Utc>>,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    fn tracking_ride_statuses(
        &self,
        ride_ids: &[String],
    ) -> impl Future<Output = Result<Vec<RideStatusRow>, AppError>> + Send;

    fn tracking_active_rides(
        &self,
        driver_ids: &[String],
    ) -> impl Future<Output = Result<Vec<RideStatusRow>, AppError>> + Send;

    /// When reliable tracking began.
    fn tracking_started_at(
        &self,
    ) -> impl Future<Output = Result<DateTime<Utc>, AppError>> + Send;

    /// Sessions and intervals for these drivers that overlap `[from, to)`,
    /// with each interval's unknown-from point already resolved.
    fn tracking_spans(
        &self,
        driver_ids: &[String],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> impl Future<Output = Result<Spans, AppError>> + Send;

    /// Drivers with any online time in `[from, to)`, by id.
    fn tracking_drivers_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        limit: u64,
        offset: u64,
    ) -> impl Future<Output = Result<Vec<String>, AppError>> + Send;

    /// When the server recorded `driver_id` arriving at the pickup for
    /// `ride_id`, if it did. The server-side clock for the waiting charge.
    fn tracking_arrived_at(
        &self,
        driver_id: &str,
        ride_id: &str,
    ) -> impl Future<Output = Result<Option<DateTime<Utc>>, AppError>> + Send;
}

impl OnlineTrackingQueries for Database {
    async fn tracking_go_online(
        &self,
        driver_id: &str,
        at: At,
    ) -> Result<SessionRow, AppError> {
        let driver_id = driver_id.to_owned();
        read_committed(self, |tx| async move {
            let result = async {
                let (session, opened) = open_with_initial_activity(
                    &tx,
                    &driver_id,
                    at,
                    "go_online",
                )
                .await?;
                if opened {
                    return Ok(session);
                }
                if session.offline_requested_at.is_some() {
                    tx.execute(stmt(
                        "UPDATE driver_online_sessions \
                         SET offline_requested_at = NULL, \
                             offline_requested_reason = NULL, \
                             updated_at = NOW() \
                         WHERE id = $1",
                        vec![session.id.as_str().into()],
                    ))
                    .await
                    .map_err(db_err)?;
                }
                if open_interval(&tx, &driver_id).await?.is_none() {
                    insert_interval(
                        &tx,
                        &session,
                        Activity::Available,
                        None,
                        at.not_before(session.started_at.to_utc()),
                    )
                    .await?;
                }
                Ok(SessionRow {
                    offline_requested_at: None,
                    offline_requested_reason: None,
                    ..session
                })
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn tracking_adopt(
        &self,
        driver_id: &str,
        at: At,
    ) -> Result<bool, AppError> {
        let driver_id = driver_id.to_owned();
        read_committed(self, |tx| async move {
            let result =
                open_with_initial_activity(&tx, &driver_id, at, "reconciled")
                    .await
                    .map(|(_, opened)| opened);
            (tx, result)
        })
        .await
    }

    async fn tracking_go_offline(
        &self,
        driver_id: &str,
        reason: SessionEnd,
        at: At,
    ) -> Result<OfflineOutcome, AppError> {
        let driver_id = driver_id.to_owned();
        read_committed(self, |tx| async move {
            let result = async {
                let Some(session) = lock_open_session(&tx, &driver_id).await?
                else {
                    return Ok(OfflineOutcome::NoSession);
                };
                let open = open_interval(&tx, &driver_id).await?;
                let on_ride = match &open {
                    Some(interval) => interval.activity()?.is_ride(),
                    None => false,
                };
                if on_ride {
                    tx.execute(stmt(
                        "UPDATE driver_online_sessions \
                         SET offline_requested_at = COALESCE(offline_requested_at, $2), \
                             offline_requested_reason = $3, updated_at = NOW() \
                         WHERE id = $1",
                        vec![
                            session.id.as_str().into(),
                            at.at.into(),
                            reason.as_str().into(),
                        ],
                    ))
                    .await
                    .map_err(db_err)?;
                    return Ok(OfflineOutcome::Deferred);
                }
                end_session(&tx, &session, open.as_ref(), at, reason).await?;
                Ok(OfflineOutcome::Ended)
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn tracking_ride_progress(
        &self,
        driver_id: &str,
        ride_id: &str,
        target: Activity,
        at: At,
    ) -> Result<Progress, AppError> {
        let driver_id = driver_id.to_owned();
        let ride_id = ride_id.to_owned();
        read_committed(self, |tx| async move {
            let result = async {
                // Accepting a ride means the driver is working, whatever
                // the tracking thought: open a session if none is open.
                let (session, _) =
                    lock_or_open_session(&tx, &driver_id, at, "ride_event")
                        .await?;
                let open = open_interval(&tx, &driver_id).await?;
                let open_activity =
                    open.as_ref().map(IntervalRow::open).transpose()?;
                let progress =
                    on_ride_progress(open_activity, &ride_id, target);
                let Progress::Advance {
                    close_reason,
                    close_inferred,
                } = progress
                else {
                    return Ok(progress);
                };
                if ride_interval_exists(&tx, &ride_id, target).await? {
                    // Recorded once already and since moved past (the open
                    // interval was replaced): replaying it would go backwards.
                    return Ok(Progress::Ignore);
                }
                let mut at = at.not_before(session.started_at.to_utc());
                if let Some(interval) = &open {
                    at = at.not_before(interval.started_at.to_utc());
                    let close_at = At {
                        inferred: at.inferred || close_inferred,
                        ..at
                    };
                    close_interval(&tx, interval.id, close_at, close_reason)
                        .await?;
                }
                insert_interval(&tx, &session, target, Some(&ride_id), at)
                    .await?;
                Ok(progress)
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn tracking_ride_ended(
        &self,
        driver_id: &str,
        ride_id: &str,
        outcome: RideOutcome,
        at: At,
    ) -> Result<RideEndOutcome, AppError> {
        let driver_id = driver_id.to_owned();
        let ride_id = ride_id.to_owned();
        read_committed(self, |tx| async move {
            let result = async {
                // A driver holding a tracked ride always has an open session:
                // accepting opens one, and going offline mid-ride is deferred
                // until the ride ends. No session means the driver is offline
                // and the ride was never tracked (a stale ride an admin
                // closes, say). There is no time to close, and opening a
                // session here would put an offline driver back online.
                let Some(session) = lock_open_session(&tx, &driver_id).await?
                else {
                    info!(
                        tag = "online_time",
                        driver_id, ride_id,
                        "ride ended with no open session; driver stays offline"
                    );
                    return Ok(RideEndOutcome { stay_online: false });
                };
                let open = open_interval(&tx, &driver_id).await?;
                let open_activity = open.as_ref().map(IntervalRow::open).transpose()?;
                let at = at.not_before(session.started_at.to_utc());

                let at = if ride_end_closes(open_activity, &ride_id) {
                    let interval = open.as_ref().expect("closes an open interval");
                    let at = at.not_before(interval.started_at.to_utc());
                    close_interval(&tx, interval.id, at, outcome.end_reason())
                        .await?;
                    at
                } else if open_activity.is_some_and(|open| open.state.is_ride()) {
                    warn!(
                        tag = "online_time",
                        driver_id, ride_id,
                        "ride ended while the driver holds another ride; ignored"
                    );
                    return Ok(RideEndOutcome { stay_online: false });
                } else if open.is_some() {
                    // Already AVAILABLE: a duplicate end, or a ride whose
                    // accept was never tracked.
                    return Ok(RideEndOutcome {
                        stay_online: session.offline_requested_at.is_none(),
                    });
                } else {
                    at
                };

                if let Some(reason) = session.offline_requested_reason.as_deref() {
                    let reason = SessionEnd::from_str(reason)
                        .map_err(AppError::InternalError)?;
                    end_session(&tx, &session, None, at, reason).await?;
                    return Ok(RideEndOutcome { stay_online: false });
                }
                insert_interval(&tx, &session, Activity::Available, None, at)
                    .await?;
                Ok(RideEndOutcome { stay_online: true })
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn tracking_current(
        &self,
        driver_id: &str,
    ) -> Result<Option<OpenState>, AppError> {
        let session = SessionRow::find_by_statement(stmt(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM driver_online_sessions \
                 WHERE driver_id = $1 AND ended_at IS NULL"
            ),
            vec![driver_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?;
        let Some(session) = session else {
            return Ok(None);
        };
        let open = open_interval(self.conn(), driver_id).await?;
        Ok(Some((session, open)))
    }

    async fn tracking_open_sessions(&self) -> Result<Vec<OpenState>, AppError> {
        let sessions = SessionRow::find_by_statement(stmt(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM driver_online_sessions \
                 WHERE ended_at IS NULL"
            ),
            vec![],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?;
        let mut intervals = IntervalRow::find_by_statement(stmt(
            &format!(
                "SELECT {INTERVAL_COLUMNS} FROM driver_activity_intervals \
                 WHERE ended_at IS NULL"
            ),
            vec![],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?;
        Ok(sessions
            .into_iter()
            .map(|session| {
                let open = intervals
                    .iter()
                    .position(|i| i.session_id == session.id)
                    .map(|idx| intervals.swap_remove(idx));
                (session, open)
            })
            .collect())
    }

    async fn tracking_touch_last_seen(
        &self,
        seen: &[(String, DateTime<Utc>)],
    ) -> Result<(), AppError> {
        if seen.is_empty() {
            return Ok(());
        }
        self.conn()
            .execute(stmt(
                "UPDATE driver_online_sessions s \
                 SET last_seen_at = u.seen, updated_at = NOW() \
                 FROM unnest($1::text[], $2::text[]::timestamptz[]) AS u(id, seen) \
                 WHERE s.id = u.id AND s.ended_at IS NULL \
                   AND u.seen > s.last_seen_at",
                vec![
                    text_array(seen.iter().map(|(id, _)| id.clone())),
                    text_array(
                        seen.iter().map(|(_, at)| {
                            at.trunc_subsecs(0).to_rfc3339()
                        }),
                    ),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn tracking_close_stale(
        &self,
        session_id: &str,
        seen: DateTime<Utc>,
    ) -> Result<bool, AppError> {
        let session_id = session_id.to_owned();
        read_committed(self, |tx| async move {
            let result = async {
                let session = SessionRow::find_by_statement(stmt(
                    &format!(
                        "SELECT {SESSION_COLUMNS} FROM driver_online_sessions \
                         WHERE id = $1 AND ended_at IS NULL FOR UPDATE"
                    ),
                    vec![session_id.as_str().into()],
                ))
                .one(&tx)
                .await
                .map_err(db_err)?;
                let Some(session) = session else {
                    return Ok(false);
                };
                if session.last_seen_at.to_utc() > seen {
                    return Ok(false);
                }
                let open = open_interval(&tx, &session.driver_id).await?;
                if let Some(interval) = &open
                    && interval.activity()?.is_ride()
                {
                    return Ok(false);
                }
                end_session(
                    &tx,
                    &session,
                    open.as_ref(),
                    At::inferred(seen),
                    SessionEnd::StaleHeartbeat,
                )
                .await?;
                Ok(true)
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn tracking_set_gap(
        &self,
        interval_id: i64,
        detected_at: Option<DateTime<Utc>>,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                "UPDATE driver_activity_intervals \
                 SET gap_detected_at = $2, \
                     had_gap = had_gap OR $2::timestamptz IS NOT NULL \
                 WHERE id = $1 AND ended_at IS NULL",
                vec![
                    interval_id.into(),
                    detected_at.map(|at| at.trunc_subsecs(0)).into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn tracking_ride_statuses(
        &self,
        ride_ids: &[String],
    ) -> Result<Vec<RideStatusRow>, AppError> {
        if ride_ids.is_empty() {
            return Ok(Vec::new());
        }
        RideStatusRow::find_by_statement(stmt(
            "SELECT id, driver_id, request_status::text AS request_status, \
                    updated_at \
             FROM ride_requests WHERE id = ANY($1)",
            vec![text_array(ride_ids.iter().cloned())],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn tracking_active_rides(
        &self,
        driver_ids: &[String],
    ) -> Result<Vec<RideStatusRow>, AppError> {
        if driver_ids.is_empty() {
            return Ok(Vec::new());
        }
        active_rides_in(self.conn(), driver_ids).await
    }

    async fn tracking_arrived_at(
        &self,
        driver_id: &str,
        ride_id: &str,
    ) -> Result<Option<DateTime<Utc>>, AppError> {
        #[derive(FromQueryResult)]
        struct Arrival {
            started_at: DateTime<FixedOffset>,
        }
        Ok(Arrival::find_by_statement(stmt(
            "SELECT started_at FROM driver_activity_intervals \
             WHERE ride_request_id = $1 AND driver_id = $2 \
             AND state = 'WAITING_AT_PICKUP'",
            vec![ride_id.into(), driver_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .map(|arrival| arrival.started_at.to_utc()))
    }

    async fn tracking_started_at(&self) -> Result<DateTime<Utc>, AppError> {
        #[derive(FromQueryResult)]
        struct Meta {
            started_at: DateTime<FixedOffset>,
        }
        Meta::find_by_statement(stmt(
            "SELECT started_at FROM driver_activity_tracking_meta \
             WHERE id = 'default'",
            vec![],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .map(|meta| meta.started_at.to_utc())
        .ok_or_else(|| {
            AppError::InternalError(
                "driver_activity_tracking_meta is empty".into(),
            )
        })
    }

    async fn tracking_spans(
        &self,
        driver_ids: &[String],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Spans, AppError> {
        if driver_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let sessions = SessionRow::find_by_statement(stmt(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM driver_online_sessions \
                 WHERE driver_id = ANY($1) AND started_at < $3 \
                   AND (ended_at IS NULL OR ended_at >= $2) \
                 ORDER BY started_at"
            ),
            vec![
                text_array(driver_ids.iter().cloned()),
                from.into(),
                to.into(),
            ],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?;
        let intervals = IntervalRow::find_by_statement(stmt(
            &format!(
                "SELECT {INTERVAL_COLUMNS} FROM driver_activity_intervals \
                 WHERE driver_id = ANY($1) AND started_at < $3 \
                   AND (ended_at IS NULL OR ended_at >= $2) \
                 ORDER BY started_at"
            ),
            vec![
                text_array(driver_ids.iter().cloned()),
                from.into(),
                to.into(),
            ],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?;
        // An interval lies inside its session, so any interval in range has
        // its session in range too.
        let intervals = intervals
            .into_iter()
            .map(|row| {
                let last_seen = sessions
                    .iter()
                    .find(|session| session.id == row.session_id)
                    .map_or(row.started_at.to_utc(), |s| {
                        s.last_seen_at.to_utc()
                    });
                let span = row.span(last_seen)?;
                Ok((row, span))
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        Ok((sessions, intervals))
    }

    async fn tracking_drivers_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<String>, AppError> {
        #[derive(FromQueryResult)]
        struct DriverRow {
            driver_id: String,
        }
        let rows = DriverRow::find_by_statement(stmt(
            "SELECT DISTINCT driver_id FROM driver_online_sessions \
             WHERE started_at < $2 AND (ended_at IS NULL OR ended_at > $1) \
             ORDER BY driver_id LIMIT $3 OFFSET $4",
            vec![
                from.into(),
                to.into(),
                (limit as i64).into(),
                (offset as i64).into(),
            ],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|row| row.driver_id).collect())
    }
}
