//! Choosing which Standby drivers to tell about a request nobody online can
//! take.
//!
//! Dispatch raises a [`Shortage`] when a confirmed request has nobody left to
//! offer to and the rider can still wait, and once more if that is still so
//! [`Limits::second_batch_after`] later. Those are the only triggers: a search
//! that ends, is cancelled or finds a driver raises nothing more, so there is
//! no queued work to call off. Each shortage is handled in its own task;
//! dispatch doesn't wait for it and can't fail because of it.
//!
//! **Nothing is sent.** The only modes are off and a dry run, which records
//! who would have been alerted. A shortage isn't kept across a restart, and
//! neither is the search it belongs to.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use tokio::time::Instant;
use tracing::{error, info};

use super::{Slot, window_at};
use crate::APIContext;
use crate::config::config::Config;
use crate::queries::standby_alerts as store;
use crate::types::VehicleCategory;

/// `DRIVER_STANDBY_ALERTS`.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AlertMode {
    #[default]
    Off,
    /// Choose drivers and record them, and send nothing.
    DryRun,
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Drivers per batch.
    pub batch_size: usize,
    pub second_batch_after: Duration,
    /// No alert with less of the rider's search left than this.
    pub min_time_left: Duration,
    /// Between two alerts to one driver.
    pub cooldown: TimeDelta,
    /// Alerts to one driver in a Nairobi day.
    pub daily_cap: i64,
    /// A rider who books again this soon after their request alerted drivers
    /// doesn't alert more.
    pub repeat_window: TimeDelta,
}

impl Limits {
    /// `None` while alerts are off.
    pub fn from_config(config: &Config) -> Option<Self> {
        if !config.driver_standby_enabled
            || config.driver_standby_alerts == AlertMode::Off
        {
            return None;
        }
        Some(Self {
            batch_size: config.driver_standby_alert_batch.into(),
            second_batch_after: Duration::from_secs(
                config.driver_standby_second_batch_secs.into(),
            ),
            min_time_left: Duration::from_secs(
                config.driver_standby_min_secs_left.into(),
            ),
            cooldown: TimeDelta::minutes(
                config.driver_standby_cooldown_mins.into(),
            ),
            daily_cap: config.driver_standby_daily_cap.into(),
            repeat_window: TimeDelta::minutes(10),
        })
    }
}

/// When one search's shortage began, and how many batches it has raised.
#[derive(Debug, Default)]
pub struct ShortageClock {
    began: Option<(Instant, DateTime<Utc>)>,
    followed_up: bool,
}

impl ShortageClock {
    /// Call whenever the search has nobody to offer to. Returns the batch now
    /// due, if any, and when the shortage began.
    pub fn due(
        &mut self,
        now: Instant,
        gap: Duration,
    ) -> Option<(i16, DateTime<Utc>)> {
        match self.began {
            None => {
                let began_at = Utc::now();
                self.began = Some((now, began_at));
                Some((1, began_at))
            }
            Some((at, began_at))
                if !self.followed_up && now.duration_since(at) >= gap =>
            {
                self.followed_up = true;
                Some((2, began_at))
            }
            Some(_) => None,
        }
    }
}

/// A confirmed request with no driver to offer it to.
#[derive(Debug, Clone)]
pub struct Shortage {
    pub request_id: String,
    pub rider_id: String,
    pub lat: f64,
    pub lon: f64,
    /// Empty means any.
    pub categories: Vec<VehicleCategory>,
    /// Drivers who already declined this request or let it time out.
    pub declined: Vec<String>,
    pub batch: i16,
    pub began_at: DateTime<Utc>,
    pub time_left: Duration,
}

/// A driver on Standby for an area holding the pickup, and what decides
/// whether they can be alerted.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub driver_id: String,
    pub area_id: String,
    pub may_work: bool,
    pub serves_category: bool,
    /// In a shift, whether or not they asked to end it.
    pub online: bool,
    pub on_trip: bool,
    /// Has a push token, and the phone said it shows notifications.
    pub reachable: bool,
    pub slots: Vec<Slot>,
    pub already_alerted: bool,
    pub last_alert_at: Option<DateTime<Utc>>,
    pub alerts_today: i64,
}

impl Candidate {
    /// Why this driver can't be alerted. The first reason that applies.
    pub fn held_back(
        &self,
        shortage: &Shortage,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Option<&'static str> {
        let in_hours =
            || window_at(&self.slots, now).is_some_and(|w| w.starts_at <= now);
        let cooling_down =
            || self.last_alert_at.is_some_and(|at| now - at < limits.cooldown);
        if !self.may_work {
            Some("may_not_work")
        } else if !self.serves_category {
            Some("other_vehicle")
        } else if self.online {
            Some("online")
        } else if self.on_trip {
            Some("on_trip")
        } else if !in_hours() {
            Some("out_of_hours")
        } else if !self.reachable {
            Some("unreachable")
        } else if shortage.declined.contains(&self.driver_id) {
            Some("declined")
        } else if self.already_alerted {
            Some("already_alerted")
        } else if self.alerts_today >= limits.daily_cap {
            Some("daily_cap")
        } else if cooling_down() {
            Some("cooldown")
        } else {
            None
        }
    }
}

/// What looking at one shortage came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub outcome: &'static str,
    pub area_id: Option<String>,
    pub on_standby: usize,
    pub eligible: usize,
    pub held_back: BTreeMap<&'static str, usize>,
    /// Who was chosen, and the area they chose.
    pub chosen: Vec<(String, String)>,
}

impl Check {
    pub fn nobody(outcome: &'static str, area_id: Option<String>) -> Self {
        Self {
            outcome,
            area_id,
            on_standby: 0,
            eligible: 0,
            held_back: BTreeMap::new(),
            chosen: Vec::new(),
        }
    }

    /// Picks from `candidates`, which come in the order they should be asked.
    pub fn choose(
        area_id: String,
        candidates: &[Candidate],
        shortage: &Shortage,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Self {
        let mut check = Self::nobody("nobody_eligible", Some(area_id));
        check.on_standby = candidates.len();
        for c in candidates {
            if let Some(reason) = c.held_back(shortage, limits, now) {
                *check.held_back.entry(reason).or_default() += 1;
                continue;
            }
            check.eligible += 1;
            if check.chosen.len() < limits.batch_size {
                check.chosen.push((c.driver_id.clone(), c.area_id.clone()));
            }
        }
        if !check.chosen.is_empty() {
            check.outcome = "alerted";
        }
        check
    }
}

/// Looks at `shortage` in its own task.
pub fn spawn(ctx: Arc<APIContext>, shortage: Shortage, limits: Limits) {
    tokio::spawn(async move {
        // Cancelled or taken since dispatch raised it.
        if ctx.dispatch_api_manager.rider_of(&shortage.request_id).is_none() {
            return;
        }
        match store::check(&ctx.db, &shortage, &limits, Utc::now()).await {
            Ok(check) => info!(
                tag = "standby_check",
                mode = "dry_run",
                request_id = shortage.request_id,
                batch = shortage.batch,
                outcome = check.outcome,
                area_id = check.area_id,
                on_standby = check.on_standby,
                eligible = check.eligible,
                chosen = check.chosen.len(),
            ),
            Err(err) => error!(
                tag = "standby_check_failed",
                request_id = shortage.request_id,
                batch = shortage.batch,
                error = ?err,
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            batch_size: 2,
            second_batch_after: Duration::from_secs(15),
            min_time_left: Duration::from_secs(20),
            cooldown: TimeDelta::hours(4),
            daily_cap: 2,
            repeat_window: TimeDelta::minutes(10),
        }
    }

    /// 2026-12-21, a Monday, 09:00 in Nairobi.
    fn now() -> DateTime<Utc> {
        "2026-12-21T06:00:00Z".parse().unwrap()
    }

    fn shortage() -> Shortage {
        Shortage {
            request_id: "request".into(),
            rider_id: "rider".into(),
            lat: 0.0,
            lon: 0.0,
            categories: vec![VehicleCategory::Bike],
            declined: vec!["decliner".into()],
            batch: 1,
            began_at: now(),
            time_left: Duration::from_secs(110),
        }
    }

    fn ready(driver: &str) -> Candidate {
        Candidate {
            driver_id: driver.into(),
            area_id: "area".into(),
            may_work: true,
            serves_category: true,
            online: false,
            on_trip: false,
            reachable: true,
            // Mondays, 08:00 to 10:00.
            slots: vec![Slot {
                days: 1,
                start_min: 480,
                end_min: 600,
            }],
            already_alerted: false,
            last_alert_at: None,
            alerts_today: 0,
        }
    }

    #[test]
    fn each_reason_holds_a_driver_back() {
        let reason = |c: Candidate| c.held_back(&shortage(), &limits(), now());
        let with = |f: fn(&mut Candidate)| {
            let mut c = ready("driver");
            f(&mut c);
            reason(c)
        };
        assert_eq!(with(|_| ()), None);
        assert_eq!(with(|c| c.may_work = false), Some("may_not_work"));
        assert_eq!(with(|c| c.serves_category = false), Some("other_vehicle"));
        assert_eq!(with(|c| c.online = true), Some("online"));
        assert_eq!(with(|c| c.on_trip = true), Some("on_trip"));
        assert_eq!(with(|c| c.slots[0].days = 2), Some("out_of_hours"));
        assert_eq!(with(|c| c.slots.clear()), Some("out_of_hours"));
        assert_eq!(with(|c| c.reachable = false), Some("unreachable"));
        assert_eq!(with(|c| c.already_alerted = true), Some("already_alerted"));
        assert_eq!(with(|c| c.alerts_today = 2), Some("daily_cap"));
        assert_eq!(reason(ready("decliner")), Some("declined"));
    }

    #[test]
    fn the_cooldown_ends_on_time() {
        let after = |gap: TimeDelta| {
            let mut c = ready("driver");
            c.last_alert_at = Some(now() - gap);
            c.held_back(&shortage(), &limits(), now())
        };
        assert_eq!(after(TimeDelta::minutes(239)), Some("cooldown"));
        assert_eq!(after(TimeDelta::hours(4)), None);
    }

    #[test]
    fn a_batch_takes_the_first_who_can_be_alerted() {
        let mut busy = ready("a");
        busy.online = true;
        let all = [busy, ready("b"), ready("c"), ready("d")];
        let check =
            Check::choose("area".into(), &all, &shortage(), &limits(), now());
        assert_eq!(check.outcome, "alerted");
        assert_eq!((check.on_standby, check.eligible), (4, 3));
        assert_eq!(check.held_back, BTreeMap::from([("online", 1)]));
        let chosen: Vec<_> =
            check.chosen.iter().map(|(d, _)| d.as_str()).collect();
        assert_eq!(chosen, ["b", "c"]);

        let check = Check::choose(
            "area".into(),
            &all[..1],
            &shortage(),
            &limits(),
            now(),
        );
        assert_eq!(check.outcome, "nobody_eligible");
    }

    #[test]
    fn a_shortage_raises_two_batches_and_no_more() {
        let gap = limits().second_batch_after;
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        let mut clock = ShortageClock::default();
        let (batch, began) = clock.due(start, gap).unwrap();
        assert_eq!(batch, 1);
        assert_eq!(clock.due(after(14), gap), None);
        assert_eq!(clock.due(after(15), gap), Some((2, began)));
        assert_eq!(clock.due(after(90), gap), None);
    }
}
