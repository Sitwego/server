//! Driver Standby: a driver who is off shift asks to be told when riders need
//! one in the areas and hours they chose.
//!
//! Standby is a preference, not a presence. A driver on Standby is offline in
//! every sense dispatch and online time care about; what they have agreed to
//! is being sent an alert. So:
//!
//! - **Only the driver turns it on**, in the app or by choosing Standby when
//!   they end a shift. Nothing else does: not a lost heartbeat, a crash, a
//!   logout or an admin's eviction.
//! - **Going online turns it off**, so a shift that ends any other way than by
//!   choosing Standby leaves the driver plainly offline.
//! - **Going offline turns it off** too, unless the driver chose Standby.
//! - Areas and hours are kept through all of it.
//!
//! Whom to alert is decided in [`alerts`]; sending is not built yet. Storage
//! is in `queries::standby`.

pub mod alerts;

use chrono::{DateTime, Datelike, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::online_time::{local_date, local_midnight};

pub const MAX_AREAS: usize = 10;
pub const MAX_SLOTS: usize = 14;

const DAY_MINUTES: i16 = 24 * 60;

/// What turned Standby off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffReason {
    Driver,
    WentOnline,
    WentOffline,
}

impl OffReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Driver => "driver",
            Self::WentOnline => "went_online",
            Self::WentOffline => "went_offline",
        }
    }
}

/// Weekly hours as the app sends and shows them, Nairobi time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hours {
    /// 1 is Monday, 7 is Sunday: the days the hours start on.
    pub days: Vec<u8>,
    /// `HH:MM`.
    pub start: String,
    /// `HH:MM`. Earlier than `start` runs into the next day, and `00:00` is
    /// the midnight that ends the day.
    pub end: String,
}

/// The same hours as stored: see `driver_standby_slots`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Slot {
    pub days: i16,
    pub start_min: i16,
    pub end_min: i16,
}

/// `HH:MM`, 00:00 to 23:59, as minutes from midnight.
fn minutes(text: &str) -> Option<i16> {
    let (h, m) = text.split_once(':')?;
    let part = |s: &str, max: i16| {
        (s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<i16>().ok())
            .flatten()
            .filter(|n| *n < max)
    };
    Some(part(h, 24)? * 60 + part(m, 60)?)
}

impl Slot {
    pub fn parse(hours: &Hours) -> Result<Self, &'static str> {
        let mut days = 0;
        for day in &hours.days {
            if !(1..=7).contains(day) {
                return Err("Days run from 1 (Monday) to 7 (Sunday)");
            }
            days |= 1 << (day - 1);
        }
        if days == 0 {
            return Err("Choose at least one day");
        }
        let (Some(start_min), Some(end)) =
            (minutes(&hours.start), minutes(&hours.end))
        else {
            return Err("Times must be HH:MM");
        };
        let end_min = if end == 0 { DAY_MINUTES } else { end };
        if start_min == end_min {
            return Err("The start and end times must differ");
        }
        Ok(Self {
            days,
            start_min,
            end_min,
        })
    }

    pub fn hours(self) -> Hours {
        let clock = |min: i16| {
            let min = min % DAY_MINUTES;
            format!("{:02}:{:02}", min / 60, min % 60)
        };
        Hours {
            days: (1..=7).filter(|d| self.days & (1 << (d - 1)) != 0).collect(),
            start: clock(self.start_min),
            end: clock(self.end_min),
        }
    }
}

/// A stretch of time in which the driver wants alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Window {
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
}

/// The window `now` is in, or else the next one to start.
pub fn window_at(slots: &[Slot], now: DateTime<Utc>) -> Option<Window> {
    let today = local_date(now);
    // From yesterday, whose hours may run past midnight, to this day next
    // week, when hours that already ended today come round again.
    let windows: Vec<Window> = (-1..=7)
        .flat_map(|ahead| {
            let date = today + Duration::days(ahead);
            let day = 1 << date.weekday().num_days_from_monday();
            let midnight = local_midnight(date);
            slots.iter().filter(move |s| s.days & day != 0).map(move |s| {
                let next_day = if s.end_min < s.start_min {
                    DAY_MINUTES
                } else {
                    0
                };
                let at = |min: i16| midnight + Duration::minutes(min.into());
                Window {
                    starts_at: at(s.start_min),
                    ends_at: at(s.end_min + next_day),
                }
            })
        })
        .filter(|w| w.ends_at > now)
        .collect();
    let current =
        windows.iter().filter(|w| w.starts_at <= now).max_by_key(|w| w.ends_at);
    current.or_else(|| windows.iter().min_by_key(|w| w.starts_at)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hours(days: &[u8], start: &str, end: &str) -> Hours {
        Hours {
            days: days.to_vec(),
            start: start.into(),
            end: end.into(),
        }
    }

    fn slot(days: &[u8], start: &str, end: &str) -> Slot {
        Slot::parse(&hours(days, start, end)).unwrap()
    }

    /// A Nairobi wall-clock time. 2026-12-21 is a Monday.
    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("{text}:00+03:00"))
            .unwrap()
            .to_utc()
    }

    fn active(slots: &[Slot], now: DateTime<Utc>) -> bool {
        window_at(slots, now).is_some_and(|w| w.starts_at <= now)
    }

    #[test]
    fn hours_survive_being_stored() {
        for h in [
            hours(&[1, 2, 5], "06:30", "09:00"),
            hours(&[5, 6], "20:00", "02:00"),
            hours(&[7], "18:00", "00:00"),
            hours(&[1, 2, 3, 4, 5, 6, 7], "00:00", "00:00"),
        ] {
            assert_eq!(Slot::parse(&h).unwrap().hours(), h);
        }
        assert_eq!(
            slot(&[5, 1, 5], "06:00", "07:00"),
            slot(&[1, 5], "06:00", "07:00")
        );
    }

    #[test]
    fn unusable_hours_are_refused() {
        for h in [
            hours(&[], "06:00", "09:00"),
            hours(&[0], "06:00", "09:00"),
            hours(&[8], "06:00", "09:00"),
            hours(&[1], "09:00", "09:00"),
            hours(&[1], "24:00", "09:00"),
            hours(&[1], "6:00", "09:00"),
            hours(&[1], "06:60", "09:00"),
            hours(&[1], "+6:00", "09:00"),
            hours(&[1], "", "09:00"),
        ] {
            assert!(Slot::parse(&h).is_err(), "{h:?}");
        }
    }

    #[test]
    fn a_window_includes_its_start_and_not_its_end() {
        let s = [slot(&[1], "06:00", "09:00")];
        assert!(!active(&s, at("2026-12-21T05:59")));
        assert!(active(&s, at("2026-12-21T06:00")));
        assert!(active(&s, at("2026-12-21T08:59")));
        assert!(!active(&s, at("2026-12-21T09:00")));
        assert!(!active(&s, at("2026-12-22T07:00")));
    }

    #[test]
    fn overnight_hours_belong_to_the_day_they_start() {
        let s = [slot(&[7], "20:00", "02:00")];
        assert!(active(&s, at("2026-12-20T23:59")));
        // Monday in Nairobi, still Sunday in UTC.
        assert!(active(&s, at("2026-12-21T00:00")));
        assert!(active(&s, at("2026-12-21T01:59")));
        assert!(!active(&s, at("2026-12-21T02:00")));
        assert!(!active(&s, at("2026-12-20T01:00")));
        assert!(!active(&s, at("2026-12-21T21:00")));
    }

    #[test]
    fn all_day_every_day_has_no_gap_at_midnight() {
        let s = [slot(&[1, 2, 3, 4, 5, 6, 7], "00:00", "00:00")];
        assert!(active(&s, at("2026-12-20T23:59")));
        assert!(active(&s, at("2026-12-21T00:00")));
    }

    #[test]
    fn the_next_window_is_the_soonest_and_wraps_a_week() {
        let s = [slot(&[1], "06:00", "09:00"), slot(&[3], "17:00", "19:00")];
        let next = window_at(&s, at("2026-12-21T09:00")).unwrap();
        assert_eq!(next.starts_at, at("2026-12-23T17:00"));
        assert_eq!(next.ends_at, at("2026-12-23T19:00"));

        let next = window_at(&s[..1], at("2026-12-21T09:00")).unwrap();
        assert_eq!(next.starts_at, at("2026-12-28T06:00"));
        assert_eq!(window_at(&[], at("2026-12-21T09:00")), None);
    }
}
