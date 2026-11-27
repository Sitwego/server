//! A driver well off the planned route during a trip.
//!
//! Every fix of a trip in progress is measured against the cached trip line
//! (pickup to drop-off, through any added stop). A deviation counts once the
//! driver has been more than `off_m` from it for `confirm_secs` over at least
//! `confirm_fixes` fixes; it ends after `clear_secs` back within `back_m`, or
//! when the trip is over (`close_finished_rides`). Between `back_m` and `off_m`
//! nothing changes, so a driver riding the edge does not flap.
//!
//! On confirmation a row is written and the rider is told, at most
//! `max_rider_notices` times a trip. Nobody is paged: most deviations are
//! roadworks, traffic or the rider's own request. The rider's SOS is one tap
//! away, and an agent on a case for the same trip sees the deviation there.
//!
//! The run so far lives in Redis per trip; only confirmed deviations reach
//! Postgres. Logs carry ids and distances, never a position.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::APIContext;
use crate::queries::ride::RideQueries;
use crate::queries::route_deviations::{self as store, NewDeviation};

/// When a run of off-route fixes counts, and when it is over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    /// Further than this from the line is off the route.
    pub off_m: f64,
    /// Within this of the line is back on it.
    pub back_m: f64,
    /// Off the route at least this long...
    pub confirm_secs: i64,
    /// ...over at least this many fixes.
    pub confirm_fixes: u32,
    /// Back on the route this long ends a deviation.
    pub clear_secs: i64,
    /// Fixes less accurate than this are ignored.
    pub max_accuracy_m: f64,
    /// Rider pushes per trip, across all its deviations.
    pub max_rider_notices: i64,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            off_m: 200.0,
            back_m: 100.0,
            confirm_secs: 60,
            confirm_fixes: 3,
            clear_secs: 30,
            max_accuracy_m: 50.0,
            max_rider_notices: 2,
        }
    }
}

/// A position report, `(lon, lat)` like every cached line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fix {
    pub at: DateTime<Utc>,
    pub pos: (f64, f64),
    pub accuracy_m: Option<f64>,
}

/// Metres from `pos` to the nearest point of `line`, every segment checked.
/// `None` for a line with fewer than two points.
pub fn distance_to_line_m(line: &[(f64, f64)], pos: (f64, f64)) -> Option<f64> {
    if line.len() < 2 {
        return None;
    }
    // A flat projection around the position: well under a metre off at the
    // scale of a city trip, and the same one the ride display uses.
    let lat0 = pos.1.to_radians().cos();
    let to_xy = |p: (f64, f64)| {
        (
            (p.0 - pos.0).to_radians() * lat0 * EARTH_RADIUS_M,
            (p.1 - pos.1).to_radians() * EARTH_RADIUS_M,
        )
    };
    line.windows(2)
        .map(|pair| {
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
            (px * px + py * py).sqrt()
        })
        .reduce(f64::min)
}

const EARTH_RADIUS_M: f64 = 6_371_000.0;

/// An unbroken run of fixes off the route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub started_at: DateTime<Utc>,
    pub start: (f64, f64),
    pub fixes: u32,
    pub last_off_at: DateTime<Utc>,
    pub max_m: f64,
    pub max_pos: (f64, f64),
    /// A row exists for it (or is being written).
    pub confirmed: bool,
    /// What the row last heard, so not every fix is a write.
    pub written_max_m: f64,
    pub written_at: DateTime<Utc>,
}

/// Where a trip stands, kept between location updates.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tracker {
    pub last_at: Option<DateTime<Utc>>,
    pub run: Option<Run>,
    /// First fix back on the route of a confirmed run.
    pub back_since: Option<DateTime<Utc>>,
}

/// What a fix means for the stored deviation.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// Write the row and tell the rider.
    Confirmed(Run),
    /// The row's furthest point or latest time moved on.
    Grew(Run),
    /// Back on the route since `at`.
    Ended { at: DateTime<Utc> },
}

/// A row is refreshed when the furthest point moves this much...
const GROWTH_M: f64 = 25.0;
/// ...or this long after the last refresh.
const REFRESH_SECS: i64 = 60;

impl Tracker {
    /// Takes one fix. Fixes out of order, too inaccurate, or with no line to
    /// measure against change nothing.
    pub fn observe(
        &mut self,
        rules: &Rules,
        line: &[(f64, f64)],
        fix: Fix,
    ) -> Option<Change> {
        // NaN accuracy is as bad as a poor one.
        if fix
            .accuracy_m
            .is_some_and(|a| a.is_nan() || a > rules.max_accuracy_m)
        {
            return None;
        }
        if self.last_at.is_some_and(|last| fix.at <= last) {
            return None;
        }
        let distance = distance_to_line_m(line, fix.pos)?;
        if !distance.is_finite() {
            return None;
        }
        self.last_at = Some(fix.at);

        if distance > rules.off_m {
            self.back_since = None;
            let run = self.run.get_or_insert(Run {
                started_at: fix.at,
                start: fix.pos,
                fixes: 0,
                last_off_at: fix.at,
                max_m: distance,
                max_pos: fix.pos,
                confirmed: false,
                written_max_m: 0.0,
                written_at: fix.at,
            });
            run.fixes += 1;
            run.last_off_at = fix.at;
            if distance > run.max_m {
                run.max_m = distance;
                run.max_pos = fix.pos;
            }
            if !run.confirmed {
                let long_enough = fix.at - run.started_at
                    >= Duration::seconds(rules.confirm_secs);
                if long_enough && run.fixes >= rules.confirm_fixes {
                    run.confirmed = true;
                    run.written_max_m = run.max_m;
                    run.written_at = fix.at;
                    return Some(Change::Confirmed(run.clone()));
                }
                return None;
            }
            if run.max_m - run.written_max_m >= GROWTH_M
                || fix.at - run.written_at >= Duration::seconds(REFRESH_SECS)
            {
                run.written_max_m = run.max_m;
                run.written_at = fix.at;
                return Some(Change::Grew(run.clone()));
            }
            return None;
        }

        if distance <= rules.back_m {
            match &self.run {
                None => {}
                // A blip, not a deviation.
                Some(run) if !run.confirmed => self.run = None,
                Some(_) => {
                    let since = *self.back_since.get_or_insert(fix.at);
                    if fix.at - since >= Duration::seconds(rules.clear_secs) {
                        self.run = None;
                        self.back_since = None;
                        return Some(Change::Ended { at: since });
                    }
                }
            }
            return None;
        }

        // Between `back_m` and `off_m`: neither further off nor back.
        self.back_since = None;
        None
    }

    /// The row could not be written: confirm again on the next fix.
    fn unconfirm(&mut self) {
        if let Some(run) = self.run.as_mut() {
            run.confirmed = false;
        }
    }
}

fn tracker_key(ride_id: &str) -> String {
    format!("ride::route-deviation::{ride_id}")
}

/// Longer than any trip; the key goes when the trip's cache does not.
const TRACKER_TTL_SECS: i64 = 6 * 60 * 60;

pub fn rules_from(config: &crate::Config) -> Rules {
    Rules {
        off_m: config.route_deviation_off_m,
        back_m: config.route_deviation_back_m,
        confirm_secs: config.route_deviation_confirm_secs,
        confirm_fixes: config.route_deviation_confirm_fixes,
        clear_secs: config.route_deviation_clear_secs,
        max_accuracy_m: config.route_deviation_max_accuracy_m,
        max_rider_notices: config.route_deviation_max_rider_notices,
    }
}

/// Runs a batch of fixes from a trip in progress through its tracker and
/// stores what changed. Never fails the location update: errors are logged.
pub async fn observe_trip(
    ctx: Arc<APIContext>,
    ride_id: String,
    driver_id: String,
    line: Vec<(f64, f64)>,
    fixes: Vec<Fix>,
) {
    if !ctx.config.route_deviation_enabled || line.len() < 2 || fixes.is_empty()
    {
        return;
    }
    let rules = rules_from(&ctx.config);
    let key = tracker_key(&ride_id);
    let before = match ctx.redis.get_key::<Tracker>(&key).await {
        Ok(t) => t.unwrap_or_default(),
        Err(err) => {
            warn!(tag = "route_deviation", ride_id, error = ?err, "tracker read failed");
            return;
        }
    };
    let mut tracker = before.clone();
    let mut changes = Vec::new();
    for fix in fixes {
        if let Some(change) = tracker.observe(&rules, &line, fix) {
            changes.push(change);
        }
    }
    for change in changes {
        if !apply(&ctx, &rules, &ride_id, &driver_id, change).await {
            tracker.unconfirm();
        }
    }
    // A trip on its route keeps no state, so it costs one read per update.
    let outcome = if tracker.run.is_none() {
        if before.run.is_none() {
            return;
        }
        ctx.redis.delete_key(&key).await
    } else if tracker == before {
        return;
    } else {
        ctx.redis.set_key(&key, &tracker, TRACKER_TTL_SECS).await
    };
    if let Err(err) = outcome {
        warn!(tag = "route_deviation", ride_id, error = ?err, "tracker write failed");
    }
}

/// `false` only when a confirmation could not be stored.
async fn apply(
    ctx: &Arc<APIContext>,
    rules: &Rules,
    ride_id: &str,
    driver_id: &str,
    change: Change,
) -> bool {
    match change {
        Change::Confirmed(run) => {
            confirm(ctx, rules, ride_id, driver_id, &run).await
        }
        Change::Grew(run) => {
            if let Err(err) = store::grow(&ctx.db, ride_id, &run).await {
                error!(tag = "route_deviation", ride_id, error = %err, "update failed");
            }
            true
        }
        Change::Ended { at } => {
            match store::end(
                &ctx.db,
                ride_id,
                at,
                store::EndReason::BackOnRoute,
            )
            .await
            {
                Ok(_) => {}
                Err(err) => {
                    error!(tag = "route_deviation", ride_id, error = %err, "end failed")
                }
            }
            true
        }
    }
}

async fn confirm(
    ctx: &Arc<APIContext>,
    rules: &Rules,
    ride_id: &str,
    driver_id: &str,
    run: &Run,
) -> bool {
    let customer_id = match ctx
        .db
        .get_ride_request_by_id(&crate::RideId(ride_id.to_owned()))
        .await
    {
        Ok(Some(ride)) => ride.customer_id,
        Ok(None) => {
            warn!(tag = "route_deviation", ride_id, "ride not found");
            return true;
        }
        Err(err) => {
            error!(tag = "route_deviation", ride_id, error = ?err, "ride read failed");
            return false;
        }
    };
    let opened = match store::open(
        &ctx.db,
        &NewDeviation {
            ride_id,
            driver_id,
            customer_id: &customer_id,
            run,
        },
    )
    .await
    {
        Ok(opened) => opened,
        Err(err) => {
            error!(tag = "route_deviation", ride_id, error = %err, "insert failed");
            return false;
        }
    };
    // Another update got there first: it told the rider.
    let Some(id) = opened else { return true };
    warn!(
        tag = "route_deviation",
        ride_id,
        driver_id,
        deviation_id = %id,
        distance_m = run.max_m.round(),
        "driver off the planned route"
    );
    match store::claim_rider_notice(
        &ctx.db,
        &id,
        ride_id,
        rules.max_rider_notices,
    )
    .await
    {
        Ok(true) => tell_rider(ctx, customer_id, ride_id.to_owned()),
        Ok(false) => {}
        Err(err) => {
            error!(tag = "route_deviation", ride_id, error = %err, "notice claim failed")
        }
    }
    true
}

/// The rider app's "safety" channel and type: a tap opens the trip, where
/// the SOS button is. Says nothing the driver could object to seeing.
fn tell_rider(ctx: &Arc<APIContext>, customer_id: String, ride_id: String) {
    crate::notif::spawn_notify(
        ctx.db.clone(),
        ctx.notif.clone(),
        customer_id,
        move |b| {
            b.title("Your trip has left the planned route")
                .message(
                    "If anything feels wrong, open your trip and press SOS.",
                )
                .data(
                    serde_json::json!({ "type": "safety", "ride_id": ride_id }),
                )
                .android_channel("safety")
                .high_priority()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // A straight east-west road through Nairobi, about 11 km long.
    const LINE: [(f64, f64); 2] = [(36.75, -1.29), (36.85, -1.29)];
    // A degree of latitude is about 111 km.
    const M_PER_DEG: f64 = 111_195.0;

    fn at(s: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + s, 0).unwrap()
    }

    /// `metres` north of the road, `s` seconds in.
    fn fix(s: i64, metres: f64) -> Fix {
        Fix {
            at: at(s),
            pos: (36.80, -1.29 + metres / M_PER_DEG),
            accuracy_m: Some(10.0),
        }
    }

    fn run(t: &mut Tracker, fixes: &[(i64, f64)]) -> Vec<Change> {
        let rules = Rules::default();
        fixes
            .iter()
            .filter_map(|&(s, m)| t.observe(&rules, &LINE, fix(s, m)))
            .collect()
    }

    fn kinds(changes: &[Change]) -> Vec<&'static str> {
        changes
            .iter()
            .map(|c| match c {
                Change::Confirmed(_) => "confirmed",
                Change::Grew(_) => "grew",
                Change::Ended { .. } => "ended",
            })
            .collect()
    }

    #[test]
    fn distance_is_measured_inside_a_long_segment() {
        let d = distance_to_line_m(&LINE, (36.80, -1.29 + 300.0 / M_PER_DEG))
            .unwrap();
        assert!((d - 300.0).abs() < 1.0, "{d}");
    }

    #[test]
    fn distance_past_the_end_is_to_the_end() {
        // 1 km east of the end, on the road's line.
        let lon = 36.85 + 1000.0 / (M_PER_DEG * (-1.29f64).to_radians().cos());
        let d = distance_to_line_m(&LINE, (lon, -1.29)).unwrap();
        assert!((d - 1000.0).abs() < 2.0, "{d}");
    }

    #[test]
    fn distance_needs_two_points() {
        assert_eq!(distance_to_line_m(&LINE[..1], (36.8, -1.29)), None);
        // A repeated point is a segment of no length: still measured.
        let d = distance_to_line_m(&[LINE[0], LINE[0]], LINE[0]).unwrap();
        assert!(d.abs() < 1e-6);
    }

    #[test]
    fn on_route_fixes_change_nothing() {
        let mut t = Tracker::default();
        assert!(run(&mut t, &[(0, 0.0), (5, 50.0), (10, 150.0)]).is_empty());
        assert_eq!(t.run, None);
    }

    #[test]
    fn confirmed_after_a_minute_and_three_fixes() {
        let mut t = Tracker::default();
        // Three fixes but only 40 s: not yet.
        assert!(
            run(&mut t, &[(0, 250.0), (20, 300.0), (40, 320.0)]).is_empty()
        );
        let changes = run(&mut t, &[(60, 330.0)]);
        assert_eq!(kinds(&changes), ["confirmed"]);
        let Change::Confirmed(r) = &changes[0] else {
            unreachable!()
        };
        assert_eq!(r.started_at, at(0));
        assert_eq!(r.fixes, 4);
        assert!((r.max_m - 330.0).abs() < 1.0);
    }

    #[test]
    fn two_fixes_over_a_minute_are_not_enough() {
        let mut t = Tracker::default();
        assert!(run(&mut t, &[(0, 250.0), (90, 300.0)]).is_empty());
        assert_eq!(kinds(&run(&mut t, &[(95, 300.0)])), ["confirmed"]);
    }

    #[test]
    fn a_blip_back_on_route_starts_over() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 250.0), (30, 250.0)]);
        run(&mut t, &[(40, 20.0)]);
        assert_eq!(t.run, None);
        // The minute counts from the new run.
        assert!(
            run(&mut t, &[(50, 250.0), (80, 250.0), (100, 250.0)]).is_empty()
        );
        assert_eq!(kinds(&run(&mut t, &[(110, 250.0)])), ["confirmed"]);
    }

    #[test]
    fn the_band_between_back_and_off_neither_counts_nor_clears() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 250.0), (30, 150.0)]);
        assert_eq!(t.run.as_ref().unwrap().fixes, 1);
        assert_eq!(
            kinds(&run(&mut t, &[(50, 250.0), (60, 250.0)])),
            ["confirmed"]
        );
        // Hovering at 150 m keeps it open.
        assert!(run(&mut t, &[(200, 150.0), (400, 150.0)]).is_empty());
        assert!(t.run.is_some());
    }

    #[test]
    fn ends_after_thirty_seconds_back_and_reports_when_it_came_back() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 400.0), (30, 400.0), (60, 400.0)]);
        assert!(run(&mut t, &[(70, 50.0), (90, 50.0)]).is_empty());
        let changes = run(&mut t, &[(100, 50.0)]);
        assert_eq!(changes, [Change::Ended { at: at(70) }]);
        assert_eq!(
            t,
            Tracker {
                last_at: Some(at(100)),
                ..Default::default()
            }
        );
    }

    #[test]
    fn going_off_again_before_clearing_keeps_the_same_deviation() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 400.0), (30, 400.0), (60, 400.0)]);
        run(&mut t, &[(70, 50.0)]);
        assert!(run(&mut t, &[(80, 400.0)]).is_empty());
        assert_eq!(t.back_since, None);
        assert!(run(&mut t, &[(90, 50.0), (110, 50.0)]).is_empty());
        assert_eq!(kinds(&run(&mut t, &[(120, 50.0)])), ["ended"]);
    }

    #[test]
    fn grows_by_distance_or_by_time_not_every_fix() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 300.0), (30, 300.0), (60, 300.0)]);
        // 10 m further, 10 s later: no write.
        assert!(run(&mut t, &[(70, 310.0)]).is_empty());
        // 30 m beyond the last write: a write.
        assert_eq!(kinds(&run(&mut t, &[(75, 330.0)])), ["grew"]);
        // Same distance, a minute after that write: a write.
        assert!(run(&mut t, &[(100, 330.0)]).is_empty());
        assert_eq!(kinds(&run(&mut t, &[(135, 330.0)])), ["grew"]);
    }

    #[test]
    fn inaccurate_and_out_of_order_fixes_are_ignored() {
        let rules = Rules::default();
        let mut t = Tracker::default();
        let mut bad = fix(0, 400.0);
        bad.accuracy_m = Some(80.0);
        assert_eq!(t.observe(&rules, &LINE, bad), None);
        bad.accuracy_m = Some(f64::NAN);
        assert_eq!(t.observe(&rules, &LINE, bad), None);
        assert_eq!(t, Tracker::default());
        // No accuracy given: taken.
        let mut unknown = fix(10, 400.0);
        unknown.accuracy_m = None;
        t.observe(&rules, &LINE, unknown);
        assert_eq!(t.run.as_ref().unwrap().fixes, 1);
        // Older than the last: ignored.
        t.observe(&rules, &LINE, fix(5, 400.0));
        assert_eq!(t.run.as_ref().unwrap().fixes, 1);
    }

    #[test]
    fn a_failed_write_is_confirmed_again_on_the_next_fix() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 300.0), (30, 300.0), (60, 300.0)]);
        t.unconfirm();
        assert_eq!(kinds(&run(&mut t, &[(65, 300.0)])), ["confirmed"]);
    }

    #[test]
    fn the_tracker_survives_redis() {
        let mut t = Tracker::default();
        run(&mut t, &[(0, 300.0), (30, 300.0)]);
        let back: Tracker =
            serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
    }
}
