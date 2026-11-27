//! Share my trip: a link a driver sends to someone they trust.
//!
//! The link carries a 256-bit random token after `#`, so it never reaches a
//! server or proxy log; only its SHA-256 is stored. Whoever holds it sees the
//! stage of the trip, its progress, a rounded ETA and how old the last fix
//! is: no map, no names, no plate, nothing about the rider. Access ends when
//! the trip ends, the driver stops it, or the server-set expiry passes.
//!
//! The pure part: tokens and what a viewer is shown. Storage is
//! `queries::trip_shares`, the routes `api::trip_share`.

use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::ride_display::Stage;

/// A fresh token: 32 random bytes, hex. Only ever shown to the driver.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// What is stored and looked up. `None` for anything that is not a token,
/// so a junk value never reaches the database.
pub fn token_hash(token: &str) -> Option<String> {
    let token = token.trim();
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hex::encode(Sha256::digest(token.to_ascii_lowercase())))
}

/// The stage as a viewer reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewStage {
    HeadingToPickup,
    AtPickup,
    OnTrip,
}

/// Everything a viewer is told. Deliberately small: see the module docs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShareView {
    pub stage: ViewStage,
    /// Of the current leg, 0 to 1, in steps of 5%. `None` when unknown.
    pub progress: Option<f64>,
    /// Whole minutes to the end of the current leg, at least 1. `None` when
    /// there is no estimate or it is too old to show as a figure.
    pub eta_minutes: Option<i64>,
    /// Seconds since the server last heard the car's position.
    pub updated_seconds_ago: Option<i64>,
    pub expires_at: DateTime<Utc>,
}

/// What the ride display knows, in milliseconds since the epoch.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisplayFacts {
    pub progress: Option<f64>,
    pub estimated_arrival_at: Option<i64>,
    pub eta_fresh_until: Option<i64>,
    pub location_observed_at: Option<i64>,
}

/// `None` when there is nothing a viewer may see: the trip is not live.
pub fn view_of(
    stage: Stage,
    facts: DisplayFacts,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<ShareView> {
    let stage = match stage {
        Stage::DriverArriving => ViewStage::HeadingToPickup,
        Stage::DriverArrived => ViewStage::AtPickup,
        Stage::OnTrip => ViewStage::OnTrip,
        Stage::Matching | Stage::Ended => return None,
    };
    let now_ms = now.timestamp_millis();
    let fresh = facts.eta_fresh_until.is_some_and(|until| now_ms <= until);
    let eta_minutes = facts
        .estimated_arrival_at
        .filter(|_| fresh && stage != ViewStage::AtPickup)
        .map(|at| {
            ((at - now_ms).max(0) as f64 / 60_000.0).ceil().max(1.0) as i64
        });
    Some(ShareView {
        stage,
        progress: facts
            .progress
            .filter(|p| p.is_finite())
            .map(|p| (p.clamp(0.0, 1.0) * 20.0).round() / 20.0),
        eta_minutes,
        updated_seconds_ago: facts
            .location_observed_at
            .map(|at| ((now_ms - at).max(0)) / 1000),
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn ms(secs_from_now: i64) -> i64 {
        (now().timestamp() + secs_from_now) * 1000
    }

    #[test]
    fn tokens_are_long_random_and_hash_to_the_same_value_in_any_case() {
        let a = new_token();
        let b = new_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        let h = token_hash(&a).unwrap();
        assert_eq!(h.len(), 64);
        assert_ne!(h, a, "the stored value is not the token");
        assert_eq!(token_hash(&a.to_uppercase()), Some(h.clone()));
        assert_eq!(token_hash(&format!(" {a}\n")), Some(h));
    }

    #[test]
    fn anything_else_is_not_a_token() {
        assert_eq!(token_hash(""), None);
        assert_eq!(token_hash(&"a".repeat(63)), None);
        assert_eq!(token_hash(&"a".repeat(65)), None);
        assert_eq!(token_hash(&"g".repeat(64)), None);
        assert_eq!(token_hash(&format!("{}/", "a".repeat(63))), None);
    }

    #[test]
    fn a_trip_not_live_shows_nothing() {
        let exp = now();
        assert_eq!(
            view_of(Stage::Ended, DisplayFacts::default(), exp, now()),
            None
        );
        assert_eq!(
            view_of(Stage::Matching, DisplayFacts::default(), exp, now()),
            None
        );
    }

    #[test]
    fn a_fresh_eta_is_rounded_up_to_whole_minutes() {
        let facts = DisplayFacts {
            progress: Some(0.437),
            estimated_arrival_at: Some(ms(61)),
            eta_fresh_until: Some(ms(30)),
            location_observed_at: Some(ms(-12)),
        };
        let v = view_of(Stage::OnTrip, facts, now(), now()).unwrap();
        assert_eq!(v.stage, ViewStage::OnTrip);
        assert_eq!(v.eta_minutes, Some(2));
        assert_eq!(v.progress, Some(0.45));
        assert_eq!(v.updated_seconds_ago, Some(12));
    }

    #[test]
    fn a_stale_eta_is_not_shown_as_a_figure() {
        let facts = DisplayFacts {
            estimated_arrival_at: Some(ms(600)),
            eta_fresh_until: Some(ms(-1)),
            ..Default::default()
        };
        let v = view_of(Stage::DriverArriving, facts, now(), now()).unwrap();
        assert_eq!(v.stage, ViewStage::HeadingToPickup);
        assert_eq!(v.eta_minutes, None);
    }

    #[test]
    fn an_eta_in_the_past_says_one_minute_and_at_pickup_says_none() {
        let facts = DisplayFacts {
            estimated_arrival_at: Some(ms(-30)),
            eta_fresh_until: Some(ms(30)),
            progress: Some(f64::NAN),
            ..Default::default()
        };
        assert_eq!(
            view_of(Stage::OnTrip, facts, now(), now()).unwrap().eta_minutes,
            Some(1)
        );
        let at_pickup =
            view_of(Stage::DriverArrived, facts, now(), now()).unwrap();
        assert_eq!(at_pickup.eta_minutes, None);
        assert_eq!(at_pickup.progress, None);
    }

    #[test]
    fn the_view_carries_no_identity() {
        let v = view_of(Stage::OnTrip, DisplayFacts::default(), now(), now())
            .unwrap();
        let json = serde_json::to_value(&v).unwrap();
        let mut keys: Vec<&str> =
            json.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "eta_minutes",
                "expires_at",
                "progress",
                "stage",
                "updated_seconds_ago"
            ]
        );
    }
}
