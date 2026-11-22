//! Push notifications for a cancelled ride, so the other side finds out even
//! when their app is in the background or closed.
//!
//! Two cases:
//! - **Offer withdrawn:** the rider gave up the search while a driver had the
//!   offer on screen. The gRPC `RIDE_REQUEST_CANCELLED` notice closes the
//!   popup in new driver builds. This push is what the driver sees in the tray
//!   whatever their build, so it goes to every driver: a push is only ever
//!   displayed by the apps, never read as an offer.
//! - **Ride cancelled after accept:** whoever cancels, the other participant is
//!   told. An admin cancel tells both.
//! - **Search cancelled by support:** an admin cancelled before any driver
//!   accepted. The rider is still waiting for a driver, so they are told.
//!
//! The values match what each app already handles. Driver app: `category`
//! picks the channel and where a tap goes (`notificationRouter.ts`). Rider
//! app: `type` picks where a tap goes (`hooks/notification.ts`). FCM data
//! values must all be strings. `OPEN_RIDE_TRACKING` is a `click_action` both
//! apps list in their Android manifest, so a tap opens the app.
//!
//! The server doesn't know the recipient's language, so the text is English,
//! like every other push.

use std::sync::Arc;

use db_store::Database;
use notif_api::GorushClient;
use serde_json::{Value, json};

use crate::types::AccountType;

/// The driver app's channel for cancelled rides (`CHANNEL.RIDE_CANCELED`).
pub const DRIVER_CANCEL_CHANNEL: &str = "ride-canceled";
/// The rider app's channel for ride status changes.
pub const RIDER_CANCEL_CHANNEL: &str = "ride-updates";
const CLICK_ACTION: &str = "OPEN_RIDE_TRACKING";
const COLOR: &str = "#ed1380";

#[derive(Debug, Clone, PartialEq)]
pub struct CancelPush {
    pub recipient_id: String,
    pub title: &'static str,
    pub message: &'static str,
    pub channel: &'static str,
    pub data: Value,
}

/// For the driver holding the offer when the rider gave up the search.
///
/// `category` is `system` rather than `ride_update`: in the driver app a
/// `ride_update` tap opens the ride screen, and there is no ride. `system`
/// opens the map. The Android channel is still the cancel one.
pub fn offer_withdrawn(driver_id: &str, ride_id: &str) -> CancelPush {
    CancelPush {
        recipient_id: driver_id.to_string(),
        title: "Ride request cancelled",
        message: "The rider cancelled this request before it was accepted.",
        channel: DRIVER_CANCEL_CHANNEL,
        data: json!({
            "category": "system",
            "type": "RideRequestCancelled",
            "ride_id": ride_id,
        }),
    }
}

/// For whoever didn't cancel an accepted ride. Empty when the caller is
/// neither side, which `cancel_ride` never allows.
pub fn ride_cancelled(
    ride_id: &str,
    driver_id: &str,
    rider_id: &str,
    cancelled_by: AccountType,
) -> Vec<CancelPush> {
    let to_driver = |message| CancelPush {
        recipient_id: driver_id.to_string(),
        title: "Ride cancelled",
        message,
        channel: DRIVER_CANCEL_CHANNEL,
        data: json!({
            "category": "ride_update",
            "type": "RideCancelEvent",
            "ride_id": ride_id,
        }),
    };
    let to_rider = |title, message| CancelPush {
        recipient_id: rider_id.to_string(),
        title,
        message,
        channel: RIDER_CANCEL_CHANNEL,
        data: json!({ "type": "ride_updates", "ride_id": ride_id }),
    };

    match cancelled_by {
        AccountType::Customer => {
            vec![to_driver("The rider cancelled this ride.")]
        }
        AccountType::Driver => vec![to_rider(
            "Your driver cancelled",
            "Sorry, your driver had to cancel. Please request a new ride.",
        )],
        AccountType::Admin => vec![
            to_driver("This ride was cancelled by Sitwego support."),
            to_rider(
                "Your ride was cancelled",
                "Sitwego support cancelled this ride. Please request a new \
                 ride if you still need one.",
            ),
        ],
    }
}

/// For the rider whose search an admin cancelled before any driver accepted.
/// Same channel and tap target as the rider's other cancel push.
pub fn search_cancelled_by_support(
    ride_id: &str,
    rider_id: &str,
) -> CancelPush {
    CancelPush {
        recipient_id: rider_id.to_string(),
        title: "Your ride request was cancelled",
        message: "Sitwego support cancelled this request. Please request a \
                  new ride if you still need one.",
        channel: RIDER_CANCEL_CHANNEL,
        data: json!({ "type": "ride_updates", "ride_id": ride_id }),
    }
}

/// Sends in the background. A failed push is logged by `spawn_notify` and
/// never affects the cancel, which is already stored.
pub fn send(db: Arc<Database>, notif: Arc<GorushClient>, push: CancelPush) {
    let CancelPush {
        recipient_id,
        title,
        message,
        channel,
        data,
    } = push;
    // One cancel notification per ride: a repeat replaces it on the device.
    let tag = format!(
        "ride-cancel-{}",
        data["ride_id"].as_str().unwrap_or_default()
    );
    super::spawn_notify(db, notif, recipient_id, move |b| {
        b.title(title)
            .message(message)
            .data(data)
            .android_channel(channel)
            .android_color(COLOR)
            .android_tag(tag)
            .click_action(CLICK_ACTION)
            .high_priority()
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipients(pushes: &[CancelPush]) -> Vec<&str> {
        pushes.iter().map(|p| p.recipient_id.as_str()).collect()
    }

    #[test]
    fn the_offered_driver_is_told_and_sent_to_the_map() {
        let push = offer_withdrawn("d1", "r1");
        assert_eq!(push.recipient_id, "d1");
        assert_eq!(push.channel, DRIVER_CANCEL_CHANNEL);
        assert_eq!(push.data["category"], "system");
        assert_eq!(push.data["ride_id"], "r1");
    }

    #[test]
    fn the_side_that_did_not_cancel_is_told() {
        let by_rider = ride_cancelled("r1", "d1", "c1", AccountType::Customer);
        assert_eq!(recipients(&by_rider), ["d1"]);
        assert_eq!(by_rider[0].channel, DRIVER_CANCEL_CHANNEL);
        assert_eq!(by_rider[0].data["category"], "ride_update");
        assert_eq!(by_rider[0].data["type"], "RideCancelEvent");

        let by_driver = ride_cancelled("r1", "d1", "c1", AccountType::Driver);
        assert_eq!(recipients(&by_driver), ["c1"]);
        assert_eq!(by_driver[0].channel, RIDER_CANCEL_CHANNEL);
        assert_eq!(by_driver[0].data["type"], "ride_updates");
    }

    #[test]
    fn an_admin_cancel_tells_both() {
        let pushes = ride_cancelled("r1", "d1", "c1", AccountType::Admin);
        assert_eq!(recipients(&pushes), ["d1", "c1"]);
    }

    #[test]
    fn a_support_cancel_before_acceptance_tells_the_rider() {
        let push = search_cancelled_by_support("r1", "c1");
        assert_eq!(push.recipient_id, "c1");
        assert_eq!(push.channel, RIDER_CANCEL_CHANNEL);
        assert_eq!(push.data["type"], "ride_updates");
        assert_eq!(push.data["ride_id"], "r1");
    }

    #[test]
    fn every_data_value_is_a_string() {
        let mut all = ride_cancelled("r1", "d1", "c1", AccountType::Admin);
        all.push(offer_withdrawn("d1", "r1"));
        all.push(search_cancelled_by_support("r1", "c1"));
        for push in all {
            for (key, value) in push.data.as_object().unwrap() {
                assert!(value.is_string(), "{key} is not a string");
            }
        }
    }
}
