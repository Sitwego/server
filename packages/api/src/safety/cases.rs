//! Driver safety cases: SOS and reports.
//!
//! The rules as pure functions; `queries::safety_cases` applies them under a
//! row lock. A case is one thing a driver told us about, on a trip or off it.
//! An SOS and anything urgent pages on-call exactly as a rider's alert does;
//! the rest waits in the queue with a deadline.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{
    DateTime, Datelike, Duration, FixedOffset, NaiveTime, TimeZone, Utc,
    Weekday,
};
use chrono_tz::Africa::Nairobi;
use serde::{Deserialize, Serialize};

use super::{TransitionError, short_id};

/// A text enum stored in a CHECKed column and sent over JSON as the same word.
macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($text => Ok(Self::$variant),)+
                    other => Err(format!(
                        concat!("unknown ", stringify!($name), " {:?}"), other
                    )),
                }
            }
        }
    };
}

text_enum!(CaseKind {
    Sos => "sos",
    Report => "report",
});

text_enum!(
    /// What a driver can report. `sos` is not among them: it is its own action.
    ReportCategory {
        Harassment => "harassment",
        Threat => "threat",
        Crash => "crash",
        UnsafePickupDropoff => "unsafe_pickup_dropoff",
        IdentityVehicleMismatch => "identity_vehicle_mismatch",
        Other => "other",
    }
);

text_enum!(Severity {
    /// Pages on-call now.
    Critical => "critical",
    High => "high",
    Standard => "standard",
});

text_enum!(CaseStatus {
    New => "new",
    Acknowledged => "acknowledged",
    Investigating => "investigating",
    Resolved => "resolved",
});

text_enum!(CaseOutcome {
    DriverSafe => "driver_safe",
    PoliceInvolved => "police_involved",
    Medical => "medical",
    ActionTaken => "action_taken",
    NoAction => "no_action",
    FalseAlarm => "false_alarm",
    Other => "other",
});

/// How serious a report is taken to be until an agent looks at it. A driver
/// who says they need help now is believed, whatever they are reporting.
pub fn severity_of(category: ReportCategory, urgent: bool) -> Severity {
    use ReportCategory::*;
    match category {
        _ if urgent => Severity::Critical,
        Threat | Crash => Severity::Critical,
        Harassment => Severity::High,
        UnsafePickupDropoff | IdentityVehicleMismatch | Other => {
            Severity::Standard
        }
    }
}

fn refuse(what: &str, from: CaseStatus) -> TransitionError {
    TransitionError(format!("cannot {what} a case that is {from}"))
}

/// An agent takes the case, or takes it over.
pub fn on_ack(from: CaseStatus) -> Result<CaseStatus, TransitionError> {
    match from {
        CaseStatus::New => Ok(CaseStatus::Acknowledged),
        CaseStatus::Acknowledged | CaseStatus::Investigating => Ok(from),
        CaseStatus::Resolved => Err(refuse("acknowledge", from)),
    }
}

/// An agent is working on it. Implies an acknowledgement.
pub fn on_investigate(from: CaseStatus) -> Result<CaseStatus, TransitionError> {
    match from {
        CaseStatus::Resolved => Err(refuse("investigate", from)),
        _ => Ok(CaseStatus::Investigating),
    }
}

pub fn on_resolve(from: CaseStatus) -> Result<CaseStatus, TransitionError> {
    match from {
        CaseStatus::Resolved => Err(refuse("resolve", from)),
        _ => Ok(CaseStatus::Resolved),
    }
}

pub fn on_reopen(from: CaseStatus) -> Result<CaseStatus, TransitionError> {
    match from {
        CaseStatus::Resolved => Ok(CaseStatus::New),
        _ => Err(refuse("re-open", from)),
    }
}

/// Waiting on the phone longer than this makes a submission a delayed one,
/// not a live one.
pub const DELAYED_AFTER_S: i64 = 120;
/// The longest wait believed. Past this the phone's clock moved.
const MAX_WAIT_DAYS: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerTime {
    pub at: DateTime<FixedOffset>,
    pub delayed: bool,
}

/// When the driver really acted.
///
/// Phone clocks are wrong, so only the DIFFERENCE between two readings of the
/// same phone's clock is used: how long the submission waited before it was
/// sent. That is counted back from when we received it.
pub fn trigger_time(
    triggered_at: DateTime<FixedOffset>,
    sent_at: DateTime<FixedOffset>,
    received_at: DateTime<Utc>,
) -> TriggerTime {
    let waited = (sent_at - triggered_at)
        .clamp(Duration::zero(), Duration::days(MAX_WAIT_DAYS));
    TriggerTime {
        at: (received_at - waited).fixed_offset(),
        delayed: waited.num_seconds() > DELAYED_AFTER_S,
    }
}

/// When people are watching the queue, in Nairobi time, by weekday:
/// `{"mon": [["06:00", "22:00"]]}`. `"24:00"` ends a day; a night shift is
/// two entries. A day left out is not staffed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StaffedHours(pub BTreeMap<String, Vec<(String, String)>>);

const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Minutes since midnight; `24:00` is 1440.
fn minutes(text: &str) -> Option<u32> {
    if text == "24:00" {
        return Some(24 * 60);
    }
    if text.len() != 5 {
        return None;
    }
    let t = NaiveTime::parse_from_str(text, "%H:%M").ok()?;
    Some(chrono::Timelike::hour(&t) * 60 + chrono::Timelike::minute(&t))
}

impl StaffedHours {
    pub fn validate(&self) -> Result<(), String> {
        for (day, shifts) in &self.0 {
            if !DAYS.contains(&day.as_str()) {
                return Err(format!("{day:?} is not a day (use mon to sun)"));
            }
            for (from, to) in shifts {
                match (minutes(from), minutes(to)) {
                    (Some(f), Some(t)) if f < t => {}
                    _ => {
                        return Err(format!(
                            "{from}-{to} on {day} is not a time range like 06:00-22:00"
                        ));
                    }
                }
            }
        }
        if self.0.values().all(Vec::is_empty) {
            return Err("Staffed hours need at least one shift".into());
        }
        Ok(())
    }

    pub fn covers(&self, now: DateTime<Utc>) -> bool {
        let local = Nairobi.from_utc_datetime(&now.naive_utc());
        let day = match local.weekday() {
            Weekday::Mon => "mon",
            Weekday::Tue => "tue",
            Weekday::Wed => "wed",
            Weekday::Thu => "thu",
            Weekday::Fri => "fri",
            Weekday::Sat => "sat",
            Weekday::Sun => "sun",
        };
        let at = chrono::Timelike::hour(&local) * 60
            + chrono::Timelike::minute(&local);
        self.0.get(day).is_some_and(|shifts| {
            shifts.iter().any(|(from, to)| {
                matches!((minutes(from), minutes(to)), (Some(f), Some(t))
                    if (f..t).contains(&at))
            })
        })
    }
}

/// Whether an unacknowledged urgent case should ring on-call now.
///
/// `waited_s` is how long it sat on the phone. Past `page_max_wait_s` the
/// moment is over: it heads the queue, but nobody is woken for it.
pub fn should_page(
    waited_s: i64,
    page_max_wait_s: i64,
    staffed: Option<bool>,
    page_out_of_hours: bool,
) -> bool {
    waited_s <= page_max_wait_s && (page_out_of_hours || staffed != Some(false))
}

/// What stops Send SOS being offered to drivers, besides the rota problems
/// in `schedule::go_live_problems`.
pub fn driver_sos_problems(
    response_owner: Option<&str>,
    staffed_hours: Option<&StaffedHours>,
) -> Vec<String> {
    let mut problems = Vec::new();
    if response_owner.is_none_or(|o| o.trim().is_empty()) {
        problems.push("No response owner is set.".to_string());
    }
    if staffed_hours.is_none() {
        problems.push("Staffed hours are not set.".to_string());
    }
    problems
}

/// What the case is about, as it was. No phone numbers, and no coordinates:
/// those are in `safety_case_locations`, where they expire.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CaseSnapshot {
    pub driver_name: String,
    pub plate: Option<String>,
    pub vehicle: Option<String>,
    pub vehicle_type: Option<String>,
    pub ride_status: Option<String>,
    pub rider_name: Option<String>,
    pub pickup: Option<String>,
    pub dropoff: Option<String>,
}

/// The reference a driver and an agent read out to each other.
pub fn reference_of(case_id: &str) -> String {
    format!("SW-{}", short_id(case_id))
}

fn spoken_reference(reference: &str) -> String {
    super::spell(reference)
}

/// "waited 14 min on the phone", for a page about a delayed case.
fn delay_note(waited_s: i64) -> Option<String> {
    (waited_s > DELAYED_AFTER_S)
        .then(|| format!("DELAYED {} min", waited_s / 60))
}

/// The SMS for an urgent driver case. It names nobody and no place: the
/// reporter's identity stays behind the dashboard's login.
pub fn case_page_message(
    case_id: &str,
    tier: i16,
    kind: CaseKind,
    waited_s: i64,
    driver_says_safe: bool,
    admin_url: &str,
) -> String {
    let what = match kind {
        CaseKind::Sos => "DRIVER SOS",
        CaseKind::Report => "URGENT DRIVER REPORT",
    };
    let mut notes = Vec::new();
    if tier > 1 {
        notes.push("ESCALATED (no ack)".to_string());
    }
    notes.extend(delay_note(waited_s));
    if driver_says_safe {
        notes.push("driver pressed I'm safe: NOT CONFIRMED".to_string());
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", notes.join("; "))
    };
    format!(
        "SITWEGO {what} {}{notes}. Open {}/safety/cases/{case_id}",
        reference_of(case_id),
        admin_url.trim_end_matches('/'),
    )
}

pub fn case_page_speech(
    reference: &str,
    tier: i16,
    kind: CaseKind,
    waited_s: i64,
    driver_says_safe: bool,
    open_for_s: i64,
) -> Vec<String> {
    let what = match kind {
        CaseKind::Sos => "A driver has sent an S O S.",
        CaseKind::Report => "A driver has sent an urgent safety report.",
    };
    let opening = match tier {
        1 => format!("Urgent. Sitwego safety alert. {what}"),
        2 => format!(
            "Urgent. Sitwego safety alert, escalated. {what} No one has acknowledged it for {}. You are now the responder.",
            super::spoken_age(open_for_s)
        ),
        _ => format!(
            "Urgent. Sitwego safety alert, escalated to you as manager. {what} No one has acknowledged it for {}.",
            super::spoken_age(open_for_s)
        ),
    };
    let mut details = vec![format!("Case {}.", spoken_reference(reference))];
    if waited_s > DELAYED_AFTER_S {
        details.push(format!(
            "It reached us late. It was sent {} ago.",
            super::spoken_age(waited_s + open_for_s)
        ));
    }
    if driver_says_safe {
        details.push(
            "The driver pressed I'm safe, but no one has confirmed it."
                .to_string(),
        );
    }
    vec![
        opening,
        details.join(" "),
        "Open the Sitwego safety dashboard now and acknowledge.".to_string(),
    ]
}

/// A report nobody acknowledged in time, or one an agent escalated by hand.
pub fn case_escalated_message(case_id: &str, admin_url: &str) -> String {
    format!(
        "SITWEGO SAFETY case {} has been escalated and needs an owner. Open {}/safety/cases/{case_id}",
        reference_of(case_id),
        admin_url.trim_end_matches('/'),
    )
}

pub fn case_escalated_speech(reference: &str) -> Vec<String> {
    vec![
        "Sitwego safety. A case has been escalated to you.".to_string(),
        format!("Case {}.", spoken_reference(reference)),
        "Open the Sitwego safety dashboard and take it.".to_string(),
    ]
}

pub fn case_stalled_message(
    case_id: &str,
    idle_s: i64,
    admin_url: &str,
) -> String {
    format!(
        "SITWEGO SAFETY case {} STALLED: nothing recorded for {}. Update or take over: {}/safety/cases/{case_id}",
        reference_of(case_id),
        super::spoken_age(idle_s),
        admin_url.trim_end_matches('/'),
    )
}

pub fn case_stalled_speech(reference: &str, idle_s: i64) -> Vec<String> {
    vec![
        "Sitwego safety reminder. A driver case has gone quiet.".to_string(),
        format!(
            "Case {}. Nothing has been recorded for {}.",
            spoken_reference(reference),
            super::spoken_age(idle_s)
        ),
        "Open the Sitwego safety dashboard and update it, or take it over."
            .to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).unwrap()
    }

    #[test]
    fn words_round_trip_and_match_the_json() {
        for s in CaseStatus::ALL {
            assert_eq!(s.as_str().parse(), Ok(*s));
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::json!(s.as_str())
            );
        }
        assert!("sos".parse::<ReportCategory>().is_err());
        assert!("closed".parse::<CaseStatus>().is_err());
    }

    #[test]
    fn a_driver_who_needs_help_now_is_believed() {
        for c in ReportCategory::ALL {
            assert_eq!(severity_of(*c, true), Severity::Critical);
        }
        assert_eq!(
            severity_of(ReportCategory::Threat, false),
            Severity::Critical
        );
        assert_eq!(
            severity_of(ReportCategory::Harassment, false),
            Severity::High
        );
        assert_eq!(
            severity_of(ReportCategory::Other, false),
            Severity::Standard
        );
    }

    #[test]
    fn a_case_moves_forward_and_re_opens() {
        use CaseStatus::*;
        assert_eq!(on_ack(New), Ok(Acknowledged));
        assert_eq!(on_ack(Investigating), Ok(Investigating), "take over");
        assert_eq!(on_investigate(New), Ok(Investigating));
        assert_eq!(on_resolve(New), Ok(Resolved));
        assert_eq!(on_reopen(Resolved), Ok(New));
        for s in [New, Acknowledged, Investigating] {
            assert!(on_reopen(s).is_err());
        }
        assert!(on_ack(Resolved).is_err());
        assert!(on_investigate(Resolved).is_err());
        assert!(on_resolve(Resolved).is_err());
    }

    #[test]
    fn a_wrong_phone_clock_does_not_move_the_trigger() {
        let received = at("2026-11-24T10:00:00Z").to_utc();
        // The phone thinks it is 2020, but says it waited five minutes.
        let t = trigger_time(
            at("2020-01-01T00:00:00Z"),
            at("2020-01-01T00:05:00Z"),
            received,
        );
        assert_eq!(t.at, at("2026-11-24T09:55:00Z"));
        assert!(t.delayed);

        let live = trigger_time(
            at("2030-01-01T00:00:00Z"),
            at("2030-01-01T00:00:02Z"),
            received,
        );
        assert!(!live.delayed);

        // A clock set back while it waited cannot put the trigger in the
        // future, and one set forward cannot push it back for years.
        let back = trigger_time(
            at("2026-11-24T12:00:00Z"),
            at("2026-11-24T09:00:00Z"),
            received,
        );
        assert_eq!(back.at, received.fixed_offset());
        let forward = trigger_time(
            at("2000-01-01T00:00:00Z"),
            at("2026-01-01T00:00:00Z"),
            received,
        );
        assert_eq!((received - forward.at.to_utc()).num_days(), 30);
    }

    fn hours(json: serde_json::Value) -> StaffedHours {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn staffed_hours_are_nairobi_time() {
        let h = hours(serde_json::json!({
            "tue": [["06:00", "22:00"]], "wed": [["00:00", "24:00"]],
        }));
        assert_eq!(h.validate(), Ok(()));
        // 2026-11-24 is a Tuesday; Nairobi is UTC+3.
        let covers = |t: &str| h.covers(at(t).to_utc());
        assert!(!covers("2026-11-24T02:59:00Z"));
        assert!(covers("2026-11-24T03:00:00Z"), "06:00 in Nairobi");
        assert!(covers("2026-11-24T18:59:00Z"));
        assert!(!covers("2026-11-24T19:00:00Z"), "the end is not covered");
        // Already Wednesday in Nairobi.
        assert!(covers("2026-11-24T21:00:00Z"));
        assert!(!covers("2026-11-26T09:00:00Z"), "a day left out");
    }

    #[test]
    fn nonsense_hours_are_refused() {
        for bad in [
            serde_json::json!({ "monday": [["06:00", "22:00"]] }),
            serde_json::json!({ "mon": [["22:00", "06:00"]] }),
            serde_json::json!({ "mon": [["6:00", "22:00"]] }),
            serde_json::json!({ "mon": [["06:00", "25:00"]] }),
            serde_json::json!({ "mon": [] }),
            serde_json::json!({}),
        ] {
            assert!(hours(bad.clone()).validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn paging_follows_delay_and_hours() {
        assert!(should_page(0, 7200, Some(true), true));
        assert!(should_page(7200, 7200, Some(true), true));
        assert!(!should_page(7201, 7200, Some(true), true));
        // Out of hours it pages unless that was turned off.
        assert!(should_page(0, 7200, Some(false), true));
        assert!(!should_page(0, 7200, Some(false), false));
        // No hours decided means nobody is known to be off.
        assert!(should_page(0, 7200, None, false));
    }

    #[test]
    fn send_sos_needs_an_owner_and_hours() {
        let h = hours(serde_json::json!({ "mon": [["06:00", "22:00"]] }));
        assert!(driver_sos_problems(Some("Ops lead"), Some(&h)).is_empty());
        assert_eq!(driver_sos_problems(None, None).len(), 2);
        assert_eq!(driver_sos_problems(Some("  "), Some(&h)).len(), 1);
    }

    const ID: &str = "01j9zq3x7k2m4n6p8r0t1v3x5z";

    #[test]
    fn pages_identify_the_case_and_nobody_in_it() {
        assert_eq!(
            case_page_message(ID, 1, CaseKind::Sos, 0, false, "https://a/"),
            "SITWEGO DRIVER SOS SW-1V3X5Z. Open https://a/safety/cases/01j9zq3x7k2m4n6p8r0t1v3x5z"
        );
        let late = case_page_message(ID, 2, CaseKind::Report, 900, true, "x");
        assert!(late.contains("URGENT DRIVER REPORT"));
        assert!(late.contains("ESCALATED (no ack); DELAYED 15 min"));
        assert!(late.contains("NOT CONFIRMED"));

        let speech =
            case_page_speech("SW-1V3X5Z", 1, CaseKind::Sos, 0, false, 5);
        assert!(speech[0].starts_with("Urgent."));
        assert_eq!(speech[1], "Case S, W, 1, V, 3, X, 5, Z.");
        let late =
            case_page_speech("SW-1V3X5Z", 3, CaseKind::Sos, 900, false, 60);
        assert!(late[1].contains("It was sent 16 minutes ago."));
    }
}
