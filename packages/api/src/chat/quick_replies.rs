//! Quick replies: fixed messages sent as codes, never as text.
//!
//! Each app renders a code's label in its own user's language. The server only
//! needs to check that the sender's role may send the code, and an English
//! label for push notifications (the server does not know the recipient's
//! language; see PLAN.md §5).

use super::frames::Role;

/// `(code, role allowed to send it, English label)`.
const QUICK_REPLIES: [(&str, Role, &str); 9] = [
    ("DRIVER_ON_THE_WAY", Role::Driver, "I'm on my way"),
    ("DRIVER_ARRIVED", Role::Driver, "I've arrived"),
    (
        "DRIVER_TRAFFIC_DELAY",
        Role::Driver,
        "I'm delayed by traffic",
    ),
    ("DRIVER_CANT_FIND_YOU", Role::Driver, "I can't find you"),
    ("DRIVER_WAITING", Role::Driver, "I'm waiting for you"),
    ("RIDER_COMING_OUT", Role::Rider, "I'm coming out"),
    ("RIDER_WAIT_2_MIN", Role::Rider, "Please wait 2 minutes"),
    ("RIDER_AT_PICKUP", Role::Rider, "I'm at the pickup point"),
    ("RIDER_PLEASE_CALL", Role::Rider, "Please call me"),
];

/// Whether `role` may send `code`. Codes are case-sensitive.
pub fn allowed(role: Role, code: &str) -> bool {
    QUICK_REPLIES.iter().any(|&(c, r, _)| c == code && r == role)
}

/// The English label for any known code, whichever role sends it.
pub fn english_label(code: &str) -> Option<&'static str> {
    QUICK_REPLIES
        .iter()
        .find(|&&(c, _, _)| c == code)
        .map(|&(_, _, label)| label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_role_may_send_only_its_own_codes() {
        assert!(allowed(Role::Driver, "DRIVER_ARRIVED"));
        assert!(allowed(Role::Rider, "RIDER_PLEASE_CALL"));
        assert!(!allowed(Role::Rider, "DRIVER_ARRIVED"));
        assert!(!allowed(Role::Driver, "RIDER_PLEASE_CALL"));
    }

    #[test]
    fn unknown_lowercase_and_system_codes_are_refused() {
        assert!(!allowed(Role::Driver, "DRIVER_HONKING"));
        assert!(!allowed(Role::Driver, "driver_arrived"));
        assert!(!allowed(Role::Driver, ""));
        assert!(!allowed(Role::System, "DRIVER_ARRIVED"));
    }

    #[test]
    fn the_spec_table_is_complete() {
        let driver = QUICK_REPLIES.iter().filter(|q| q.1 == Role::Driver);
        let rider = QUICK_REPLIES.iter().filter(|q| q.1 == Role::Rider);
        assert_eq!((driver.count(), rider.count()), (5, 4));
    }

    #[test]
    fn every_code_has_an_english_label() {
        for (code, _, _) in QUICK_REPLIES {
            assert!(english_label(code).is_some_and(|l| !l.is_empty()));
        }
        assert_eq!(english_label("NOPE"), None);
    }

    #[test]
    fn the_fixture_codes_are_allowed_for_their_sender() {
        // Keeps the golden fixtures honest: a quick reply in them must be
        // one the server would accept.
        assert!(allowed(Role::Rider, "RIDER_COMING_OUT"));
        assert!(allowed(Role::Driver, "DRIVER_ARRIVED"));
    }
}
