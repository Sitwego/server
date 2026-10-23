//! Whether a ride offers chat: the `chat_available` flag in the ride payloads.
//!
//! True only when all three hold:
//!
//! 1. the server kill switch is on (`RIDE_CHAT_ENABLED`);
//! 2. the ride falls inside the rollout (`CHAT_ROLLOUT_PERCENT`, bucketed on
//!    the ride id, so one ride never flips between yes and no);
//! 3. the OTHER participant's app can chat: it has reported a version, and
//!    that version is at least the configured minimum for its app
//!    (`CHAT_MIN_VERSION_CAPTAIN` / `CHAT_MIN_VERSION_CUSTOMER`).
//!
//! Apps report their version through `PUT /api/profile/device-info`. Builds
//! from before chat never report one, so they count as unable to chat
//! without any special case.

use sea_orm::EntityTrait;

use crate::APIContext;
use crate::schemas::profile;

/// The participant on the other side of the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counterpart {
    /// The caller is the rider; the driver uses the captain app.
    Driver,
    /// The caller is the driver; the rider uses the customer app.
    Rider,
}

/// Looks up the counterpart's app version and decides.
pub async fn chat_available(
    ctx: &APIContext,
    ride_id: &str,
    counterpart: Counterpart,
    counterpart_id: &str,
) -> bool {
    let config = &ctx.config;
    if !config.ride_chat_enabled
        || !in_rollout(ride_id, config.chat_rollout_percent)
    {
        return false;
    }
    let version = match profile::Entity::find_by_id(counterpart_id)
        .one(ctx.db.conn())
        .await
    {
        Ok(found) => found.and_then(|p| p.backend_app_version),
        Err(err) => {
            // The ride screen must not fail over chat; no button is the safe
            // direction.
            tracing::warn!(
                tag = "chat_availability",
                ride_id,
                error = %err,
                "Could not read the counterpart's app version"
            );
            return false;
        }
    };
    let minimum = match counterpart {
        Counterpart::Driver => &config.chat_min_version_captain,
        Counterpart::Rider => &config.chat_min_version_customer,
    };
    supports_chat(version.as_deref(), minimum)
}

/// Whether `ride_id` is inside a `percent` rollout. Stable: FNV-1a of the id,
/// so the same ride gets the same answer on every replica and every call.
pub fn in_rollout(ride_id: &str, percent: u8) -> bool {
    if percent >= 100 {
        return true;
    }
    let mut hash: u32 = 0x811c_9dc5;
    for byte in ride_id.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash % 100 < u32::from(percent)
}

/// Whether an app at `reported` can chat, given the `minimum` version (empty:
/// any version that is reported at all).
pub fn supports_chat(reported: Option<&str>, minimum: &str) -> bool {
    let Some(reported) = reported.and_then(parse_version) else {
        return false;
    };
    match parse_version(minimum) {
        Some(minimum) => reported >= minimum,
        None => minimum.trim().is_empty(),
    }
}

/// `"1.2.10"` → `[1, 2, 10]`, compared part by part. Anything else is not a
/// version.
pub fn parse_version(v: &str) -> Option<Vec<u64>> {
    let v = v.trim();
    if v.is_empty() || v.len() > 32 {
        return None;
    }
    let mut parts: Vec<u64> =
        v.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    // 1.2 and 1.2.0 are the same version.
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_that_never_reported_a_version_cannot_chat() {
        assert!(!supports_chat(None, ""));
        assert!(!supports_chat(None, "0.0.1"));
    }

    #[test]
    fn with_no_minimum_any_reported_version_can_chat() {
        assert!(supports_chat(Some("0.0.78"), ""));
        assert!(!supports_chat(Some("garbage"), ""));
    }

    #[test]
    fn versions_compare_numerically_not_as_text() {
        assert!(supports_chat(Some("0.0.100"), "0.0.78"));
        assert!(!supports_chat(Some("0.0.9"), "0.0.78"));
        assert!(supports_chat(Some("1.0"), "1.0.0"));
        assert!(supports_chat(Some("1.10.0"), "1.9.9"));
        assert!(!supports_chat(Some("1.0.0"), "1.0.1"));
    }

    #[test]
    fn a_malformed_minimum_closes_the_gate() {
        assert!(!supports_chat(Some("9.9.9"), "next"));
    }

    #[test]
    fn rollout_edges_and_stability() {
        assert!(!in_rollout("01JB2R6Y8Q0000000000000001", 0));
        assert!(in_rollout("01JB2R6Y8Q0000000000000001", 100));
        let first = in_rollout("01JB2R6Y8Q0000000000000002", 50);
        assert_eq!(in_rollout("01JB2R6Y8Q0000000000000002", 50), first);
    }

    #[test]
    fn rollout_admits_roughly_its_share() {
        let admitted = (0..10_000)
            .filter(|i| in_rollout(&format!("ride-{i}"), 25))
            .count();
        assert!((2_000..3_000).contains(&admitted), "{admitted}");
    }
}
