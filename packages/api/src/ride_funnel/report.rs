//! The funnel report: a cohort of searches picked by creation time, each
//! followed through its linked booking attempts up to a cutoff.
//!
//! Calendar days are Africa/Nairobi days. The window is
//! `[local_midnight(from), local_midnight(to + 1))` in UTC, start inclusive
//! and end exclusive. Milestones count up to the cutoff (default: now), even
//! when they come after the window ends, so a search at 23:50 whose ride
//! completes at 00:20 counts as completed. A recent cohort is therefore still
//! filling in, and the cutoff is returned so the reader can tell.
//!
//! Units: the stages and the two drop-off breakdowns count distinct
//! searches. `booking_attempts` counts attempts, and a search can have
//! several, so its numbers are not comparable with the stage counts.

use chrono::{DateTime, NaiveDate, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};

use crate::online_time::{REPORTING_TZ, local_date, local_midnight};
use crate::queries::ride_funnel::{
    AttemptStateRow, EndDetailRow, FunnelScope, RideFunnelQueries,
    SearchCategoryRow,
};

/// Longest period one report covers, in days.
pub const MAX_FUNNEL_DAYS: i64 = 92;

/// An attempt still without an outcome this long after it was requested is
/// reported as unresolved (for example the server restarted mid-dispatch)
/// rather than as still dispatching. Dispatch gives up within 5 minutes.
pub const PENDING_DISPATCH_GRACE_MINUTES: i32 = 15;

const END_DETAIL_LIMIT: u32 = 20;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FunnelQuery {
    /// First Nairobi date, inclusive. Defaults to today.
    pub from: Option<NaiveDate>,
    /// Last Nairobi date, inclusive. Defaults to `from`.
    pub to: Option<NaiveDate>,
    /// Only this rider's searches.
    pub rider_id: Option<String>,
    /// Count milestones up to this instant. Defaults to now, and a later
    /// value is clamped to now.
    pub as_of: Option<DateTime<Utc>>,
}

/// The resolved period: dates, the UTC window and the cutoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub cutoff: DateTime<Utc>,
}

impl FunnelQuery {
    pub fn resolve(&self, now: DateTime<Utc>) -> Result<Period, AppError> {
        let from = self.from.unwrap_or_else(|| local_date(now));
        let to = self.to.unwrap_or(from);
        if to < from {
            return Err(AppError::ValidationError(
                "`to` is before `from`".to_string(),
            ));
        }
        if (to - from).num_days() + 1 > MAX_FUNNEL_DAYS {
            return Err(AppError::ValidationError(format!(
                "a period covers at most {MAX_FUNNEL_DAYS} days"
            )));
        }
        let start = local_midnight(from);
        let end = local_midnight(to + chrono::Duration::days(1));
        let cutoff = self.as_of.map_or(now, |at| at.min(now));
        if cutoff < start {
            return Err(AppError::ValidationError(
                "`as_of` is before the period starts".to_string(),
            ));
        }
        Ok(Period {
            from,
            to,
            start,
            end,
            cutoff,
        })
    }
}

/// `num / den` as a percentage to one decimal, or `None` when `den` is 0.
pub fn rate(num: i64, den: i64) -> Option<f64> {
    (den > 0).then(|| (num as f64 * 1000.0 / den as f64).round() / 10.0)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Stages {
    pub searched: i64,
    pub requested: i64,
    pub accepted: i64,
    pub completed: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rates {
    /// requested ÷ searched, %.
    pub search_to_request: Option<f64>,
    /// accepted ÷ requested, %.
    pub request_to_acceptance: Option<f64>,
    /// completed ÷ accepted, %.
    pub acceptance_to_completion: Option<f64>,
    /// completed ÷ searched, %.
    pub overall: Option<f64>,
}

impl Rates {
    pub fn of(s: &Stages) -> Self {
        Self {
            search_to_request: rate(s.requested, s.searched),
            request_to_acceptance: rate(s.accepted, s.requested),
            acceptance_to_completion: rate(s.completed, s.accepted),
            overall: rate(s.completed, s.searched),
        }
    }
}

/// Counts split by who cancelled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ByActor {
    pub total: i64,
    pub customer: i64,
    pub driver: i64,
    pub admin: i64,
    /// The cancel route did not say who.
    pub unknown: i64,
}

impl ByActor {
    fn add(&mut self, actor: Option<&str>, n: i64) {
        self.total += n;
        match actor {
            Some("customer") => self.customer += n,
            Some("driver") => self.driver += n,
            Some("admin") => self.admin += n,
            _ => self.unknown += n,
        }
    }
}

/// Searches that never led to a booking request, by what the rider saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchDropOff {
    pub unit: &'static str,
    pub options_returned: i64,
    pub no_availability: i64,
    /// The estimate failed, or never reported back.
    pub error_or_unknown: i64,
}

impl Default for SearchDropOff {
    fn default() -> Self {
        Self {
            unit: "searches",
            options_returned: 0,
            no_availability: 0,
            error_or_unknown: 0,
        }
    }
}

/// Where requests stood at the cutoff, without a completion. Used per search
/// (the decisive attempt's state) and per attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BookingDropOff {
    pub unit: &'static str,
    /// Dispatch still looking for a driver.
    pub pending_dispatch: i64,
    /// No outcome recorded well past dispatch's deadline.
    pub dispatch_unresolved: i64,
    /// Dispatch gave up without an acceptance.
    pub dispatch_ended_without_acceptance: i64,
    pub cancelled_before_acceptance: ByActor,
    pub cancelled_after_acceptance: ByActor,
    /// Accepted, not yet completed or cancelled.
    pub in_progress: i64,
}

impl BookingDropOff {
    fn new(unit: &'static str) -> Self {
        Self {
            unit,
            pending_dispatch: 0,
            dispatch_unresolved: 0,
            dispatch_ended_without_acceptance: 0,
            cancelled_before_acceptance: ByActor::default(),
            cancelled_after_acceptance: ByActor::default(),
            in_progress: 0,
        }
    }

    /// Adds `n` in `state`. Returns false for a state this breakdown does not
    /// hold (`completed`).
    fn add(&mut self, state: &str, actor: Option<&str>, n: i64) -> bool {
        match state {
            "pending_dispatch" => self.pending_dispatch += n,
            "dispatch_unresolved" => self.dispatch_unresolved += n,
            "no_acceptance" => self.dispatch_ended_without_acceptance += n,
            "cancelled_before_acceptance" => {
                self.cancelled_before_acceptance.add(actor, n)
            }
            "cancelled_after_acceptance" => {
                self.cancelled_after_acceptance.add(actor, n)
            }
            "in_progress" => self.in_progress += n,
            _ => return false,
        }
        true
    }

    pub fn total(&self) -> i64 {
        self.pending_dispatch
            + self.dispatch_unresolved
            + self.dispatch_ended_without_acceptance
            + self.cancelled_before_acceptance.total
            + self.cancelled_after_acceptance.total
            + self.in_progress
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndDetail {
    pub state: String,
    /// Dispatch result or cancel reason.
    pub detail: String,
    pub attempts: i64,
}

/// Every booking attempt of the cohort's searches. Per attempt, not per
/// search: a search resent after "no drivers" contributes one attempt each
/// time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptBreakdown {
    pub total: i64,
    pub completed: i64,
    /// Flattened, so its `unit` ("booking_attempts") labels the whole block.
    #[serde(flatten)]
    pub not_completed: BookingDropOff,
    /// Top reasons attempts ended without completing, most common first.
    pub end_details: Vec<EndDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Coverage {
    /// Recording began here; nothing earlier was measured.
    pub tracking_started_at: DateTime<Utc>,
    /// The first search any app build reported. Builds that predate the
    /// search id are not counted as searches at all.
    pub first_search_at: Option<DateTime<Utc>>,
    pub window_starts_before_tracking: bool,
    /// Booking attempts requested in the window with no search link (older
    /// app builds). They are outside every stage count.
    pub unattributed_booking_attempts: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FunnelReport {
    pub timezone: &'static str,
    pub from: NaiveDate,
    pub to: NaiveDate,
    /// UTC window searches were picked from: `[window_start, window_end)`.
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    /// Milestones are counted up to here. A cohort whose window ends close
    /// to it is still filling in.
    pub cutoff: DateTime<Utc>,
    pub rider_id: Option<String>,
    pub coverage: Coverage,
    pub stages: Stages,
    pub rates: Rates,
    pub searches_without_request: SearchDropOff,
    pub requests_without_completion: BookingDropOff,
    pub booking_attempts: AttemptBreakdown,
}

/// Stage counts and both per-search breakdowns from the grouped rows.
pub fn assemble_searches(
    rows: &[SearchCategoryRow],
) -> (Stages, SearchDropOff, BookingDropOff) {
    let mut stages = Stages::default();
    let mut unrequested = SearchDropOff::default();
    let mut incomplete = BookingDropOff::new("searches");
    for row in rows {
        stages.searched += row.n;
        if row.accepted {
            stages.accepted += row.n;
        }
        match row.category.strip_prefix("search:") {
            Some("options_returned") => unrequested.options_returned += row.n,
            Some("no_availability") => unrequested.no_availability += row.n,
            Some(_) => unrequested.error_or_unknown += row.n,
            None => {
                stages.requested += row.n;
                if row.category == "completed" {
                    stages.completed += row.n;
                } else if !incomplete.add(
                    &row.category,
                    row.cancelled_by.as_deref(),
                    row.n,
                ) {
                    tracing::warn!(
                        tag = "ride_funnel",
                        category = %row.category,
                        "Unknown funnel category"
                    );
                }
            }
        }
    }
    (stages, unrequested, incomplete)
}

pub fn assemble_attempts(
    rows: &[AttemptStateRow],
    details: Vec<EndDetailRow>,
) -> AttemptBreakdown {
    let mut breakdown = AttemptBreakdown {
        total: 0,
        completed: 0,
        not_completed: BookingDropOff::new("booking_attempts"),
        end_details: details
            .into_iter()
            .map(|d| EndDetail {
                state: d.state,
                detail: d.detail,
                attempts: d.n,
            })
            .collect(),
    };
    for row in rows {
        breakdown.total += row.n;
        if row.state == "completed" {
            breakdown.completed += row.n;
        } else {
            breakdown.not_completed.add(
                &row.state,
                row.cancelled_by.as_deref(),
                row.n,
            );
        }
    }
    breakdown
}

pub async fn funnel_report(
    db: &Database,
    query: &FunnelQuery,
    now: DateTime<Utc>,
) -> Result<FunnelReport, AppError> {
    // Not truncated: a milestone written in the current second must count.
    let period = query.resolve(now)?;
    let rider_id = query
        .rider_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let scope = FunnelScope {
        start: period.start,
        end: period.end,
        cutoff: period.cutoff,
        rider_id: rider_id.clone(),
        pending_grace_minutes: PENDING_DISPATCH_GRACE_MINUTES,
    };

    let (tracking_started_at, first_search_at, searches, attempts, details) = tokio::try_join!(
        db.funnel_tracking_started_at(),
        db.first_search_at(),
        db.funnel_search_categories(&scope),
        db.funnel_attempt_states(&scope),
        db.funnel_end_details(&scope, END_DETAIL_LIMIT),
    )?;
    let unattributed = db.funnel_unattributed_attempts(&scope).await?;

    let (stages, searches_without_request, requests_without_completion) =
        assemble_searches(&searches);
    Ok(FunnelReport {
        timezone: REPORTING_TZ.name(),
        from: period.from,
        to: period.to,
        window_start: period.start,
        window_end: period.end,
        cutoff: period.cutoff,
        rider_id,
        coverage: Coverage {
            tracking_started_at,
            first_search_at,
            window_starts_before_tracking: period.start < tracking_started_at,
            unattributed_booking_attempts: unattributed,
        },
        rates: Rates::of(&stages),
        stages,
        searches_without_request,
        requests_without_completion,
        booking_attempts: assemble_attempts(&attempts, details),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn row(
        category: &str,
        accepted: bool,
        by: Option<&str>,
        n: i64,
    ) -> SearchCategoryRow {
        SearchCategoryRow {
            category: category.into(),
            accepted,
            cancelled_by: by.map(str::to_owned),
            n,
        }
    }

    #[test]
    fn the_worked_example_rates() {
        let stages = Stages {
            searched: 105,
            requested: 40,
            accepted: 30,
            completed: 22,
        };
        let rates = Rates::of(&stages);
        assert_eq!(rates.search_to_request, Some(38.1));
        assert_eq!(rates.request_to_acceptance, Some(75.0));
        assert_eq!(rates.acceptance_to_completion, Some(73.3));
        assert_eq!(rates.overall, Some(21.0));
    }

    #[test]
    fn a_zero_denominator_gives_no_rate() {
        let rates = Rates::of(&Stages::default());
        assert_eq!(rates.search_to_request, None);
        assert_eq!(rates.request_to_acceptance, None);
        assert_eq!(rates.acceptance_to_completion, None);
        assert_eq!(rates.overall, None);

        let rates = Rates::of(&Stages {
            searched: 4,
            ..Stages::default()
        });
        assert_eq!(rates.search_to_request, Some(0.0));
        assert_eq!(rates.request_to_acceptance, None);
        assert_eq!(rates.overall, Some(0.0));
    }

    #[test]
    fn categories_add_up_to_the_stages() {
        let rows = vec![
            row("search:options_returned", false, None, 50),
            row("search:no_availability", false, None, 10),
            row("search:error_or_unknown", false, None, 5),
            row("pending_dispatch", false, None, 1),
            row("dispatch_unresolved", false, None, 1),
            row("no_acceptance", false, None, 4),
            row("cancelled_before_acceptance", false, Some("customer"), 4),
            row("cancelled_after_acceptance", true, Some("driver"), 3),
            row("cancelled_after_acceptance", true, Some("customer"), 2),
            row("cancelled_after_acceptance", true, None, 1),
            row("in_progress", true, None, 2),
            row("completed", true, None, 22),
        ];
        let (stages, unrequested, incomplete) = assemble_searches(&rows);
        assert_eq!(
            stages,
            Stages {
                searched: 105,
                requested: 40,
                accepted: 30,
                completed: 22,
            }
        );
        assert_eq!(unrequested.options_returned, 50);
        assert_eq!(unrequested.no_availability, 10);
        assert_eq!(unrequested.error_or_unknown, 5);
        assert_eq!(
            unrequested.options_returned
                + unrequested.no_availability
                + unrequested.error_or_unknown,
            stages.searched - stages.requested
        );
        assert_eq!(incomplete.total(), stages.requested - stages.completed);
        assert_eq!(incomplete.cancelled_after_acceptance.driver, 3);
        assert_eq!(incomplete.cancelled_after_acceptance.unknown, 1);
        assert_eq!(incomplete.cancelled_before_acceptance.customer, 4);
        assert_eq!(incomplete.unit, "searches");
    }

    #[test]
    fn attempts_are_labelled_as_attempts() {
        let rows = vec![
            AttemptStateRow {
                state: "no_acceptance".into(),
                cancelled_by: None,
                n: 3,
            },
            AttemptStateRow {
                state: "completed".into(),
                cancelled_by: None,
                n: 1,
            },
        ];
        let b = assemble_attempts(&rows, vec![]);
        assert_eq!(b.not_completed.unit, "booking_attempts");
        assert_eq!(b.total, 4);
        assert_eq!(b.completed, 1);
        assert_eq!(b.not_completed.dispatch_ended_without_acceptance, 3);
    }

    #[test]
    fn calendar_days_are_nairobi_days() {
        // 2026-11-20 10:00 UTC is 13:00 in Nairobi.
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 10, 0, 0).unwrap();
        let q = FunnelQuery {
            from: NaiveDate::from_ymd_opt(2026, 11, 1),
            to: NaiveDate::from_ymd_opt(2026, 11, 7),
            ..FunnelQuery::default()
        };
        let p = q.resolve(now).unwrap();
        // Nairobi midnight is 21:00 UTC the day before.
        assert_eq!(
            p.start,
            Utc.with_ymd_and_hms(2026, 10, 31, 21, 0, 0).unwrap()
        );
        assert_eq!(p.end, Utc.with_ymd_and_hms(2026, 11, 7, 21, 0, 0).unwrap());
        assert_eq!(p.cutoff, now);
    }

    #[test]
    fn today_is_the_default_and_the_cutoff_never_passes_now() {
        // 22:30 UTC on the 19th is already the 20th in Nairobi.
        let now = Utc.with_ymd_and_hms(2026, 11, 19, 22, 30, 0).unwrap();
        let later = now + chrono::Duration::hours(5);
        let q = FunnelQuery {
            as_of: Some(later),
            ..FunnelQuery::default()
        };
        let p = q.resolve(now).unwrap();
        assert_eq!(p.from, NaiveDate::from_ymd_opt(2026, 11, 20).unwrap());
        assert_eq!(p.cutoff, now);
    }

    #[test]
    fn bad_periods_are_refused() {
        let now = Utc.with_ymd_and_hms(2026, 11, 20, 10, 0, 0).unwrap();
        let d = |day| NaiveDate::from_ymd_opt(2026, 11, day);
        let backwards = FunnelQuery {
            from: d(10),
            to: d(9),
            ..FunnelQuery::default()
        };
        assert!(backwards.resolve(now).is_err());

        let too_long = FunnelQuery {
            from: NaiveDate::from_ymd_opt(2026, 1, 1),
            to: d(20),
            ..FunnelQuery::default()
        };
        assert!(too_long.resolve(now).is_err());

        let cutoff_first = FunnelQuery {
            from: d(15),
            as_of: Some(Utc.with_ymd_and_hms(2026, 11, 10, 0, 0, 0).unwrap()),
            ..FunnelQuery::default()
        };
        assert!(cutoff_first.resolve(now).is_err());
    }
}
