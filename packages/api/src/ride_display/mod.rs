//! Rider-facing ride display snapshots: what the rider app shows on Android
//! notification surfaces (Live Updates) while a ride is active.
//!
//! One self-contained snapshot per change, numbered by a per-ride revision
//! (`ride_display_state.revision`) that realtime, push and the snapshot
//! endpoint all share. Nothing here ingests GPS or decides ride state: the
//! inputs are the committed `ride_requests` status, the ride info cached at
//! accept and the driver's last fix, all written by the existing handlers.
//!
//! This file is the pure part: the contract, the stage mapping, the ETA and
//! progress arithmetic and the coalescing rule. `store` owns the revision row,
//! `dispatch` the push, `publish` ties them to the handlers.
//! Contract and operations: docs/live-updates/README.md.

pub mod dispatch;
pub mod http;
pub mod publish;
pub mod store;

use chrono::{DateTime, Utc};
use geo::{Distance, Haversine, Point};
use serde::{Deserialize, Serialize};

use crate::schemas::ride_request::RideRequestStatus;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Back with dispatch: nothing to show, and no driver may stay visible.
    Matching,
    DriverArriving,
    DriverArrived,
    OnTrip,
    Ended,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Pickup,
    Destination,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Completed,
    Cancelled,
    Expired,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgressBasis {
    /// Distance covered along the routed leg.
    RouteDistance,
    /// Straight-line distance left against the routed leg length; used when
    /// the leg geometry was not cached.
    DirectDistance,
    /// The phase is over (driver at the pickup).
    PhaseComplete,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// 0.0..=1.0 of the current phase.
    pub fraction: f64,
    pub basis: ProgressBasis,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DriverDisplay {
    /// First name and last initial.
    pub name: String,
    /// Colour, make and model, as far as they are known.
    pub vehicle: Option<String>,
    pub plate: Option<String>,
}

/// The wire contract. Times are UTC epoch milliseconds from this server's
/// clock, distances metres. `null` always means "not known", never zero.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub schema_version: u32,
    pub event_id: String,
    pub ride_id: String,
    pub rider_id: String,
    /// Strictly increasing per ride; the only ordering a client may use.
    pub revision: i64,
    /// Orders rides against each other: a later ride of the same rider always
    /// has a later value.
    pub ride_created_at: i64,
    /// `ride_requests.request_status` as this revision saw it.
    pub state: String,
    pub stage: Stage,
    pub phase: Option<Phase>,
    pub terminal: bool,
    pub end_reason: Option<EndReason>,
    /// Changes when the ride changes driver. `null` while matching.
    pub assignment_id: Option<String>,
    pub server_updated_at: i64,
    pub location_observed_at: Option<i64>,
    pub eta_calculated_at: Option<i64>,
    pub estimated_arrival_at: Option<i64>,
    pub remaining_distance_m: Option<i64>,
    pub progress: Option<Progress>,
    pub driver: Option<DriverDisplay>,
    /// After this the ETA must not be shown as a precise figure.
    pub eta_fresh_until: Option<i64>,
    /// After this the whole display is stale and is removed unless a newer
    /// snapshot arrived. Removing it says nothing about the ride itself.
    pub expires_at: i64,
}

pub fn is_terminal(status: RideRequestStatus) -> bool {
    matches!(
        status,
        RideRequestStatus::Completed
            | RideRequestStatus::Canceled
            | RideRequestStatus::Expired
            | RideRequestStatus::Failed
    )
}

pub fn stage_of(status: RideRequestStatus, driver_arrived: bool) -> Stage {
    match status {
        RideRequestStatus::New => Stage::Matching,
        RideRequestStatus::Accepted if driver_arrived => Stage::DriverArrived,
        RideRequestStatus::Accepted => Stage::DriverArriving,
        RideRequestStatus::Arrived | RideRequestStatus::Waitingforrider => {
            Stage::DriverArrived
        }
        RideRequestStatus::Inprogress => Stage::OnTrip,
        RideRequestStatus::Completed
        | RideRequestStatus::Canceled
        | RideRequestStatus::Expired
        | RideRequestStatus::Failed => Stage::Ended,
    }
}

fn end_reason_of(status: RideRequestStatus) -> Option<EndReason> {
    match status {
        RideRequestStatus::Completed => Some(EndReason::Completed),
        RideRequestStatus::Canceled => Some(EndReason::Cancelled),
        RideRequestStatus::Expired => Some(EndReason::Expired),
        RideRequestStatus::Failed => Some(EndReason::Failed),
        _ => None,
    }
}

/// The committed facts about the ride, as one revision saw them.
#[derive(Debug, Clone)]
pub struct RideFacts {
    pub ride_id: String,
    pub rider_id: String,
    pub driver_id: String,
    pub status: RideRequestStatus,
    pub ride_created_at: DateTime<Utc>,
    pub driver_arrived: bool,
    /// Routed trip duration (seconds) from the booking.
    pub trip_duration_secs: Option<f64>,
}

/// What existing tracking knows: the legs routed at offer and accept time and
/// the driver's last fix. `(lon, lat)` vertices, like every cached polyline.
#[derive(Debug, Clone, Default)]
pub struct TrackingFacts {
    /// `(lon, lat)` of the last fix and when this server received it.
    pub position: Option<(f64, f64)>,
    pub observed_at: Option<DateTime<Utc>>,
    pub to_pickup_line: Option<Vec<(f64, f64)>>,
    pub trip_line: Option<Vec<(f64, f64)>>,
    pub pickup: Option<(f64, f64)>,
    pub pickup_duration_secs: Option<f64>,
    pub pickup_distance_m: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct Tunables {
    /// A fix older than this gives no ETA.
    pub fix_max_age_secs: i64,
    /// How long an ETA stays presentable after its fix.
    pub eta_fresh_secs: i64,
    /// Lifetime of the display without a newer snapshot.
    pub display_lifetime_secs: i64,
    /// Further than this from the routed leg, the leg says nothing reliable.
    pub off_route_m: f64,
}

impl Default for Tunables {
    fn default() -> Self {
        Self {
            fix_max_age_secs: 60,
            eta_fresh_secs: 90,
            display_lifetime_secs: 900,
            off_route_m: 150.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegEstimate {
    pub remaining_m: f64,
    pub fraction: f64,
    pub eta_secs: Option<i64>,
    pub basis: ProgressBasis,
}

fn haversine_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    Haversine::distance(Point::new(a.0, a.1), Point::new(b.0, b.1))
}

/// Where `position` stands on `line`: the distance left to its end and the
/// share already covered. `None` when the line is degenerate or the position
/// is further than `off_route_m` from it. The ETA scales the leg's routed
/// duration by the share left, so it only ever moves with the driver.
pub fn estimate_on_route(
    line: &[(f64, f64)],
    position: (f64, f64),
    routed_duration_secs: Option<f64>,
    off_route_m: f64,
) -> Option<LegEstimate> {
    if line.len() < 2 {
        return None;
    }
    // Local flat projection around the position: accurate to well under a
    // metre at the scale of a city leg.
    let lat0 = position.1.to_radians();
    let to_xy = |p: (f64, f64)| {
        (
            (p.0 - position.0).to_radians() * lat0.cos() * 6_371_000.0,
            (p.1 - position.1).to_radians() * 6_371_000.0,
        )
    };

    let mut total = 0.0;
    let mut lengths = Vec::with_capacity(line.len() - 1);
    for pair in line.windows(2) {
        let len = haversine_m(pair[0], pair[1]);
        lengths.push(len);
        total += len;
    }
    if total <= 0.0 {
        return None;
    }

    let mut best: Option<(f64, usize, f64)> = None;
    for (i, pair) in line.windows(2).enumerate() {
        let (ax, ay) = to_xy(pair[0]);
        let (bx, by) = to_xy(pair[1]);
        let (dx, dy) = (bx - ax, by - ay);
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 0.0 {
            ((-ax * dx - ay * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (px, py) = (ax + t * dx, ay + t * dy);
        let dist = (px * px + py * py).sqrt();
        if best.is_none_or(|(d, _, _)| dist < d) {
            best = Some((dist, i, t));
        }
    }
    let (dist, segment, t) = best?;
    if dist > off_route_m {
        return None;
    }

    let remaining = (1.0 - t) * lengths[segment]
        + lengths[segment + 1..].iter().sum::<f64>();
    let left = (remaining / total).clamp(0.0, 1.0);
    Some(LegEstimate {
        remaining_m: remaining,
        fraction: 1.0 - left,
        eta_secs: routed_duration_secs
            .filter(|d| *d > 0.0)
            .map(|d| (d * left).round() as i64),
        basis: ProgressBasis::RouteDistance,
    })
}

/// The pickup leg without its geometry: straight-line distance left against
/// the routed distance. Coarser than the route, and labelled as such.
pub fn estimate_direct(
    position: (f64, f64),
    target: (f64, f64),
    routed_distance_m: Option<f64>,
    routed_duration_secs: Option<f64>,
) -> Option<LegEstimate> {
    let total = routed_distance_m.filter(|d| *d > 0.0)?;
    let remaining = haversine_m(position, target);
    let left = (remaining / total).clamp(0.0, 1.0);
    Some(LegEstimate {
        remaining_m: remaining,
        fraction: 1.0 - left,
        eta_secs: routed_duration_secs
            .filter(|d| *d > 0.0)
            .map(|d| (d * left).round() as i64),
        basis: ProgressBasis::DirectDistance,
    })
}

fn leg_estimate(
    stage: Stage,
    facts: &RideFacts,
    tracking: &TrackingFacts,
    now: DateTime<Utc>,
    tunables: &Tunables,
) -> Option<LegEstimate> {
    let position = tracking.position?;
    let observed_at = tracking.observed_at?;
    if (now - observed_at).num_seconds() > tunables.fix_max_age_secs {
        return None;
    }
    match stage {
        Stage::DriverArriving => tracking
            .to_pickup_line
            .as_deref()
            .and_then(|line| {
                estimate_on_route(
                    line,
                    position,
                    tracking.pickup_duration_secs,
                    tunables.off_route_m,
                )
            })
            .or_else(|| {
                // Only when the leg was never cached; an off-route driver
                // gets no figure rather than a straight-line guess.
                if tracking.to_pickup_line.is_some() {
                    return None;
                }
                estimate_direct(
                    position,
                    tracking.pickup?,
                    tracking.pickup_distance_m,
                    tracking.pickup_duration_secs,
                )
            }),
        Stage::OnTrip => tracking.trip_line.as_deref().and_then(|line| {
            estimate_on_route(
                line,
                position,
                facts.trip_duration_secs,
                tunables.off_route_m,
            )
        }),
        _ => None,
    }
}

/// The estimate the coalescing rule compares between fixes.
pub fn current_eta_secs(
    facts: &RideFacts,
    tracking: &TrackingFacts,
    now: DateTime<Utc>,
    tunables: &Tunables,
) -> Option<i64> {
    let stage = stage_of(facts.status, facts.driver_arrived);
    leg_estimate(stage, facts, tracking, now, tunables).and_then(|e| e.eta_secs)
}

pub fn build(
    revision: i64,
    event_id: String,
    now: DateTime<Utc>,
    facts: &RideFacts,
    tracking: &TrackingFacts,
    driver: Option<DriverDisplay>,
    tunables: &Tunables,
) -> Snapshot {
    let stage = stage_of(facts.status, facts.driver_arrived);
    let terminal = is_terminal(facts.status);
    let phase = match stage {
        Stage::DriverArriving | Stage::DriverArrived => Some(Phase::Pickup),
        Stage::OnTrip => Some(Phase::Destination),
        Stage::Matching | Stage::Ended => None,
    };
    let estimate = leg_estimate(stage, facts, tracking, now, tunables);
    let progress = match stage {
        Stage::DriverArrived => Some(Progress {
            fraction: 1.0,
            basis: ProgressBasis::PhaseComplete,
        }),
        _ => estimate.map(|e| Progress {
            fraction: (e.fraction * 1000.0).round() / 1000.0,
            basis: e.basis,
        }),
    };
    let observed_ms = tracking.observed_at.map(|t| t.timestamp_millis());
    let eta = estimate.and_then(|e| e.eta_secs);
    let shows_driver = matches!(
        stage,
        Stage::DriverArriving | Stage::DriverArrived | Stage::OnTrip
    );
    let now_ms = now.timestamp_millis();

    Snapshot {
        schema_version: SCHEMA_VERSION,
        event_id,
        ride_id: facts.ride_id.clone(),
        rider_id: facts.rider_id.clone(),
        revision,
        ride_created_at: facts.ride_created_at.timestamp_millis(),
        state: facts.status.to_string(),
        stage,
        phase,
        terminal,
        end_reason: end_reason_of(facts.status),
        assignment_id: shows_driver.then(|| facts.driver_id.clone()),
        server_updated_at: now_ms,
        location_observed_at: phase.and(observed_ms),
        eta_calculated_at: eta.map(|_| now_ms),
        estimated_arrival_at: eta
            .zip(observed_ms)
            .map(|(secs, observed)| observed + secs * 1000),
        remaining_distance_m: estimate.map(|e| e.remaining_m.round() as i64),
        progress,
        driver: if shows_driver { driver } else { None },
        eta_fresh_until: eta
            .zip(observed_ms)
            .map(|(_, observed)| observed + tunables.eta_fresh_secs * 1000),
        expires_at: if phase.is_some() {
            now_ms + tunables.display_lifetime_secs * 1000
        } else {
            now_ms
        },
    }
}

/// What the last routine dispatch for a ride looked like; kept in Redis
/// between fixes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct TickState {
    pub last_sent_ms: i64,
    pub last_eta_secs: Option<i64>,
    pub last_urgent_ms: i64,
    pub last_urgent_eta_secs: Option<i64>,
    /// The rider's app cannot take these pushes; do not try again before this.
    #[serde(default)]
    pub suppressed_until_ms: i64,
    /// Ride facts the per-fix estimate needs, remembered from the last
    /// snapshot so a fix costs no database read.
    #[serde(default)]
    pub driver_arrived: bool,
    #[serde(default)]
    pub trip_duration_secs: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct TickTunables {
    /// A routine ETA change smaller than this is not worth a push.
    pub eta_delta_secs: i64,
    /// Never more than one routine push per this interval.
    pub min_interval_secs: i64,
    /// A push at least this often while fixes arrive, so a waiting driver
    /// does not let the display expire.
    pub heartbeat_secs: i64,
    /// An ETA move this large since the last high-priority push earns another.
    pub urgent_delta_secs: i64,
    pub urgent_min_interval_secs: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickDecision {
    Skip,
    Send { urgent: bool },
}

pub fn tick_decision(
    state: Option<&TickState>,
    now_ms: i64,
    eta_secs: Option<i64>,
    t: &TickTunables,
) -> TickDecision {
    let Some(state) = state else {
        return TickDecision::Send { urgent: false };
    };
    if now_ms < state.suppressed_until_ms {
        return TickDecision::Skip;
    }
    let since_ms = now_ms - state.last_sent_ms;
    if since_ms < t.min_interval_secs * 1000 {
        return TickDecision::Skip;
    }
    let changed = match (eta_secs, state.last_eta_secs) {
        (Some(new), Some(old)) => (new - old).abs() >= t.eta_delta_secs,
        (None, None) => false,
        _ => true,
    };
    if !changed {
        return if since_ms >= t.heartbeat_secs * 1000 {
            TickDecision::Send { urgent: false }
        } else {
            TickDecision::Skip
        };
    }
    let urgent = match (eta_secs, state.last_urgent_eta_secs) {
        (Some(new), Some(old)) => {
            (new - old).abs() >= t.urgent_delta_secs
                && now_ms - state.last_urgent_ms
                    >= t.urgent_min_interval_secs * 1000
        }
        _ => false,
    };
    TickDecision::Send { urgent }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 13, 9, 0, 0).unwrap()
    }

    fn facts(status: RideRequestStatus, arrived: bool) -> RideFacts {
        RideFacts {
            ride_id: "01RIDE".into(),
            rider_id: "01RIDER".into(),
            driver_id: "01DRIVER".into(),
            status,
            ride_created_at: now() - chrono::Duration::minutes(5),
            driver_arrived: arrived,
            trip_duration_secs: Some(1200.0),
        }
    }

    /// A straight leg along the equator: 0.01 degrees of longitude per
    /// vertex, about 1.11 km each.
    fn line() -> Vec<(f64, f64)> {
        vec![(36.80, 0.0), (36.81, 0.0), (36.82, 0.0), (36.83, 0.0)]
    }

    fn tracking_at(position: (f64, f64), age_secs: i64) -> TrackingFacts {
        TrackingFacts {
            position: Some(position),
            observed_at: Some(now() - chrono::Duration::seconds(age_secs)),
            to_pickup_line: Some(line()),
            trip_line: Some(line()),
            pickup: Some((36.83, 0.0)),
            pickup_duration_secs: Some(600.0),
            pickup_distance_m: Some(3336.0),
        }
    }

    fn driver() -> Option<DriverDisplay> {
        Some(DriverDisplay {
            name: "David K.".into(),
            vehicle: Some("White Toyota Vitz".into()),
            plate: Some("KDA 123A".into()),
        })
    }

    fn snap(
        status: RideRequestStatus,
        arrived: bool,
        tracking: &TrackingFacts,
    ) -> Snapshot {
        build(
            7,
            "evt".into(),
            now(),
            &facts(status, arrived),
            tracking,
            driver(),
            &Tunables::default(),
        )
    }

    #[test]
    fn every_backend_status_has_a_stage() {
        use RideRequestStatus::*;
        assert_eq!(stage_of(New, false), Stage::Matching);
        assert_eq!(stage_of(Accepted, false), Stage::DriverArriving);
        assert_eq!(stage_of(Accepted, true), Stage::DriverArrived);
        assert_eq!(stage_of(Arrived, false), Stage::DriverArrived);
        assert_eq!(stage_of(Waitingforrider, false), Stage::DriverArrived);
        assert_eq!(stage_of(Inprogress, true), Stage::OnTrip);
        for status in [Completed, Canceled, Expired, Failed] {
            assert_eq!(stage_of(status, true), Stage::Ended);
            assert!(is_terminal(status));
        }
        for status in [New, Accepted, Arrived, Waitingforrider, Inprogress] {
            assert!(!is_terminal(status));
        }
    }

    #[test]
    fn the_eta_scales_the_routed_duration_by_the_distance_left() {
        let halfway =
            estimate_on_route(&line(), (36.815, 0.0), Some(600.0), 150.0)
                .unwrap();
        assert!((halfway.fraction - 0.5).abs() < 0.01, "{halfway:?}");
        assert_eq!(halfway.eta_secs, Some(300));
        assert!((halfway.remaining_m - 1668.0).abs() < 5.0, "{halfway:?}");

        let at_end =
            estimate_on_route(&line(), (36.83, 0.0), Some(600.0), 150.0)
                .unwrap();
        assert_eq!(at_end.eta_secs, Some(0));
        assert!((at_end.fraction - 1.0).abs() < 1e-6);
    }

    #[test]
    fn an_off_route_driver_gets_no_figure() {
        // About 1.1 km north of the leg.
        assert!(
            estimate_on_route(&line(), (36.815, 0.01), Some(600.0), 150.0)
                .is_none()
        );
        let snapshot = snap(
            RideRequestStatus::Accepted,
            false,
            &tracking_at((36.815, 0.01), 2),
        );
        assert_eq!(snapshot.estimated_arrival_at, None);
        assert_eq!(snapshot.progress, None);
        assert_eq!(snapshot.stage, Stage::DriverArriving);
    }

    #[test]
    fn a_routed_duration_of_zero_gives_progress_but_no_eta() {
        let e = estimate_on_route(&line(), (36.815, 0.0), Some(0.0), 150.0)
            .unwrap();
        assert_eq!(e.eta_secs, None);
        assert!(e.fraction > 0.0);
    }

    #[test]
    fn approaching_shows_the_pickup_eta_and_the_driver() {
        let s = snap(
            RideRequestStatus::Accepted,
            false,
            &tracking_at((36.815, 0.0), 4),
        );
        assert_eq!(s.stage, Stage::DriverArriving);
        assert_eq!(s.phase, Some(Phase::Pickup));
        assert!(!s.terminal);
        assert_eq!(s.assignment_id.as_deref(), Some("01DRIVER"));
        assert_eq!(s.driver, driver());
        let observed =
            (now() - chrono::Duration::seconds(4)).timestamp_millis();
        assert_eq!(s.location_observed_at, Some(observed));
        assert_eq!(s.estimated_arrival_at, Some(observed + 300_000));
        assert_eq!(s.eta_fresh_until, Some(observed + 90_000));
        assert_eq!(s.progress.unwrap().basis, ProgressBasis::RouteDistance);
        assert_eq!(s.expires_at, now().timestamp_millis() + 900_000);
    }

    #[test]
    fn without_the_leg_geometry_the_pickup_estimate_is_direct() {
        let mut tracking = tracking_at((36.815, 0.0), 4);
        tracking.to_pickup_line = None;
        let s = snap(RideRequestStatus::Accepted, false, &tracking);
        assert_eq!(s.progress.unwrap().basis, ProgressBasis::DirectDistance);
        assert!(s.estimated_arrival_at.is_some());
    }

    #[test]
    fn arrived_completes_the_pickup_phase_without_an_eta() {
        let s = snap(
            RideRequestStatus::Accepted,
            true,
            &tracking_at((36.83, 0.0), 2),
        );
        assert_eq!(s.stage, Stage::DriverArrived);
        assert_eq!(s.phase, Some(Phase::Pickup));
        assert_eq!(s.estimated_arrival_at, None);
        assert_eq!(
            s.progress,
            Some(Progress {
                fraction: 1.0,
                basis: ProgressBasis::PhaseComplete
            })
        );
    }

    #[test]
    fn starting_the_trip_resets_progress_onto_the_destination_leg() {
        let at_pickup = (36.80, 0.0);
        let s = snap(
            RideRequestStatus::Inprogress,
            true,
            &tracking_at(at_pickup, 2),
        );
        assert_eq!(s.stage, Stage::OnTrip);
        assert_eq!(s.phase, Some(Phase::Destination));
        assert_eq!(s.progress.unwrap().fraction, 0.0);
        let observed =
            (now() - chrono::Duration::seconds(2)).timestamp_millis();
        assert_eq!(s.estimated_arrival_at, Some(observed + 1_200_000));
    }

    #[test]
    fn a_stale_fix_gives_no_eta_and_no_progress() {
        let s = snap(
            RideRequestStatus::Inprogress,
            true,
            &tracking_at((36.815, 0.0), 61),
        );
        assert_eq!(s.estimated_arrival_at, None);
        assert_eq!(s.eta_fresh_until, None);
        assert_eq!(s.remaining_distance_m, None);
        assert_eq!(s.progress, None);
        assert!(s.location_observed_at.is_some());
    }

    #[test]
    fn no_fix_at_all_still_gives_a_stage() {
        let s = snap(
            RideRequestStatus::Accepted,
            false,
            &TrackingFacts::default(),
        );
        assert_eq!(s.stage, Stage::DriverArriving);
        assert_eq!(s.estimated_arrival_at, None);
        assert_eq!(s.location_observed_at, None);
    }

    #[test]
    fn an_ended_ride_is_terminal_and_carries_nothing_to_show() {
        for (status, reason) in [
            (RideRequestStatus::Completed, EndReason::Completed),
            (RideRequestStatus::Canceled, EndReason::Cancelled),
            (RideRequestStatus::Expired, EndReason::Expired),
            (RideRequestStatus::Failed, EndReason::Failed),
        ] {
            let s = snap(status, true, &tracking_at((36.815, 0.0), 2));
            assert!(s.terminal);
            assert_eq!(s.stage, Stage::Ended);
            assert_eq!(s.end_reason, Some(reason));
            assert_eq!(s.phase, None);
            assert_eq!(s.driver, None);
            assert_eq!(s.assignment_id, None);
            assert_eq!(s.estimated_arrival_at, None);
            assert_eq!(s.location_observed_at, None);
            assert_eq!(s.expires_at, s.server_updated_at);
        }
    }

    #[test]
    fn a_ride_back_in_matching_shows_no_driver() {
        let s = snap(
            RideRequestStatus::New,
            false,
            &tracking_at((36.815, 0.0), 2),
        );
        assert_eq!(s.stage, Stage::Matching);
        assert!(!s.terminal);
        assert_eq!(s.driver, None);
        assert_eq!(s.assignment_id, None);
        assert_eq!(s.phase, None);
    }

    #[test]
    fn the_wire_names_are_the_documented_ones() {
        let s = snap(
            RideRequestStatus::Accepted,
            false,
            &tracking_at((36.815, 0.0), 4),
        );
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["stage"], "driver_arriving");
        assert_eq!(v["phase"], "pickup");
        assert_eq!(v["state"], "Accepted");
        assert_eq!(v["progress"]["basis"], "route_distance");
        assert_eq!(v["end_reason"], serde_json::Value::Null);
        assert_eq!(v["driver"]["plate"], "KDA 123A");
        // A whole snapshot must fit an FCM data message (4096 bytes) with room
        // to spare.
        assert!(serde_json::to_string(&s).unwrap().len() < 1500);
    }

    fn tick_tunables() -> TickTunables {
        TickTunables {
            eta_delta_secs: 30,
            min_interval_secs: 20,
            heartbeat_secs: 120,
            urgent_delta_secs: 120,
            urgent_min_interval_secs: 60,
        }
    }

    fn state(sent_secs_ago: i64, eta: Option<i64>) -> TickState {
        TickState {
            last_sent_ms: 1_000_000 - sent_secs_ago * 1000,
            last_eta_secs: eta,
            last_urgent_ms: 1_000_000 - 600_000,
            last_urgent_eta_secs: eta,
            ..TickState::default()
        }
    }

    fn decide(state: Option<&TickState>, eta: Option<i64>) -> TickDecision {
        tick_decision(state, 1_000_000, eta, &tick_tunables())
    }

    #[test]
    fn the_first_fix_of_a_ride_is_sent() {
        assert_eq!(
            decide(None, Some(300)),
            TickDecision::Send { urgent: false }
        );
    }

    #[test]
    fn nothing_is_sent_inside_the_minimum_interval() {
        assert_eq!(
            decide(Some(&state(19, Some(600))), Some(60)),
            TickDecision::Skip
        );
    }

    #[test]
    fn a_small_eta_change_waits_for_the_heartbeat() {
        assert_eq!(
            decide(Some(&state(30, Some(300))), Some(280)),
            TickDecision::Skip
        );
        assert_eq!(
            decide(Some(&state(120, Some(300))), Some(280)),
            TickDecision::Send { urgent: false }
        );
    }

    #[test]
    fn a_meaningful_eta_change_is_sent_at_normal_priority() {
        assert_eq!(
            decide(Some(&state(25, Some(300))), Some(260)),
            TickDecision::Send { urgent: false }
        );
    }

    #[test]
    fn a_large_move_since_the_last_urgent_push_is_urgent() {
        let mut s = state(25, Some(300));
        s.last_urgent_eta_secs = Some(420);
        assert_eq!(
            decide(Some(&s), Some(260)),
            TickDecision::Send { urgent: true }
        );
        s.last_urgent_ms = 1_000_000 - 30_000;
        assert_eq!(
            decide(Some(&s), Some(260)),
            TickDecision::Send { urgent: false }
        );
    }

    #[test]
    fn losing_or_regaining_the_eta_is_a_change() {
        assert_eq!(
            decide(Some(&state(25, Some(300))), None),
            TickDecision::Send { urgent: false }
        );
        assert_eq!(
            decide(Some(&state(25, None)), Some(300)),
            TickDecision::Send { urgent: false }
        );
        assert_eq!(decide(Some(&state(25, None)), None), TickDecision::Skip);
    }

    #[test]
    fn a_suppressed_ride_is_left_alone() {
        let mut s = state(600, Some(300));
        s.suppressed_until_ms = 1_000_001;
        assert_eq!(decide(Some(&s), Some(10)), TickDecision::Skip);
    }
}
