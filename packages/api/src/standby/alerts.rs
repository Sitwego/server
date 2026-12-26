//! Choosing which Standby drivers to tell about a request nobody online can
//! take.
//!
//! Dispatch raises a [`Shortage`] when a confirmed request has nobody left to
//! offer to and the rider can still wait, and once more if that is still so
//! [`Limits::second_batch_after`] later. Those are the only triggers. Each
//! shortage is handled in its own task; dispatch doesn't wait for it and can't
//! fail because of it. A shortage isn't kept across a restart, and neither is
//! the search it belongs to.
//!
//! Drivers are chosen and recorded in one transaction, which is what holds the
//! limits. In a dry run that is all. Live, each is then looked at once more
//! right before sending ([`send`]), and the request too.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use notif_api::{GorushError, Notification, NotificationBuilder, Platform};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::Instant;
use tracing::{error, info, warn};
use utils::gen_strings::ulid_string;
use utils::http_reqwest::Error as HttpError;

use super::{Slot, window_at};
use crate::APIContext;
use crate::config::config::Config;
use crate::queries::standby_alerts as store;
use crate::types::VehicleCategory;

/// `DRIVER_STANDBY_ALERTS`.
#[derive(
    Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq,
)]
#[serde(rename_all = "snake_case")]
pub enum AlertMode {
    #[default]
    Off,
    /// Choose drivers and record them, and send nothing.
    DryRun,
    Live,
}

impl AlertMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DryRun => "dry_run",
            Self::Live => "live",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    /// Live alerts become a dry run while an admin has them paused.
    pub mode: AlertMode,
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
            mode: config.driver_standby_alerts,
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

/// Whether a search still has nobody to offer to. Dispatch says so; alerts
/// waiting to be sent look.
#[derive(Debug, Clone, Default)]
pub struct Unmet(Arc<AtomicBool>);

impl Unmet {
    pub fn set(&self, unmet: bool) {
        self.0.store(unmet, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// When one search's shortage began, and how many batches it has raised. The
/// search ends when this is dropped.
#[derive(Debug, Default)]
pub struct ShortageClock {
    began: Option<(Instant, DateTime<Utc>)>,
    followed_up: bool,
    pub unmet: Unmet,
}

impl Drop for ShortageClock {
    fn drop(&mut self) {
        self.unmet.set(false);
    }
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
    /// When it was raised.
    pub time_left: Duration,
    pub unmet: Unmet,
}

/// A driver on Standby for an area holding the pickup, and what decides
/// whether they can be alerted.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub driver_id: String,
    pub area_id: String,
    pub area_name: String,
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
        declined: &[String],
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Option<&'static str> {
        let cooling_down =
            || self.last_alert_at.is_some_and(|at| now - at < limits.cooldown);
        if let Some(reason) = self.unavailable(now) {
            Some(reason)
        } else if declined.contains(&self.driver_id) {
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

    /// The part of [`Self::held_back`] that isn't about earlier alerts.
    pub fn unavailable(&self, now: DateTime<Utc>) -> Option<&'static str> {
        let in_hours =
            || window_at(&self.slots, now).is_some_and(|w| w.starts_at <= now);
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
        } else {
            None
        }
    }
}

/// A driver chosen for an alert, and the area it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chosen {
    pub alert_id: String,
    pub driver_id: String,
    pub area_id: String,
    pub area_name: String,
}

/// What looking at one shortage came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub mode: AlertMode,
    pub outcome: &'static str,
    pub area_id: Option<String>,
    pub on_standby: usize,
    pub eligible: usize,
    pub held_back: BTreeMap<&'static str, usize>,
    pub chosen: Vec<Chosen>,
}

impl Check {
    pub fn nobody(
        mode: AlertMode,
        outcome: &'static str,
        area_id: Option<String>,
    ) -> Self {
        Self {
            mode,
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
        let mut check =
            Self::nobody(limits.mode, "nobody_eligible", Some(area_id));
        check.on_standby = candidates.len();
        for c in candidates {
            if let Some(reason) = c.held_back(&shortage.declined, limits, now) {
                *check.held_back.entry(reason).or_default() += 1;
                continue;
            }
            check.eligible += 1;
            if check.chosen.len() < limits.batch_size {
                check.chosen.push(Chosen {
                    alert_id: ulid_string(),
                    driver_id: c.driver_id.clone(),
                    area_id: c.area_id.clone(),
                    area_name: c.area_name.clone(),
                });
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
    let deadline = Instant::now() + shortage.time_left;
    tokio::spawn(async move {
        // Cancelled or taken since dispatch raised it.
        if !shortage.unmet.get() {
            return;
        }
        match store::check(&ctx.db, &shortage, &limits, Utc::now()).await {
            Ok(check) => {
                info!(
                    tag = "standby_check",
                    mode = check.mode.as_str(),
                    request_id = shortage.request_id,
                    batch = shortage.batch,
                    outcome = check.outcome,
                    area_id = check.area_id,
                    on_standby = check.on_standby,
                    eligible = check.eligible,
                    chosen = check.chosen.len(),
                );
                if check.mode == AlertMode::Live {
                    let shortage = &shortage;
                    futures::future::join_all(
                        check.chosen.iter().map(|c| {
                            send(&ctx, shortage, c, &limits, deadline)
                        }),
                    )
                    .await;
                }
            }
            Err(err) => error!(
                tag = "standby_check_failed",
                request_id = shortage.request_id,
                batch = shortage.batch,
                error = ?err,
            ),
        }
    });
}

/// Notes that a driver was offered a request, if they were alerted for it.
pub fn note_offer(ctx: &Arc<APIContext>, request_id: &str, driver_id: &str) {
    if Limits::from_config(&ctx.config).is_none() {
        return;
    }
    let ctx = ctx.clone();
    let (request, driver) = (request_id.to_owned(), driver_id.to_owned());
    tokio::spawn(async move {
        if let Err(err) = store::note_offer(&ctx.db, &request, &driver).await {
            warn!(tag = "standby_offer_not_noted", error = ?err);
        }
    });
}

/// Of `drivers`, those alerted for `request_id`.
///
/// They chose the area the pickup is in, and were told about this very
/// request, so their own pickup distance (2 km unless they set one) doesn't
/// hold them back from it: dispatch's search radius still does.
pub async fn alerted_drivers(
    ctx: &APIContext,
    request_id: &str,
    drivers: &[String],
) -> HashSet<String> {
    if drivers.is_empty() || Limits::from_config(&ctx.config).is_none() {
        return HashSet::new();
    }
    store::alerted_for(&ctx.db, request_id, drivers).await.unwrap_or_else(
        |err| {
            warn!(tag = "standby_alerted_unknown", error = ?err);
            HashSet::new()
        },
    )
}

/// How long the provider gets to answer.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Tries in all, when the provider can't be reached.
const SEND_TRIES: u32 = 3;
const RETRY_AFTER: Duration = Duration::from_secs(2);
/// An alert the phone hasn't received by then is dropped.
const MAX_TTL_SECS: u64 = 30;

/// The Android channel the driver app registers for these. Never a ride
/// offer's, which has its own sound and full-screen screen.
pub const ANDROID_CHANNEL: &str = "standby-alerts";
/// Tells the driver app what was tapped.
pub const CATEGORY: &str = "standby_alert";

/// What became of an alert that was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendResult {
    /// The provider took it. Not proof that the phone showed it.
    Accepted,
    /// It never went out. Doesn't use up the driver's limits.
    Failed(&'static str),
    /// It may have gone out, so it isn't tried again.
    Unknown,
    /// No longer wanted. Doesn't use up the driver's limits.
    Withdrawn(&'static str),
}

impl SendResult {
    pub fn parts(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Accepted => ("accepted", None),
            Self::Failed(why) => ("failed", Some(why)),
            Self::Unknown => ("unknown", None),
            Self::Withdrawn(why) => ("withdrawn", Some(why)),
        }
    }
}

/// Sends one alert if everything still holds, and records what happened.
///
/// A driver may still get one for a request taken a moment later: the phone
/// shows it whenever it arrives, up to its TTL. The app asks the server before
/// it offers anything.
async fn send(
    ctx: &APIContext,
    shortage: &Shortage,
    chosen: &Chosen,
    limits: &Limits,
    deadline: Instant,
) {
    let result = try_send(ctx, shortage, chosen, limits, deadline).await;
    let (outcome, detail) = result.parts();
    info!(
        tag = "standby_alert",
        alert_id = chosen.alert_id,
        request_id = shortage.request_id,
        outcome,
        detail,
    );
    if let Err(err) =
        store::finish_send(&ctx.db, &chosen.alert_id, result).await
    {
        error!(tag = "standby_alert_not_recorded", alert_id = chosen.alert_id, error = ?err);
    }
}

async fn try_send(
    ctx: &APIContext,
    shortage: &Shortage,
    chosen: &Chosen,
    limits: &Limits,
    deadline: Instant,
) -> SendResult {
    let mut tries = 0;
    loop {
        tries += 1;
        let target = match store::recheck(
            &ctx.db,
            shortage,
            &chosen.driver_id,
            Utc::now(),
        )
        .await
        {
            Ok(Ok(target)) => target,
            Ok(Err(why)) => return SendResult::Withdrawn(why),
            Err(err) => {
                error!(tag = "standby_recheck_failed", error = ?err);
                return SendResult::Failed("recheck");
            }
        };
        // Last, so that nothing slow comes between this and the send.
        if !shortage.unmet.get() {
            return SendResult::Withdrawn("search_over");
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left < limits.min_time_left {
            return SendResult::Withdrawn("too_late");
        }
        let expires_at = Utc::now() + left;
        let push = notification(
            chosen,
            shortage.categories.first().copied(),
            &target,
            left,
            expires_at,
        );
        // Recorded first, so an alert that goes out as the server stops still
        // counts against the driver's limits.
        if let Err(err) =
            store::begin_send(&ctx.db, &chosen.alert_id, expires_at).await
        {
            error!(tag = "standby_alert_not_recorded", alert_id = chosen.alert_id, error = ?err);
            return SendResult::Failed("record");
        }
        match tokio::time::timeout(SEND_TIMEOUT, ctx.notif.send(push)).await {
            Ok(Ok(answer)) => {
                if !answer.token_is_gone() {
                    return SendResult::Accepted;
                }
                crate::notif::retire_if_gone(
                    &ctx.db,
                    &chosen.driver_id,
                    &target.token,
                    &answer,
                )
                .await;
                return SendResult::Failed("token_gone");
            }
            Ok(Err(GorushError::Http(HttpError::Reqwest(err))))
                if err.is_connect() =>
            {
                if tries >= SEND_TRIES {
                    return SendResult::Failed("provider_unreachable");
                }
                tokio::time::sleep(RETRY_AFTER).await;
            }
            Ok(Err(GorushError::Push(_))) => {
                return SendResult::Failed("provider_refused");
            }
            Ok(Err(err)) => {
                warn!(tag = "standby_alert_unknown", error = %err);
                return SendResult::Unknown;
            }
            Err(_) => return SendResult::Unknown,
        }
    }
}

/// Where to send an alert.
#[derive(Debug, Clone)]
pub struct Target {
    pub token: String,
    pub platform: Platform,
}

/// What drivers and riders call a category.
pub fn vehicle_name(category: Option<VehicleCategory>) -> String {
    match category {
        None => "Ride".into(),
        Some(VehicleCategory::Bike) => "Boda".into(),
        Some(VehicleCategory::Auto) => "Tuk-tuk".into(),
        Some(VehicleCategory::Women) => "Women-only ride".into(),
        Some(other) => other.to_string(),
    }
}

/// Says what was asked for and roughly where: nothing about the rider, the
/// pickup, the trip or the fare.
fn notification(
    chosen: &Chosen,
    category: Option<VehicleCategory>,
    target: &Target,
    time_left: Duration,
    expires_at: DateTime<Utc>,
) -> Notification {
    let ttl = time_left.as_secs().min(MAX_TTL_SECS);
    NotificationBuilder::new()
        .token(target.token.clone())
        .platform(target.platform)
        .title(format!(
            "{} requested in {}",
            vehicle_name(category),
            chosen.area_name
        ))
        .message(
            "A customer just asked for one. Open SitWeGo to check if they're \
             still waiting.",
        )
        // Strings only: FCM takes nothing else.
        .data(json!({
            "category": CATEGORY,
            "type": CATEGORY,
            "alert_id": chosen.alert_id,
            "expires_at": expires_at.to_rfc3339(),
        }))
        .android_channel(ANDROID_CHANNEL)
        .android_color("#03a359")
        .android_tag(CATEGORY)
        .android_ttl_secs(u32::try_from(ttl).unwrap_or(0))
        .high_priority()
        .build()
        .expect("a token, a title and a message are all it needs")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            mode: AlertMode::DryRun,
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
            unmet: Unmet::default(),
        }
    }

    fn ready(driver: &str) -> Candidate {
        Candidate {
            driver_id: driver.into(),
            area_id: "area".into(),
            area_name: "Lusigeti".into(),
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
        let reason =
            |c: Candidate| c.held_back(&shortage().declined, &limits(), now());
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
            c.held_back(&[], &limits(), now())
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
            check.chosen.iter().map(|c| c.driver_id.as_str()).collect();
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
    fn an_alert_expires_soon_and_gives_nothing_away() {
        let chosen = Chosen {
            alert_id: "alert".into(),
            driver_id: "driver".into(),
            area_id: "area".into(),
            area_name: "Lusigeti".into(),
        };
        let target = Target {
            token: "token".into(),
            platform: Platform::Android,
        };
        let push = |left| {
            notification(
                &chosen,
                Some(VehicleCategory::Bike),
                &target,
                Duration::from_secs(left),
                now(),
            )
        };
        let n = push(110);
        assert_eq!(n.title, "Boda requested in Lusigeti");
        let android = n.android.unwrap();
        assert_eq!(android.ttl.as_deref(), Some("30s"));
        assert_eq!(
            android.notification.unwrap().channel_id.as_deref(),
            Some("standby-alerts")
        );
        let data = n.data.unwrap();
        let mut keys: Vec<_> = data.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["alert_id", "category", "expires_at", "type"]);
        assert!(data.as_object().unwrap().values().all(|v| v.is_string()));
        assert_eq!(push(21).android.unwrap().ttl.as_deref(), Some("21s"));
    }

    #[test]
    fn a_search_that_ends_has_no_unmet_request() {
        let clock = ShortageClock::default();
        let seen_by_alerts = clock.unmet.clone();
        clock.unmet.set(true);
        assert!(seen_by_alerts.get());
        drop(clock);
        assert!(!seen_by_alerts.get());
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
