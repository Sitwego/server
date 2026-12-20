//! Pushes a snapshot to the rider's device as an FCM data message.
//!
//! Data-only on purpose: the rider app renders the notification itself, so
//! the system must not show one of its own. The recipient is always the
//! ride's rider as stored on the ride, and the token is the one that rider's
//! signed-in app registered through `PUT /api/profile/device-info`; nothing
//! here is addressed by a client-supplied id or a topic.

use notif_api::{GorushError, NotificationBuilder, Platform};
use sea_orm::EntityTrait;
use serde_json::json;

use super::Snapshot;
use crate::APIContext;
use crate::chat::availability::parse_version;
use crate::schemas::profile;

/// `data.swg_msg` of a snapshot push. There is deliberately no `type` key:
/// rider builds from before Live Updates turn any data message with a `type`
/// into a tray notification.
pub const MESSAGE_KIND: &str = "ride_display";

/// One key for every snapshot of a rider: while the device is unreachable FCM
/// keeps only the newest, which is all a self-contained snapshot needs.
pub const COLLAPSE_KEY: &str = "swg_ride_display";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// The ride ended. Kept long: it is what clears the display.
    Terminal,
    /// A stage change the rider should see now.
    Lifecycle,
    /// A routine ETA update large enough to be worth waking the device for.
    RoutineUrgent,
    Routine,
}

impl Urgency {
    pub fn high_priority(self) -> bool {
        !matches!(self, Urgency::Routine)
    }

    /// How long FCM holds the message for an unreachable device. A routine
    /// snapshot is worthless once the next heartbeat has replaced it.
    pub fn ttl_secs(self, heartbeat_secs: i64) -> u32 {
        match self {
            Urgency::Terminal => 6 * 60 * 60,
            Urgency::Lifecycle => 15 * 60,
            Urgency::RoutineUrgent | Urgency::Routine => {
                heartbeat_secs.clamp(30, 600) as u32
            }
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Urgency::Terminal => "terminal",
            Urgency::Lifecycle => "lifecycle",
            Urgency::RoutineUrgent => "routine_urgent",
            Urgency::Routine => "routine",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// Nothing to send to, and retrying will not change that soon.
    NotEligible(&'static str),
}

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("database: {0}")]
    Db(#[from] sea_orm::DbErr),
    #[error("push gateway: {0}")]
    Gateway(#[from] GorushError),
    #[error("could not build the push: {0}")]
    Build(&'static str),
}

/// Whether a rider app at `reported` renders snapshots. An empty minimum
/// means no build does yet, so nothing is sent until it is set.
pub fn app_can_render(reported: Option<&str>, minimum: &str) -> bool {
    match (reported.and_then(parse_version), parse_version(minimum)) {
        (Some(reported), Some(minimum)) => reported >= minimum,
        _ => false,
    }
}

/// Why this rider gets no snapshot pushes, or `None` when they do.
pub fn ineligibility(
    profile: &profile::Model,
    min_version: &str,
) -> Option<&'static str> {
    if profile.device_token.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return Some("no_device_token");
    }
    let device = profile.client_device_type.as_deref().unwrap_or("");
    if device.to_lowercase().contains("ios") {
        return Some("not_android");
    }
    if !app_can_render(profile.backend_app_version.as_deref(), min_version) {
        return Some("app_version");
    }
    None
}

/// The FCM `data` map. Every value is a string, as FCM requires.
pub fn payload(snapshot: &Snapshot) -> serde_json::Value {
    json!({
        "swg_msg": MESSAGE_KIND,
        "v": snapshot.schema_version.to_string(),
        "snapshot": serde_json::to_string(snapshot).unwrap_or_default(),
    })
}

pub async fn send(
    ctx: &APIContext,
    snapshot: &Snapshot,
    urgency: Urgency,
) -> Result<Outcome, DispatchError> {
    let Some(profile) = profile::Entity::find_by_id(&snapshot.rider_id)
        .one(ctx.db.conn())
        .await?
    else {
        return Ok(Outcome::NotEligible("no_profile"));
    };
    if let Some(reason) =
        ineligibility(&profile, &ctx.config.live_update_min_version_customer)
    {
        return Ok(Outcome::NotEligible(reason));
    }

    let token = profile.device_token.unwrap_or_default();
    let builder = NotificationBuilder::new()
        .token(token.clone())
        .platform(Platform::Android)
        .data(payload(snapshot))
        .data_only()
        .android_collapse_key(COLLAPSE_KEY)
        .android_ttl_secs(
            urgency.ttl_secs(ctx.config.live_update_heartbeat_secs),
        );
    let builder = if urgency.high_priority() {
        builder.high_priority()
    } else {
        builder.normal_priority()
    };
    let notification = builder.build().map_err(DispatchError::Build)?;
    let sent = ctx.notif.send(notification).await?;
    crate::notif::retire_if_gone(&ctx.db, &snapshot.rider_id, &token, &sent)
        .await;
    Ok(Outcome::Sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_sent_until_a_minimum_version_is_configured() {
        assert!(!app_can_render(Some("0.0.29"), ""));
        assert!(!app_can_render(None, "0.0.29"));
        assert!(!app_can_render(Some("0.0.28"), "0.0.29"));
        assert!(app_can_render(Some("0.0.29"), "0.0.29"));
        assert!(app_can_render(Some("0.1"), "0.0.29"));
        assert!(!app_can_render(Some("9.9.9"), "soon"));
    }

    #[test]
    fn only_lifecycle_and_large_eta_moves_are_high_priority() {
        assert!(Urgency::Terminal.high_priority());
        assert!(Urgency::Lifecycle.high_priority());
        assert!(Urgency::RoutineUrgent.high_priority());
        assert!(!Urgency::Routine.high_priority());
    }

    #[test]
    fn a_routine_snapshot_lives_one_heartbeat_and_a_terminal_one_for_hours() {
        assert_eq!(Urgency::Routine.ttl_secs(120), 120);
        assert_eq!(Urgency::Routine.ttl_secs(5), 30);
        assert_eq!(Urgency::Lifecycle.ttl_secs(120), 900);
        assert_eq!(Urgency::Terminal.ttl_secs(120), 21_600);
    }
}
