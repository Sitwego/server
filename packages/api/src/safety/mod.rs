//! Safety incidents: the rider's emergency button reaching a person on call.
//!
//! Spec: mobility-customer `docs/safety/emergency-incidents.md` (phase 1).
//!
//! The shape, in one paragraph: there is **one incident per ride**. Opening
//! the in-ride safety sheet creates it in `watching` (a signal, nobody is
//! paged). Pressing "Alert Sitwego Safety" moves it to `open`, which pages the
//! tier-1 on-call at once; the escalator pages tier 2 and then tier 3 while
//! it stays unacknowledged, and then keeps paging until somebody does. "I'm
//! safe" does not stop that: only a person acknowledging the incident does. A new alert after the incident was closed
//! re-opens the same row and pages every tier again. Nothing is ever deleted:
//! every trigger, page and admin action is an event on the incident.
//!
//! This module holds the rules as pure functions so they can be tested
//! without a database; `queries::safety` applies them under a row lock.

pub mod cases;
pub mod paging;
pub mod routes;
pub mod schedule;
pub mod share;
pub mod voice;

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Where an incident is in its life. Stored as TEXT (see the migration).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentStatus {
    /// The rider opened the safety sheet. Recorded, not paged, not queued.
    Watching,
    /// Alert raised and nobody has acknowledged it: on-call is being paged.
    Open,
    Acknowledged,
    InProgress,
    /// The rider said they are safe. Still needs an agent's review: an
    /// incident is never closed by the rider alone (they may be coerced).
    RiderSafe,
    Resolved,
}

impl IncidentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Watching => "watching",
            Self::Open => "open",
            Self::Acknowledged => "acknowledged",
            Self::InProgress => "in_progress",
            Self::RiderSafe => "rider_safe",
            Self::Resolved => "resolved",
        }
    }

    /// Alerted and not yet closed: on the dashboard queue.
    pub fn is_live(self) -> bool {
        matches!(
            self,
            Self::Open
                | Self::Acknowledged
                | Self::InProgress
                | Self::RiderSafe
        )
    }
}

impl fmt::Display for IncidentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for IncidentStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "watching" => Self::Watching,
            "open" => Self::Open,
            "acknowledged" => Self::Acknowledged,
            "in_progress" => Self::InProgress,
            "rider_safe" => Self::RiderSafe,
            "resolved" => Self::Resolved,
            other => return Err(format!("unknown incident status {other:?}")),
        })
    }
}

/// What made the rider app report. Phase 3 adds the automatic checks
/// (`route_deviation`, `long_stop`, `unanswered_check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentSource {
    /// The safety sheet was opened. A signal, never paged.
    SheetOpened,
    /// "Alert Sitwego Safety" was pressed. Always paged.
    AlertSafetyTeam,
}

impl IncidentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SheetOpened => "sheet_opened",
            Self::AlertSafetyTeam => "alert_safety_team",
        }
    }
}

/// How an incident ended. Matches the migration's CHECK constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentOutcome {
    RiderSafe,
    PoliceInvolved,
    Medical,
    FalseAlarm,
    DriverActioned,
    Other,
}

impl IncidentOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RiderSafe => "rider_safe",
            Self::PoliceInvolved => "police_involved",
            Self::Medical => "medical",
            Self::FalseAlarm => "false_alarm",
            Self::DriverActioned => "driver_actioned",
            Self::Other => "other",
        }
    }
}

/// Something an agent did about an incident, logged on its timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAction {
    CalledRider,
    CalledDriver,
    CalledPolice,
    NotifiedContact,
}

impl AgentAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CalledRider => "called_rider",
            Self::CalledDriver => "called_driver",
            Self::CalledPolice => "called_police",
            Self::NotifiedContact => "notified_contact",
        }
    }
}

/// The effect of a rider trigger on the ride's incident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerEffect {
    /// Logged on the timeline; the status does not change and nobody is
    /// paged (already live, or only the sheet was opened).
    Recorded,
    /// The incident becomes `open` and on-call is paged. `reopened` when it
    /// had been closed (or marked safe) before: a new paging round.
    Opened { reopened: bool },
}

/// Applies a rider trigger. `current` is `None` when the ride has no incident
/// yet (it is then created in `watching`, or straight in `open` for an alert).
pub fn on_trigger(
    current: Option<IncidentStatus>,
    source: IncidentSource,
) -> TriggerEffect {
    use IncidentStatus::*;
    match (source, current) {
        (IncidentSource::SheetOpened, _) => TriggerEffect::Recorded,
        (IncidentSource::AlertSafetyTeam, None | Some(Watching)) => {
            TriggerEffect::Opened { reopened: false }
        }
        (IncidentSource::AlertSafetyTeam, Some(RiderSafe | Resolved)) => {
            TriggerEffect::Opened { reopened: true }
        }
        // Already live: a repeat press must never page again or fork a
        // second incident. It is still recorded, so the agent can see it.
        (
            IncidentSource::AlertSafetyTeam,
            Some(Open | Acknowledged | InProgress),
        ) => TriggerEffect::Recorded,
    }
}

/// Why an admin transition was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionError(pub String);

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn refuse(what: &str, from: IncidentStatus) -> TransitionError {
    TransitionError(format!("cannot {what} an incident that is {from}"))
}

/// An agent takes the incident. Stops escalation. Also used to take over an
/// incident someone else acknowledged, or to pick up one the rider marked
/// safe (which keeps that status until it is resolved).
pub fn on_ack(from: IncidentStatus) -> Result<IncidentStatus, TransitionError> {
    use IncidentStatus::*;
    match from {
        Open => Ok(Acknowledged),
        Acknowledged | InProgress | RiderSafe => Ok(from),
        Watching | Resolved => Err(refuse("acknowledge", from)),
    }
}

/// An agent logged an action (called the rider, the police...). Doing
/// something is an implicit acknowledgement.
pub fn on_action(
    from: IncidentStatus,
) -> Result<IncidentStatus, TransitionError> {
    use IncidentStatus::*;
    match from {
        Open | Acknowledged | InProgress => Ok(InProgress),
        RiderSafe => Ok(RiderSafe),
        Watching | Resolved => Err(refuse("log an action on", from)),
    }
}

/// Closing with an outcome. Only alerted incidents can be resolved; a
/// `watching` one was never raised.
pub fn on_resolve(
    from: IncidentStatus,
) -> Result<IncidentStatus, TransitionError> {
    use IncidentStatus::*;
    match from {
        Open | Acknowledged | InProgress | RiderSafe => Ok(Resolved),
        Watching | Resolved => Err(refuse("resolve", from)),
    }
}

/// The rider pressed "I'm safe". `None` means nothing changes (no live
/// incident); it is still recorded on the timeline.
pub fn on_rider_safe(from: IncidentStatus) -> Option<IncidentStatus> {
    use IncidentStatus::*;
    match from {
        Open | Acknowledged | InProgress => Some(RiderSafe),
        Watching | RiderSafe | Resolved => None,
    }
}

/// Who and what, frozen when the incident is created. Phone numbers are not
/// here on purpose: they stay encrypted on `profile` and are decrypted per
/// admin read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct IncidentSnapshot {
    pub ride_status: String,
    pub fare: Option<f64>,
    pub rider_name: String,
    pub driver_name: Option<String>,
    pub plate: Option<String>,
    pub vehicle_colour: Option<String>,
    pub vehicle_make: Option<String>,
    pub vehicle_model: Option<String>,
    pub vehicle_type: Option<String>,
    pub pickup: Option<SnapshotPlace>,
    pub dropoff: Option<SnapshotPlace>,
    /// The booked pickup -> destination route, `[lng, lat]`, copied from the
    /// dispatcher's short-lived cache so the incident keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Vec<[f64; 2]>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SnapshotPlace {
    pub lat: f64,
    pub lng: f64,
    pub label: Option<String>,
}

/// Six characters agents can read out on a call: the tail of the ULID (its
/// random part), upper-cased.
pub fn short_id(incident_id: &str) -> String {
    let tail = incident_id.len().saturating_sub(6);
    incident_id[tail..].to_ascii_uppercase()
}

/// The SMS sent to on-call. Kept short (it is often read on a lock screen)
/// and free of phone numbers: the link is where the details are, behind the
/// dashboard's login.
pub fn page_message(
    incident_id: &str,
    tier: i16,
    snapshot: &IncidentSnapshot,
    rider_says_safe: bool,
    admin_url: &str,
) -> String {
    let prefix = match tier {
        1 => "SITWEGO SOS",
        _ => "SITWEGO SOS ESCALATED (no ack)",
    };
    let vehicle = [
        snapshot.vehicle_colour.as_deref(),
        snapshot.vehicle_make.as_deref(),
        snapshot.vehicle_model.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.trim().is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    let car = match (snapshot.plate.as_deref(), vehicle.is_empty()) {
        (Some(plate), false) => format!("{plate} ({vehicle})"),
        (Some(plate), true) => plate.to_string(),
        (None, false) => vehicle,
        (None, true) => "unknown car".to_string(),
    };
    let route = match (
        snapshot.pickup.as_ref().and_then(|p| p.label.as_deref()),
        snapshot.dropoff.as_ref().and_then(|p| p.label.as_deref()),
    ) {
        (Some(from), Some(to)) => format!(" {from} -> {to}."),
        (Some(from), None) => format!(" From {from}."),
        _ => String::new(),
    };
    format!(
        "{prefix} {}: {} in {car}.{route}{} Open {}/safety/{incident_id}",
        short_id(incident_id),
        snapshot.rider_name,
        if rider_says_safe {
            " Rider pressed I'm safe: NOT CONFIRMED."
        } else {
            ""
        },
        admin_url.trim_end_matches('/'),
    )
}

/// Sent to tier 1 when the rider marks themselves safe on an incident that
/// had been paged, so nobody keeps dialling a rider who is fine — while making
/// clear it still needs a human to close it.
pub fn rider_safe_message(incident_id: &str, admin_url: &str) -> String {
    format!(
        "SITWEGO SOS {}: rider marked themselves SAFE. Still needs review: {}/safety/{incident_id}",
        short_id(incident_id),
        admin_url.trim_end_matches('/'),
    )
}

/// A way of reaching someone on the rota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PageChannel {
    /// A Twilio voice call reading the alert out.
    Call,
    Sms,
}

impl PageChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Sms => "sms",
        }
    }
}

/// Parses `SAFETY_PAGE_CHANNELS` ("call,sms"). Unknown entries are ignored;
/// an empty or useless value falls back to both, because configuring paging
/// down to nothing must not be possible by typo.
pub fn page_channels(raw: &str) -> Vec<PageChannel> {
    let mut channels = Vec::new();
    for part in raw.split(',').map(|p| p.trim().to_ascii_lowercase()) {
        let channel = match part.as_str() {
            "call" | "voice" => PageChannel::Call,
            "sms" | "text" => PageChannel::Sms,
            _ => continue,
        };
        if !channels.contains(&channel) {
            channels.push(channel);
        }
    }
    if channels.is_empty() {
        vec![PageChannel::Call, PageChannel::Sms]
    } else {
        channels
    }
}

/// "KDX 117E" -> "K, D, X, 1, 1, 7, E": text-to-speech reads a plate as a
/// word otherwise, and a plate is no use unless it can be written down.
pub fn spell(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// "just now", "1 minute", "3 minutes": how long, said aloud.
pub(crate) fn spoken_age(seconds: i64) -> String {
    match seconds.max(0) / 60 {
        0 => "under a minute".to_string(),
        1 => "1 minute".to_string(),
        m => format!("{m} minutes"),
    }
}

/// "90 seconds" under two minutes (where the exact figure matters), else
/// whole minutes.
fn spoken_countdown(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 120 {
        format!("{s} seconds")
    } else {
        format!("{} minutes", s / 60)
    }
}

fn vehicle_words(snapshot: &IncidentSnapshot) -> String {
    [
        snapshot.vehicle_colour.as_deref(),
        snapshot.vehicle_make.as_deref(),
        snapshot.vehicle_model.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.trim().is_empty())
    .collect::<Vec<_>>()
    .join(" ")
}

/// What a page call says, as parts read with a pause between them; the call
/// plays the whole set three times. Built to be acted on in ~15 seconds:
///
/// 1. urgency first (the first words are often lost while answering), and
///    for tiers 2 and 3, that the previous tier did not respond;
/// 2. who and which car (plate letter by letter), the trip, and for tier 1
///    how long the rider has been waiting;
/// 3. what to do, and what happens if nobody does.
///
/// `open_for_s` is how long the incident has gone unacknowledged;
/// `next_tier_in_s` is when the next tier will be paged, if there is one.
pub fn page_speech(
    tier: i16,
    snapshot: &IncidentSnapshot,
    rider_says_safe: bool,
    open_for_s: i64,
    next_tier_in_s: Option<i64>,
) -> Vec<String> {
    let waited = spoken_age(open_for_s);
    let opening = match tier {
        1 => "Urgent. Sitwego safety alert. A rider needs help.".to_string(),
        2 => format!(
            "Urgent. Sitwego safety alert, escalated. No one has acknowledged it for {waited}. You are now the responder."
        ),
        _ => format!(
            "Urgent. Sitwego safety alert, escalated to you as manager. No one has acknowledged it for {waited}."
        ),
    };

    let mut details = vec![format!("Rider: {}.", snapshot.rider_name)];
    if let Some(plate) =
        snapshot.plate.as_deref().filter(|p| !p.trim().is_empty())
    {
        details.push(format!("Car: {}.", spell(plate)));
    }
    let vehicle = vehicle_words(snapshot);
    if !vehicle.is_empty() {
        details.push(format!("A {vehicle}."));
    }
    if let (Some(from), Some(to)) = (
        snapshot.pickup.as_ref().and_then(|p| p.label.as_deref()),
        snapshot.dropoff.as_ref().and_then(|p| p.label.as_deref()),
    ) {
        details.push(format!("Trip from {from} to {to}."));
    }
    if tier == 1 {
        details.push(if open_for_s < 60 {
            "Alert raised just now.".to_string()
        } else {
            format!("Alert raised {waited} ago.")
        });
    }
    if rider_says_safe {
        details.push(
            "The rider pressed I'm safe, but no one has confirmed it."
                .to_string(),
        );
    }

    let next = match (tier, next_tier_in_s) {
        (1, Some(s)) => format!(
            " If no one acknowledges, the backup will be called in {}.",
            spoken_countdown(s)
        ),
        (2, Some(s)) => format!(
            " If no one acknowledges, the manager will be called in {}.",
            spoken_countdown(s)
        ),
        _ => String::new(),
    };
    let action =
        format!("Open the Sitwego safety dashboard now and acknowledge.{next}");

    vec![opening, details.join(" "), action]
}

/// Brings an acknowledged incident that has gone quiet back to on-call.
pub fn stalled_message(
    incident_id: &str,
    idle_s: i64,
    assigned_name: Option<&str>,
    admin_url: &str,
) -> String {
    format!(
        "SITWEGO SOS {} STALLED: nothing recorded for {}, with {}. Update or take over: {}/safety/{incident_id}",
        short_id(incident_id),
        spoken_age(idle_s),
        assigned_name.unwrap_or("an agent"),
        admin_url.trim_end_matches('/'),
    )
}

pub fn stalled_speech(
    snapshot: &IncidentSnapshot,
    idle_s: i64,
    assigned_name: Option<&str>,
) -> Vec<String> {
    let car = snapshot
        .plate
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|p| format!(" Car: {}.", spell(p)))
        .unwrap_or_default();
    vec![
        "Sitwego safety reminder. An incident has gone quiet.".to_string(),
        format!(
            "Rider: {}.{car} It is with {}, and nothing has been recorded for {}.",
            snapshot.rider_name,
            assigned_name.unwrap_or("an agent"),
            spoken_age(idle_s),
        ),
        "Open the Sitwego safety dashboard and update it, or take it over."
            .to_string(),
    ]
}

/// Tier 1 is told the rider pressed "I'm safe". Names the car, which is how the agent knows
/// the incident; the incident number is unreadable on a call.
pub fn rider_safe_speech(snapshot: &IncidentSnapshot) -> Vec<String> {
    let car = snapshot
        .plate
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|p| format!(" in car {}", spell(p)))
        .unwrap_or_default();
    vec![
        "Sitwego safety update.".to_string(),
        format!(
            "The rider {}{car} has marked themselves safe.",
            snapshot.rider_name
        ),
        "Please still review the incident on the Sitwego safety dashboard."
            .to_string(),
    ]
}

pub fn test_speech(name: &str, tier: i16) -> Vec<String> {
    vec![
        "This is a Sitwego safety test call.".to_string(),
        format!("It is for {name}, on call at tier {tier}."),
        "No action is needed. Goodbye.".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::IncidentStatus::*;
    use super::*;

    const ALL: [IncidentStatus; 6] = [
        Watching,
        Open,
        Acknowledged,
        InProgress,
        RiderSafe,
        Resolved,
    ];

    #[test]
    fn status_round_trips_through_text() {
        for s in ALL {
            assert_eq!(s.as_str().parse::<IncidentStatus>(), Ok(s));
        }
        assert!("closed".parse::<IncidentStatus>().is_err());
    }

    #[test]
    fn opening_the_sheet_never_pages() {
        assert_eq!(
            on_trigger(None, IncidentSource::SheetOpened),
            TriggerEffect::Recorded
        );
        for s in ALL {
            assert_eq!(
                on_trigger(Some(s), IncidentSource::SheetOpened),
                TriggerEffect::Recorded
            );
        }
    }

    #[test]
    fn first_alert_opens() {
        for current in [None, Some(Watching)] {
            assert_eq!(
                on_trigger(current, IncidentSource::AlertSafetyTeam),
                TriggerEffect::Opened { reopened: false }
            );
        }
    }

    /// A repeat press on a live incident is logged, not re-paged.
    #[test]
    fn repeat_alert_on_a_live_incident_only_records() {
        for s in [Open, Acknowledged, InProgress] {
            assert_eq!(
                on_trigger(Some(s), IncidentSource::AlertSafetyTeam),
                TriggerEffect::Recorded
            );
        }
    }

    /// "I'm safe" may have been pressed under duress, and a resolved ride can
    /// go wrong again: either way a new alert must page again.
    #[test]
    fn alert_after_safe_or_resolved_reopens() {
        for s in [RiderSafe, Resolved] {
            assert_eq!(
                on_trigger(Some(s), IncidentSource::AlertSafetyTeam),
                TriggerEffect::Opened { reopened: true }
            );
        }
    }

    #[test]
    fn ack_rules() {
        assert_eq!(on_ack(Open), Ok(Acknowledged));
        for s in [Acknowledged, InProgress, RiderSafe] {
            assert_eq!(on_ack(s), Ok(s), "take-over keeps {s}");
        }
        assert!(on_ack(Watching).is_err());
        assert!(on_ack(Resolved).is_err());
    }

    #[test]
    fn action_implies_ack_and_keeps_rider_safe() {
        for s in [Open, Acknowledged, InProgress] {
            assert_eq!(on_action(s), Ok(InProgress));
        }
        assert_eq!(on_action(RiderSafe), Ok(RiderSafe));
        assert!(on_action(Watching).is_err());
        assert!(on_action(Resolved).is_err());
    }

    #[test]
    fn only_raised_incidents_resolve() {
        for s in [Open, Acknowledged, InProgress, RiderSafe] {
            assert_eq!(on_resolve(s), Ok(Resolved));
        }
        assert!(on_resolve(Watching).is_err());
        assert!(on_resolve(Resolved).is_err());
    }

    #[test]
    fn rider_safe_only_changes_live_incidents() {
        for s in [Open, Acknowledged, InProgress] {
            assert_eq!(on_rider_safe(s), Some(RiderSafe));
        }
        for s in [Watching, RiderSafe, Resolved] {
            assert_eq!(on_rider_safe(s), None);
        }
    }

    #[test]
    fn short_id_is_the_upper_tail() {
        assert_eq!(short_id("01j9zq3x7k2m4n6p8r0t1v3x5z"), "1V3X5Z");
        assert_eq!(short_id("abc"), "ABC");
    }

    fn snapshot() -> IncidentSnapshot {
        IncidentSnapshot {
            ride_status: "Inprogress".into(),
            rider_name: "Wanjiru".into(),
            plate: Some("KDA 123X".into()),
            vehicle_colour: Some("White".into()),
            vehicle_make: Some("Toyota".into()),
            vehicle_model: Some("Axio".into()),
            pickup: Some(SnapshotPlace {
                lat: -1.28,
                lng: 36.82,
                label: Some("Westlands".into()),
            }),
            dropoff: Some(SnapshotPlace {
                lat: -1.3,
                lng: 36.8,
                label: Some("Kilimani".into()),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn page_message_names_the_car_and_links_the_incident() {
        let msg = page_message(
            "01j9zq3x7k2m4n6p8r0t1v3x5z",
            1,
            &snapshot(),
            false,
            "https://admin.sitwego.com/",
        );
        assert_eq!(
            msg,
            "SITWEGO SOS 1V3X5Z: Wanjiru in KDA 123X (White Toyota Axio). \
             Westlands -> Kilimani. Open https://admin.sitwego.com/safety/01j9zq3x7k2m4n6p8r0t1v3x5z"
        );
    }

    #[test]
    fn escalated_pages_say_so() {
        let msg = page_message(
            "01j9zq3x7k2m4n6p8r0t1v3x5z",
            2,
            &snapshot(),
            false,
            "x",
        );
        assert!(msg.starts_with("SITWEGO SOS ESCALATED (no ack) 1V3X5Z"));
    }

    #[test]
    fn page_message_survives_missing_details() {
        let s = IncidentSnapshot {
            rider_name: "Ali".into(),
            ..Default::default()
        };
        assert_eq!(
            page_message("01j9zq3x7k2m4n6p8r0t1v3x5z", 1, &s, false, "x"),
            "SITWEGO SOS 1V3X5Z: Ali in unknown car. Open x/safety/01j9zq3x7k2m4n6p8r0t1v3x5z"
        );
    }

    #[test]
    fn channels_parse_and_never_end_up_empty() {
        assert_eq!(
            page_channels("call,sms"),
            vec![PageChannel::Call, PageChannel::Sms]
        );
        assert_eq!(page_channels(" SMS "), vec![PageChannel::Sms]);
        assert_eq!(page_channels("voice, call"), vec![PageChannel::Call]);
        assert_eq!(
            page_channels(""),
            vec![PageChannel::Call, PageChannel::Sms]
        );
        assert_eq!(
            page_channels("pigeon"),
            vec![PageChannel::Call, PageChannel::Sms]
        );
    }

    #[test]
    fn plates_are_spelled_out() {
        assert_eq!(spell("KDX 117E"), "K, D, X, 1, 1, 7, E");
        assert_eq!(spell("1v3x5z"), "1, V, 3, X, 5, Z");
    }

    #[test]
    fn tier1_speech_leads_with_urgency_and_says_when_the_backup_is_called() {
        let parts = page_speech(1, &snapshot(), false, 70, Some(20));
        assert_eq!(
            parts,
            vec![
                "Urgent. Sitwego safety alert. A rider needs help.",
                "Rider: Wanjiru. Car: K, D, A, 1, 2, 3, X. A White Toyota Axio. \
                 Trip from Westlands to Kilimani. Alert raised 1 minute ago.",
                "Open the Sitwego safety dashboard now and acknowledge. \
                 If no one acknowledges, the backup will be called in 20 seconds.",
            ]
        );
        assert!(
            page_speech(1, &snapshot(), false, 5, Some(85))[1]
                .ends_with("Alert raised just now.")
        );
    }

    #[test]
    fn escalated_speech_says_who_failed_to_respond_and_what_is_next() {
        let t2 = page_speech(2, &snapshot(), false, 125, Some(55));
        assert!(t2[0].contains("No one has acknowledged it for 2 minutes. You are now the responder."));
        assert!(!t2[1].contains("Alert raised"));
        assert!(t2[2].ends_with("the manager will be called in 55 seconds."));

        let t3 = page_speech(3, &snapshot(), false, 190, None);
        assert!(t3[0].contains("escalated to you as manager"));
        assert_eq!(
            t3[2],
            "Open the Sitwego safety dashboard now and acknowledge."
        );
    }

    #[test]
    fn speech_survives_missing_details() {
        let s = IncidentSnapshot {
            rider_name: "Ali".into(),
            ..Default::default()
        };
        assert_eq!(
            page_speech(1, &s, false, 0, None)[1],
            "Rider: Ali. Alert raised just now."
        );
        assert_eq!(
            rider_safe_speech(&s)[1],
            "The rider Ali has marked themselves safe."
        );
    }

    /// They may have been made to press it, so a page must not read as a
    /// stand-down.
    #[test]
    fn an_unconfirmed_safe_is_still_an_emergency() {
        let msg = page_message(
            "01j9zq3x7k2m4n6p8r0t1v3x5z",
            2,
            &snapshot(),
            true,
            "x",
        );
        assert!(msg.starts_with("SITWEGO SOS ESCALATED"));
        assert!(msg.contains("NOT CONFIRMED"));
        let speech = page_speech(2, &snapshot(), true, 125, None);
        assert!(speech[0].starts_with("Urgent."));
        assert!(speech[1].contains("no one has confirmed it"));
    }

    #[test]
    fn stall_reminders_say_who_has_it_and_for_how_long() {
        let id = "01j9zq3x7k2m4n6p8r0t1v3x5z";
        assert_eq!(
            stalled_message(id, 620, Some("Amina"), "https://a/"),
            "SITWEGO SOS 1V3X5Z STALLED: nothing recorded for 10 minutes, with Amina. \
             Update or take over: https://a/safety/01j9zq3x7k2m4n6p8r0t1v3x5z"
        );
        let speech = stalled_speech(&snapshot(), 620, None);
        assert!(speech[1].contains("It is with an agent"));
    }

    #[test]
    fn countdowns_read_naturally() {
        assert_eq!(spoken_countdown(90), "90 seconds");
        assert_eq!(spoken_countdown(240), "4 minutes");
        assert_eq!(spoken_age(59), "under a minute");
        assert_eq!(spoken_age(185), "3 minutes");
    }
}
