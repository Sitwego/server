//! Turning stored sessions into the summaries the driver app and the admin
//! dashboard read. Open spans are measured to `now`; nothing is written.

use chrono::{DateTime, NaiveDate, Utc};
use db_store::Database;
use redis_store::RedisConnectionPool;
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use crate::cache::read_writer::drivers_last_locations;
use crate::dispatch::presence::PRESENCE_WINDOW;
use crate::online_time::{
    Activity, MAX_REPORT_DAYS, REPORTING_TZ, Summary, local_date, local_days,
    summarize, total,
};
use crate::queries::online_tracking::OnlineTrackingQueries;
use crate::types::DriverId;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PeriodQuery {
    /// First local date, inclusive. Defaults to today in the reporting zone.
    pub from: Option<NaiveDate>,
    /// Last local date, inclusive. Defaults to `from`.
    pub to: Option<NaiveDate>,
}

impl PeriodQuery {
    pub fn resolve(
        &self,
        now: DateTime<Utc>,
    ) -> Result<(NaiveDate, NaiveDate), AppError> {
        let from = self.from.unwrap_or_else(|| local_date(now));
        let to = self.to.unwrap_or(from);
        if to < from {
            return Err(AppError::ValidationError(
                "`to` is before `from`".to_string(),
            ));
        }
        if (to - from).num_days() + 1 > MAX_REPORT_DAYS {
            return Err(AppError::ValidationError(format!(
                "a period covers at most {MAX_REPORT_DAYS} days"
            )));
        }
        Ok((from, to))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DayReport {
    pub date: NaiveDate,
    #[serde(flatten)]
    pub summary: Summary,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimeReport {
    pub driver_id: String,
    pub timezone: &'static str,
    pub as_of: DateTime<Utc>,
    /// Nothing before this instant was measured.
    pub tracking_started_at: DateTime<Utc>,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub totals: Summary,
    pub days: Vec<DayReport>,
}

/// One report per driver in `driver_ids`, in the same order.
pub async fn time_reports(
    db: &Database,
    driver_ids: &[String],
    from: NaiveDate,
    to: NaiveDate,
    now: DateTime<Utc>,
) -> Result<Vec<TimeReport>, AppError> {
    let windows = local_days(from, to);
    let (Some(first), Some(last)) = (windows.first(), windows.last()) else {
        return Ok(Vec::new());
    };
    let tracking_started_at = db.tracking_started_at().await?;
    let (sessions, intervals) =
        db.tracking_spans(driver_ids, first.start, last.end).await?;

    Ok(driver_ids
        .iter()
        .map(|driver_id| {
            let sessions: Vec<_> = sessions
                .iter()
                .filter(|s| &s.driver_id == driver_id)
                .map(|s| s.span())
                .collect();
            let intervals: Vec<_> = intervals
                .iter()
                .filter(|(row, _)| &row.driver_id == driver_id)
                .map(|(_, span)| span.clone())
                .collect();
            let days: Vec<DayReport> = windows
                .iter()
                .map(|window| DayReport {
                    date: window.date,
                    summary: summarize(
                        window,
                        &sessions,
                        &intervals,
                        now,
                        tracking_started_at,
                    ),
                })
                .collect();
            let totals = total(
                &days.iter().map(|d| d.summary.clone()).collect::<Vec<_>>(),
            );
            TimeReport {
                driver_id: driver_id.clone(),
                timezone: REPORTING_TZ.name(),
                as_of: now,
                tracking_started_at,
                from,
                to,
                totals,
                days,
            }
        })
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackingStatus {
    /// Pings are arriving; time is accruing as shown.
    Ok,
    /// No ping within the presence window. The app must stop counting up:
    /// an AVAILABLE session may yet be ended at the last ping, and a ride's
    /// time is held as unknown.
    Unresolved,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActivityView {
    pub state: Activity,
    pub ride_id: Option<String>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: String,
    pub started_at: DateTime<Utc>,
    /// Asked to go offline during a ride: the session ends when it does.
    pub offline_requested: bool,
    pub activity: Option<ActivityView>,
    pub tracking_status: TrackingStatus,
    pub last_seen_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CurrentSession {
    pub timezone: &'static str,
    pub as_of: DateTime<Utc>,
    /// `null` when the server holds no open session: the driver is offline.
    pub session: Option<SessionView>,
    pub today: Summary,
}

pub async fn current_session(
    db: &Database,
    redis: &RedisConnectionPool,
    driver_id: &str,
    now: DateTime<Utc>,
) -> Result<CurrentSession, AppError> {
    let today = local_date(now);
    let summary = time_reports(db, &[driver_id.to_owned()], today, today, now)
        .await?
        .pop()
        .map(|report| report.totals)
        .unwrap_or_default();

    let session = match db.tracking_current(driver_id).await? {
        None => None,
        Some((session, interval)) => {
            let fix = drivers_last_locations(
                redis,
                &[DriverId(driver_id.to_owned())],
            )
            .await?
            .pop()
            .flatten();
            let last_seen_at = fix
                .and_then(|fix| fix.received_at)
                .map(|at| at.min(now))
                .map_or(session.last_seen_at.to_utc(), |at| {
                    at.max(session.last_seen_at.to_utc())
                });
            let gap =
                interval.as_ref().is_some_and(|i| i.gap_detected_at.is_some());
            let tracking_status = if gap || now - last_seen_at > PRESENCE_WINDOW
            {
                TrackingStatus::Unresolved
            } else {
                TrackingStatus::Ok
            };
            let activity = interval
                .map(|interval| {
                    Ok::<_, AppError>(ActivityView {
                        state: interval.activity()?,
                        ride_id: interval.ride_request_id,
                        started_at: interval.started_at.to_utc(),
                    })
                })
                .transpose()?;
            Some(SessionView {
                id: session.id,
                started_at: session.started_at.to_utc(),
                offline_requested: session.offline_requested_at.is_some(),
                activity,
                tracking_status,
                last_seen_at,
            })
        }
    };

    Ok(CurrentSession {
        timezone: REPORTING_TZ.name(),
        as_of: now,
        session,
        today: summary,
    })
}
