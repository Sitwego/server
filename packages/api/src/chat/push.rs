//! Push notification for a chat message whose recipient is not connected.
//!
//! Only for stored messages: never for typing or read receipts, and never for
//! a duplicate send. A failed push is logged by `notif::spawn_notify` and never
//! fails the send: the message is stored, and the recipient sees it on their
//! next join whatever happens to the push.
//!
//! The server does not know the recipient's language, so the title and a
//! quick reply's label are English (PLAN.md §5).

use std::sync::Arc;

use db_store::Database;
use notif_api::GorushClient;
use serde_json::json;

use super::frames::{ChatMessage, Kind, Role};
use super::quick_replies;
use crate::queries::ride_chat::ConversationRow;

/// How much of a text message the notification shows.
pub const PREVIEW_CHARS: usize = 100;

/// The Android notification channel both apps register for chat.
pub const ANDROID_CHANNEL: &str = "ride-chat";

/// What the app does when the notification is tapped: open the active ride
/// and its chat.
pub const CLICK_ACTION: &str = "OPEN_RIDE_CHAT";

/// Who gets `message` in `conv`, and in which role.
pub fn recipient(
    conv: &ConversationRow,
    message: &ChatMessage,
) -> (Role, String) {
    match message.sender_role {
        Role::Rider => (Role::Driver, conv.driver_id.clone()),
        _ => (Role::Rider, conv.rider_id.clone()),
    }
}

pub fn title(sender: Role) -> &'static str {
    match sender {
        Role::Driver => "Message from your driver",
        _ => "Message from your rider",
    }
}

/// The notification body: the text, cut to `PREVIEW_CHARS` characters, or a
/// quick reply's English label.
pub fn preview(message: &ChatMessage) -> String {
    match message.kind {
        Kind::QuickReply => message
            .quick_reply_code
            .as_deref()
            .and_then(quick_replies::english_label)
            .unwrap_or("New message")
            .to_string(),
        _ if message.body.chars().count() > PREVIEW_CHARS => {
            let cut: String =
                message.body.chars().take(PREVIEW_CHARS - 1).collect();
            format!("{}…", cut.trim_end())
        }
        _ => message.body.clone(),
    }
}

/// Sends the notification in the background. Collapses per conversation, so a
/// burst of messages shows as one notification.
pub fn notify(
    db: Arc<Database>,
    notif: Arc<GorushClient>,
    conv: &ConversationRow,
    message: &ChatMessage,
) {
    let (_, recipient_id) = recipient(conv, message);
    let title = title(message.sender_role);
    let body = preview(message);
    // FCM data values must be strings. `category` routes the tap in the
    // driver app (notificationRouter), `type` in the rider app.
    let data = json!({
        "category": "ride_chat",
        "type": "ride_chat",
        "ride_id": conv.ride_id,
        "conversation_id": conv.id,
        "seq": message.seq.to_string(),
    });
    let tag = conv.id.clone();
    crate::notif::spawn_notify(db, notif, recipient_id, move |b| {
        b.title(title)
            .message(body)
            .data(data)
            .android_channel(ANDROID_CHANNEL)
            .android_color("#ed1380")
            .android_tag(tag)
            .click_action(CLICK_ACTION)
            .high_priority()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn message(kind: Kind, body: &str, code: Option<&str>) -> ChatMessage {
        ChatMessage {
            conversation_id: "c".into(),
            seq: 1,
            client_msg_id: Uuid::nil(),
            sender_role: Role::Driver,
            kind,
            body: body.into(),
            quick_reply_code: code.map(str::to_string),
            created_at: 0,
        }
    }

    #[test]
    fn short_text_is_shown_whole() {
        assert_eq!(preview(&message(Kind::Text, "Nakuja", None)), "Nakuja");
    }

    #[test]
    fn long_text_is_cut_to_a_hundred_characters() {
        let long = "é".repeat(150);
        let shown = preview(&message(Kind::Text, &long, None));
        assert_eq!(shown.chars().count(), PREVIEW_CHARS);
        assert!(shown.ends_with('…'));
        let exactly = "a".repeat(PREVIEW_CHARS);
        assert_eq!(preview(&message(Kind::Text, &exactly, None)), exactly);
    }

    #[test]
    fn a_quick_reply_shows_its_english_label() {
        let m = message(Kind::QuickReply, "", Some("DRIVER_ARRIVED"));
        assert_eq!(preview(&m), "I've arrived");
    }

    #[test]
    fn the_recipient_is_the_other_participant() {
        let conv = ConversationRow {
            id: "c".into(),
            ride_id: "r".into(),
            driver_id: "d".into(),
            rider_id: "u".into(),
            last_seq: 1,
            rider_read_seq: 0,
            driver_read_seq: 0,
            opened_at: chrono::Utc::now().fixed_offset(),
            closed_at: None,
            close_reason: None,
        };
        let from_driver = message(Kind::Text, "hi", None);
        assert_eq!(
            recipient(&conv, &from_driver),
            (Role::Rider, "u".to_string())
        );
        assert_eq!(title(Role::Driver), "Message from your driver");
        let mut from_rider = from_driver;
        from_rider.sender_role = Role::Rider;
        assert_eq!(
            recipient(&conv, &from_rider),
            (Role::Driver, "d".to_string())
        );
    }
}
