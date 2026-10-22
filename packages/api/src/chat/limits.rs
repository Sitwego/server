//! What a send must look like, and how often things may be sent.
//!
//! - **Body**: control characters other than `\n` are stripped, then the text
//!   is trimmed. Empty is refused, more than 500 characters is `too_long`.
//!   Characters are Unicode scalar values, which is what Postgres
//!   `char_length` counts, so this and the column's CHECK agree.
//! - **Rate**: 10 sends per 10s per sender, on the shared Redis token bucket
//!   (`redis_store::rate_limit`), so the limit holds across a sender's
//!   sessions and across replicas.
//! - **Typing**: at most one `typing` per 2s per session is passed on.

use std::time::{Duration, Instant};

use redis_store::rate_limit::limiter::algo_tag;
use redis_store::rate_limit::{Algo, FailMode, KeyScope, Policy, build_key};

use super::frames::{ErrorCode, Kind, Role, SendMsg};
use super::quick_replies;
use crate::queries::ride_chat::NewMessage;

pub const MAX_BODY_CHARS: usize = 500;

const TYPING_EVERY: Duration = Duration::from_secs(2);

/// 10 sends per 10s per sender. Fail-open: during a Redis outage a chat that
/// still works matters more than an exact limit, and the body and size caps
/// still apply.
pub fn send_policy() -> Policy {
    Policy {
        algo: Algo::TokenBucket,
        scope: KeyScope::User,
        capacity: 10,
        window: Duration::from_secs(10),
        fail_mode: FailMode::Open,
        cost: 1,
    }
}

/// The limiter key for one sender, in the same `rl:` namespace as the HTTP
/// limits.
pub fn send_limit_key(sender_id: &str) -> String {
    build_key(algo_tag(Algo::TokenBucket), "user", sender_id, "chat_send")
}

/// Checks and normalises a send from someone in `role`.
pub fn normalize(role: Role, send: &SendMsg) -> Result<NewMessage, ErrorCode> {
    let (body, quick_reply_code) = match send.kind {
        Kind::Text => {
            if send.quick_reply_code.as_deref().is_some_and(|c| !c.is_empty()) {
                return Err(ErrorCode::Invalid);
            }
            let body: String = send
                .body
                .chars()
                .filter(|c| *c == '\n' || !c.is_control())
                .collect();
            let body = body.trim();
            if body.is_empty() {
                return Err(ErrorCode::Invalid);
            }
            if body.chars().count() > MAX_BODY_CHARS {
                return Err(ErrorCode::TooLong);
            }
            (body.to_string(), None)
        }
        Kind::QuickReply => {
            let code = match send.quick_reply_code.as_deref() {
                Some(code) if !code.is_empty() => code,
                _ => return Err(ErrorCode::Invalid),
            };
            if !quick_replies::allowed(role, code) {
                return Err(ErrorCode::InvalidQuickReply);
            }
            // A quick reply's text is the code; any body is ignored.
            (String::new(), Some(code.to_string()))
        }
        // Only the server writes system messages.
        Kind::System => return Err(ErrorCode::Invalid),
    };
    Ok(NewMessage {
        client_msg_id: send.client_msg_id,
        kind: send.kind,
        body,
        quick_reply_code,
    })
}

/// Passes at most one `typing` per 2s for one session. Ephemeral: nothing is
/// stored, so an in-process throttle per session is enough.
#[derive(Debug, Default)]
pub struct TypingThrottle {
    last: Option<Instant>,
}

impl TypingThrottle {
    pub fn allow(&mut self, now: Instant) -> bool {
        match self.last {
            Some(last) if now.duration_since(last) < TYPING_EVERY => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn text(body: &str) -> SendMsg {
        SendMsg {
            client_msg_id: Uuid::nil(),
            kind: Kind::Text,
            body: body.to_string(),
            quick_reply_code: None,
        }
    }

    fn quick(code: Option<&str>) -> SendMsg {
        SendMsg {
            client_msg_id: Uuid::nil(),
            kind: Kind::QuickReply,
            body: "ignored".to_string(),
            quick_reply_code: code.map(str::to_string),
        }
    }

    fn body_of(send: &SendMsg) -> Result<String, ErrorCode> {
        normalize(Role::Rider, send).map(|m| m.body)
    }

    #[test]
    fn text_is_trimmed_and_keeps_inner_newlines() {
        assert_eq!(
            body_of(&text("  Niko gate\nya pili \n")),
            Ok("Niko gate\nya pili".into())
        );
    }

    #[test]
    fn control_characters_other_than_newline_are_stripped() {
        assert_eq!(
            body_of(&text("a\u{0}b\r\nc\u{7}\td\u{1b}")),
            Ok("ab\ncd".into())
        );
    }

    #[test]
    fn empty_and_whitespace_only_text_is_invalid() {
        for body in ["", "   ", "\n\n", "\u{0}\u{7}"] {
            assert_eq!(
                body_of(&text(body)),
                Err(ErrorCode::Invalid),
                "{body:?}"
            );
        }
    }

    #[test]
    fn five_hundred_characters_fit_and_five_hundred_one_do_not() {
        assert!(body_of(&text(&"a".repeat(500))).is_ok());
        assert_eq!(body_of(&text(&"a".repeat(501))), Err(ErrorCode::TooLong));
    }

    #[test]
    fn length_counts_characters_not_bytes() {
        // 500 two-byte characters, as Postgres char_length counts them.
        assert!(body_of(&text(&"é".repeat(500))).is_ok());
        assert_eq!(body_of(&text(&"😀".repeat(501))), Err(ErrorCode::TooLong));
    }

    #[test]
    fn surrounding_whitespace_does_not_count_toward_the_limit() {
        let padded = format!("   {}   ", "a".repeat(500));
        assert!(body_of(&text(&padded)).is_ok());
    }

    #[test]
    fn text_carrying_a_quick_reply_code_is_invalid() {
        let mut send = text("hello");
        send.quick_reply_code = Some("RIDER_COMING_OUT".into());
        assert_eq!(body_of(&send), Err(ErrorCode::Invalid));
    }

    #[test]
    fn a_quick_reply_must_be_one_of_the_senders_codes() {
        let ok =
            normalize(Role::Rider, &quick(Some("RIDER_COMING_OUT"))).unwrap();
        assert_eq!(ok.body, "");
        assert_eq!(ok.quick_reply_code.as_deref(), Some("RIDER_COMING_OUT"));

        assert_eq!(
            normalize(Role::Rider, &quick(Some("DRIVER_ARRIVED"))),
            Err(ErrorCode::InvalidQuickReply)
        );
        assert_eq!(
            normalize(Role::Driver, &quick(Some("BOGUS"))),
            Err(ErrorCode::InvalidQuickReply)
        );
        assert_eq!(
            normalize(Role::Driver, &quick(None)),
            Err(ErrorCode::Invalid)
        );
        assert_eq!(
            normalize(Role::Driver, &quick(Some(""))),
            Err(ErrorCode::Invalid)
        );
    }

    #[test]
    fn clients_cannot_send_system_messages() {
        let mut send = text("hi");
        send.kind = Kind::System;
        assert_eq!(body_of(&send), Err(ErrorCode::Invalid));
    }

    #[test]
    fn typing_passes_once_per_two_seconds() {
        let mut throttle = TypingThrottle::default();
        let t0 = Instant::now();
        assert!(throttle.allow(t0));
        assert!(!throttle.allow(t0 + Duration::from_millis(1_999)));
        assert!(throttle.allow(t0 + Duration::from_millis(2_000)));
        assert!(!throttle.allow(t0 + Duration::from_millis(2_500)));
    }

    #[test]
    fn the_send_limit_is_ten_per_ten_seconds_per_sender() {
        let p = send_policy();
        assert_eq!((p.capacity, p.window), (10, Duration::from_secs(10)));
        assert_ne!(send_limit_key("a"), send_limit_key("b"));
    }
}
