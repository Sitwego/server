//! Driver online time: how long a driver is online and how that time splits
//! between waiting for work and handling rides.
//!
//! A **session** starts when the server accepts `go-online` and ends when the
//! server ends it (`go-offline`, an admin eviction, a logout, or the reaper
//! finding the driver's pings gone past the grace period). Inside a session the
//! driver is always in exactly one [`Activity`]; each ride event closes the
//! open interval and opens the next one in a single transaction
//! (`queries::online_tracking`).
//!
//! This module holds the rules as pure functions: which ride events move the
//! driver forward, and how stored intervals turn into reported durations.
//! Reports split time at Africa/Nairobi midnights; storage is UTC.

pub mod report;
pub mod track;

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::schemas::ride_request::RideRequestStatus;

pub const REPORTING_TZ: Tz = chrono_tz::Africa::Nairobi;

/// Longest period one summary request may cover, in days.
pub const MAX_REPORT_DAYS: i64 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Activity {
    /// Online with no accepted ride. Holding an unanswered offer is still this.
    Available,
    /// Accepted a ride, driving to the pickup.
    ToPickup,
    /// Arrived at the pickup, trip not started.
    WaitingAtPickup,
    /// Trip started and not yet ended.
    OnTrip,
}

impl Activity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "AVAILABLE",
            Self::ToPickup => "TO_PICKUP",
            Self::WaitingAtPickup => "WAITING_AT_PICKUP",
            Self::OnTrip => "ON_TRIP",
        }
    }

    /// How far into a ride this activity is. Ride events only move forward.
    fn rank(self) -> u8 {
        match self {
            Self::Available => 0,
            Self::ToPickup => 1,
            Self::WaitingAtPickup => 2,
            Self::OnTrip => 3,
        }
    }

    pub fn is_ride(self) -> bool {
        self != Self::Available
    }

    /// The `end_reason` written on the interval this activity replaces.
    fn entered_by(self) -> &'static str {
        match self {
            Self::Available => "reconciled",
            Self::ToPickup => "accepted",
            Self::WaitingAtPickup => "arrived",
            Self::OnTrip => "trip_started",
        }
    }

    /// The activity a driver is in while their ride has this status.
    pub fn for_ride_status(status: RideRequestStatus) -> Option<Self> {
        match status {
            RideRequestStatus::Accepted => Some(Self::ToPickup),
            RideRequestStatus::Arrived | RideRequestStatus::Waitingforrider => {
                Some(Self::WaitingAtPickup)
            }
            RideRequestStatus::Inprogress => Some(Self::OnTrip),
            _ => None,
        }
    }
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Activity {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "AVAILABLE" => Ok(Self::Available),
            "TO_PICKUP" => Ok(Self::ToPickup),
            "WAITING_AT_PICKUP" => Ok(Self::WaitingAtPickup),
            "ON_TRIP" => Ok(Self::OnTrip),
            other => Err(format!("unknown activity {other:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RideOutcome {
    Completed,
    Canceled,
}

impl RideOutcome {
    pub fn end_reason(self) -> &'static str {
        match self {
            Self::Completed => "ride_completed",
            Self::Canceled => "ride_canceled",
        }
    }
}

/// Why a session ended, or why going offline is pending until a ride ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionEnd {
    DriverOffline,
    StaleHeartbeat,
    AdminEvicted,
    Logout,
}

impl SessionEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DriverOffline => "driver_offline",
            Self::StaleHeartbeat => "stale_heartbeat",
            Self::AdminEvicted => "admin_evicted",
            Self::Logout => "logout",
        }
    }
}

impl FromStr for SessionEnd {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "driver_offline" => Ok(Self::DriverOffline),
            "stale_heartbeat" => Ok(Self::StaleHeartbeat),
            "admin_evicted" => Ok(Self::AdminEvicted),
            "logout" => Ok(Self::Logout),
            other => Err(format!("unknown session end {other:?}")),
        }
    }
}

/// The open interval a transition starts from.
#[derive(Debug, Clone, Copy)]
pub struct OpenActivity<'a> {
    pub state: Activity,
    pub ride_id: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// Already at or past the target on this ride: a retry, a duplicate, or an
    /// event that arrived after a later one. Nothing is written.
    Ignore,
    /// Close the open interval with `close_reason` and open the target.
    Advance {
        close_reason: &'static str,
        /// The open interval belonged to a different ride whose end was never
        /// recorded, so its end time is a reconstruction.
        close_inferred: bool,
    },
}

/// Decides what a ride event (accept, arrive, start) does to the driver's
/// open interval.
///
/// Callers only report events the server has just accepted for this driver,
/// so a different ride in the open interval means that ride's end was missed;
/// the new ride wins.
pub fn on_ride_progress(
    open: Option<OpenActivity<'_>>,
    ride_id: &str,
    target: Activity,
) -> Progress {
    let advance = Progress::Advance {
        close_reason: target.entered_by(),
        close_inferred: false,
    };
    let Some(open) = open else { return advance };
    match open.ride_id {
        None => advance,
        Some(open_ride) if open_ride == ride_id => {
            if target.rank() > open.state.rank() {
                advance
            } else {
                Progress::Ignore
            }
        }
        Some(_) => Progress::Advance {
            close_reason: "reconciled",
            close_inferred: true,
        },
    }
}

/// Whether a ride ending closes the open interval: only when that interval is
/// this ride's. Anything else is a duplicate or a ride that was never tracked.
pub fn ride_end_closes(open: Option<OpenActivity<'_>>, ride_id: &str) -> bool {
    open.and_then(|open| open.ride_id) == Some(ride_id)
}

// ---------------------------------------------------------------------------
// Reporting
// ---------------------------------------------------------------------------

/// One reporting window: a local day, as a half-open UTC range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub date: NaiveDate,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// The UTC instant a local date begins.
pub fn local_midnight(date: NaiveDate) -> DateTime<Utc> {
    let local = date.and_time(NaiveTime::MIN);
    REPORTING_TZ
        .from_local_datetime(&local)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
        // A zone that skips midnight; Nairobi has no DST, so never in practice.
        .unwrap_or_else(|| Utc.from_utc_datetime(&local))
}

pub fn local_date(at: DateTime<Utc>) -> NaiveDate {
    at.with_timezone(&REPORTING_TZ).date_naive()
}

/// Every local day from `from` to `to`, both inclusive.
pub fn local_days(from: NaiveDate, to: NaiveDate) -> Vec<Window> {
    from.iter_days()
        .take_while(|date| *date <= to)
        .map(|date| Window {
            date,
            start: local_midnight(date),
            end: local_midnight(date + Duration::days(1)),
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct SessionSpan {
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub end_inferred: bool,
}

#[derive(Debug, Clone)]
pub struct IntervalSpan {
    pub state: Activity,
    pub ride_id: Option<String>,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub end_reason: Option<String>,
    pub end_inferred: bool,
    pub had_gap: bool,
    /// For an open ride interval whose pings have gone quiet: the instant after
    /// which its time is unknown rather than counted.
    pub unknown_from: Option<DateTime<Utc>>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// Every second of online time is classified, and no end was inferred.
    #[default]
    Complete,
    /// Some time is unknown or some end was inferred, or the window starts
    /// before tracking began.
    Partial,
    /// A ride's pings are quiet right now; its time is held as unknown.
    Unresolved,
    /// The whole window predates tracking. Zeros here mean "not measured".
    BeforeTracking,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    pub online_secs: i64,
    pub available_secs: i64,
    pub to_pickup_secs: i64,
    pub waiting_at_pickup_secs: i64,
    pub on_trip_secs: i64,
    /// To pickup + waiting at pickup + on trip.
    pub engaged_secs: i64,
    /// Online time no interval accounts for. Never folded into available.
    pub unknown_secs: i64,
    /// By completion time, which can fall on a different day than the ride's
    /// minutes.
    pub completed_rides: i64,
    /// Distinct rides cancelled while this driver held them, by cancel time.
    pub cancelled_rides: i64,
    /// engaged / online × 100, one decimal; null when nothing was online.
    pub engaged_pct: Option<f64>,
    pub quality: Quality,
}

fn overlap_secs(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    window: (DateTime<Utc>, DateTime<Utc>),
) -> i64 {
    let from = start.max(window.0);
    let to = end.min(window.1);
    (to - from).num_seconds().max(0)
}

fn within(at: DateTime<Utc>, window: (DateTime<Utc>, DateTime<Utc>)) -> bool {
    at >= window.0 && at < window.1
}

fn engaged_pct(engaged: i64, online: i64) -> Option<f64> {
    (online > 0)
        .then(|| (engaged as f64 * 1000.0 / online as f64).round() / 10.0)
}

/// Durations and counts for one window, measuring open spans up to `now`.
pub fn summarize(
    window: &Window,
    sessions: &[SessionSpan],
    intervals: &[IntervalSpan],
    now: DateTime<Utc>,
    tracking_started_at: DateTime<Utc>,
) -> Summary {
    let mut out = Summary::default();
    if window.end <= tracking_started_at {
        out.quality = Quality::BeforeTracking;
        return out;
    }
    let bounds = (window.start, window.end.min(now));
    let mut inferred = window.start < tracking_started_at;
    let mut unresolved = false;

    for session in sessions {
        let end = session.end.unwrap_or(now);
        let secs = overlap_secs(session.start, end, bounds);
        out.online_secs += secs;
        inferred |= secs > 0
            && session.end_inferred
            && session.end.is_some_and(|end| within(end, bounds));
    }

    let mut cancelled: Vec<&str> = Vec::new();
    for interval in intervals {
        let end = interval.end.unwrap_or(now);
        let counted_end = interval.unknown_from.map_or(end, |u| u.min(end));
        let secs = overlap_secs(interval.start, counted_end, bounds);
        match interval.state {
            Activity::Available => out.available_secs += secs,
            Activity::ToPickup => out.to_pickup_secs += secs,
            Activity::WaitingAtPickup => out.waiting_at_pickup_secs += secs,
            Activity::OnTrip => out.on_trip_secs += secs,
        }
        let touches = overlap_secs(interval.start, end, bounds) > 0;
        unresolved |= touches && interval.unknown_from.is_some();
        inferred |= touches && interval.had_gap;

        if !interval.end.is_some_and(|end| within(end, bounds)) {
            continue;
        }
        inferred |= interval.end_inferred;
        match interval.end_reason.as_deref() {
            Some("ride_completed") => out.completed_rides += 1,
            Some("ride_canceled") => {
                if let Some(ride) = interval.ride_id.as_deref()
                    && !cancelled.contains(&ride)
                {
                    cancelled.push(ride);
                }
            }
            _ => {}
        }
    }
    out.cancelled_rides = cancelled.len() as i64;

    finish(&mut out);
    out.quality = if unresolved {
        Quality::Unresolved
    } else if inferred || out.unknown_secs > 0 {
        Quality::Partial
    } else {
        Quality::Complete
    };
    out
}

fn finish(out: &mut Summary) {
    out.engaged_secs =
        out.to_pickup_secs + out.waiting_at_pickup_secs + out.on_trip_secs;
    out.unknown_secs =
        (out.online_secs - out.available_secs - out.engaged_secs).max(0);
    out.engaged_pct = engaged_pct(out.engaged_secs, out.online_secs);
}

/// The total over several windows. Durations and counts add up; quality is the
/// worst seen, except that a period only partly before tracking is `partial`.
pub fn total(days: &[Summary]) -> Summary {
    let mut out = Summary::default();
    let tracked: Vec<&Summary> = days
        .iter()
        .filter(|day| day.quality != Quality::BeforeTracking)
        .collect();
    if tracked.is_empty() {
        out.quality = if days.is_empty() {
            Quality::Complete
        } else {
            Quality::BeforeTracking
        };
        return out;
    }
    for day in &tracked {
        out.online_secs += day.online_secs;
        out.available_secs += day.available_secs;
        out.to_pickup_secs += day.to_pickup_secs;
        out.waiting_at_pickup_secs += day.waiting_at_pickup_secs;
        out.on_trip_secs += day.on_trip_secs;
        out.completed_rides += day.completed_rides;
        out.cancelled_rides += day.cancelled_rides;
    }
    finish(&mut out);
    let worst = tracked.iter().map(|day| day.quality).max().unwrap_or_default();
    out.quality = if tracked.len() < days.len() {
        worst.max(Quality::Partial)
    } else {
        worst
    };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn open(state: Activity, ride: Option<&str>) -> Option<OpenActivity<'_>> {
        Some(OpenActivity {
            state,
            ride_id: ride,
        })
    }

    fn interval(
        state: Activity,
        ride: Option<&str>,
        start: &str,
        end: Option<&str>,
        reason: Option<&str>,
    ) -> IntervalSpan {
        IntervalSpan {
            state,
            ride_id: ride.map(str::to_owned),
            start: at(start),
            end: end.map(at),
            end_reason: reason.map(str::to_owned),
            end_inferred: false,
            had_gap: false,
            unknown_from: None,
        }
    }

    const ADVANCE: fn(&'static str) -> Progress = |reason| Progress::Advance {
        close_reason: reason,
        close_inferred: false,
    };

    #[test]
    fn ride_events_move_forward_only() {
        let r = "ride-1";
        let avail = open(Activity::Available, None);
        assert_eq!(
            on_ride_progress(avail, r, Activity::ToPickup),
            ADVANCE("accepted")
        );
        let pickup = open(Activity::ToPickup, Some(r));
        assert_eq!(
            on_ride_progress(pickup, r, Activity::ToPickup),
            Progress::Ignore
        );
        assert_eq!(
            on_ride_progress(pickup, r, Activity::WaitingAtPickup),
            ADVANCE("arrived")
        );
        // Start without a recorded arrival skips waiting.
        assert_eq!(
            on_ride_progress(pickup, r, Activity::OnTrip),
            ADVANCE("trip_started")
        );
        // An arrival that lands after the start is stale.
        let trip = open(Activity::OnTrip, Some(r));
        assert_eq!(
            on_ride_progress(trip, r, Activity::WaitingAtPickup),
            Progress::Ignore
        );
    }

    #[test]
    fn a_new_ride_supersedes_one_whose_end_was_missed() {
        let old = open(Activity::OnTrip, Some("old"));
        assert_eq!(
            on_ride_progress(old, "new", Activity::ToPickup),
            Progress::Advance {
                close_reason: "reconciled",
                close_inferred: true
            }
        );
    }

    #[test]
    fn ride_end_closes_only_its_own_interval() {
        assert!(ride_end_closes(open(Activity::OnTrip, Some("r")), "r"));
        assert!(!ride_end_closes(open(Activity::OnTrip, Some("x")), "r"));
        assert!(!ride_end_closes(open(Activity::Available, None), "r"));
        assert!(!ride_end_closes(None, "r"));
    }

    #[test]
    fn nairobi_days_are_utc_plus_three() {
        let days = local_days(
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
        );
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].start, at("2026-10-20T21:00:00Z"));
        assert_eq!(days[0].end, at("2026-10-21T21:00:00Z"));
        assert_eq!(days[1].end, at("2026-10-22T21:00:00Z"));
    }

    #[test]
    fn a_session_across_midnight_splits_between_days() {
        // 23:00 to 01:30 Nairobi on the night of the 21st.
        let sessions = [SessionSpan {
            start: at("2026-10-21T20:00:00Z"),
            end: Some(at("2026-10-21T22:30:00Z")),
            end_inferred: false,
        }];
        let intervals = [
            interval(
                Activity::Available,
                None,
                "2026-10-21T20:00:00Z",
                Some("2026-10-21T20:30:00Z"),
                Some("accepted"),
            ),
            interval(
                Activity::OnTrip,
                Some("r"),
                "2026-10-21T20:30:00Z",
                Some("2026-10-21T21:30:00Z"),
                Some("ride_completed"),
            ),
            interval(
                Activity::Available,
                None,
                "2026-10-21T21:30:00Z",
                Some("2026-10-21T22:30:00Z"),
                Some("session_ended"),
            ),
        ];
        let days = local_days(
            NaiveDate::from_ymd_opt(2026, 10, 21).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
        );
        let now = at("2026-10-23T00:00:00Z");
        let started = at("2026-10-01T00:00:00Z");
        let first = summarize(&days[0], &sessions, &intervals, now, started);
        let second = summarize(&days[1], &sessions, &intervals, now, started);

        assert_eq!(first.online_secs, 3600);
        assert_eq!(first.available_secs, 1800);
        assert_eq!(first.on_trip_secs, 1800);
        // The ride's minutes straddle midnight; its count lands on the day it
        // completed.
        assert_eq!(first.completed_rides, 0);
        assert_eq!(second.online_secs, 5400);
        assert_eq!(second.on_trip_secs, 1800);
        assert_eq!(second.available_secs, 3600);
        assert_eq!(second.completed_rides, 1);
        assert_eq!(first.quality, Quality::Complete);

        let both = total(&[first, second]);
        assert_eq!(both.online_secs, 9000);
        assert_eq!(
            both.online_secs,
            both.available_secs + both.engaged_secs + both.unknown_secs
        );
        assert_eq!(both.engaged_pct, Some(40.0));
    }

    #[test]
    fn an_unresolved_gap_is_unknown_not_on_trip() {
        let sessions = [SessionSpan {
            start: at("2026-10-22T06:00:00Z"),
            end: None,
            end_inferred: false,
        }];
        let mut trip = interval(
            Activity::OnTrip,
            Some("r"),
            "2026-10-22T06:00:00Z",
            None,
            None,
        );
        trip.unknown_from = Some(at("2026-10-22T06:10:00Z"));
        let day = local_days(
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
        );
        let summary = summarize(
            &day[0],
            &sessions,
            &[trip],
            at("2026-10-22T06:30:00Z"),
            at("2026-10-01T00:00:00Z"),
        );
        assert_eq!(summary.online_secs, 1800);
        assert_eq!(summary.on_trip_secs, 600);
        assert_eq!(summary.unknown_secs, 1200);
        assert_eq!(summary.quality, Quality::Unresolved);
    }

    #[test]
    fn zero_online_time_has_no_percentage() {
        let day = local_days(
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
        );
        let summary = summarize(
            &day[0],
            &[],
            &[],
            at("2026-10-22T12:00:00Z"),
            at("2026-10-01T00:00:00Z"),
        );
        assert_eq!(summary.online_secs, 0);
        assert_eq!(summary.engaged_pct, None);
        assert_eq!(summary.quality, Quality::Complete);
    }

    #[test]
    fn days_before_tracking_are_marked_not_zeroed_silently() {
        let days = local_days(
            NaiveDate::from_ymd_opt(2026, 9, 30).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
        );
        let started = at("2026-10-01T09:00:00Z");
        let now = at("2026-10-05T00:00:00Z");
        let before = summarize(&days[0], &[], &[], now, started);
        let partly = summarize(&days[1], &[], &[], now, started);
        assert_eq!(before.quality, Quality::BeforeTracking);
        assert_eq!(partly.quality, Quality::Partial);
        assert_eq!(total(&[before, partly]).quality, Quality::Partial);
    }

    #[test]
    fn a_cancelled_ride_counts_once_and_keeps_its_time() {
        let sessions = [SessionSpan {
            start: at("2026-10-22T06:00:00Z"),
            end: Some(at("2026-10-22T07:00:00Z")),
            end_inferred: false,
        }];
        let intervals = [
            interval(
                Activity::ToPickup,
                Some("r"),
                "2026-10-22T06:00:00Z",
                Some("2026-10-22T06:10:00Z"),
                Some("arrived"),
            ),
            interval(
                Activity::WaitingAtPickup,
                Some("r"),
                "2026-10-22T06:10:00Z",
                Some("2026-10-22T06:15:00Z"),
                Some("ride_canceled"),
            ),
            interval(
                Activity::Available,
                None,
                "2026-10-22T06:15:00Z",
                Some("2026-10-22T07:00:00Z"),
                Some("session_ended"),
            ),
        ];
        let day = local_days(
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
            NaiveDate::from_ymd_opt(2026, 10, 22).unwrap(),
        );
        let summary = summarize(
            &day[0],
            &sessions,
            &intervals,
            at("2026-10-22T08:00:00Z"),
            at("2026-10-01T00:00:00Z"),
        );
        assert_eq!(summary.to_pickup_secs, 600);
        assert_eq!(summary.waiting_at_pickup_secs, 300);
        assert_eq!(summary.available_secs, 2700);
        assert_eq!(summary.cancelled_rides, 1);
        assert_eq!(summary.completed_rides, 0);
        assert_eq!(summary.unknown_secs, 0);
    }
}
