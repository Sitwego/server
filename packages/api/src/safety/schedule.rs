//! When to page, when to remind, and what must be true before going live.
//!
//! Pure rules over times and histories, so they can be tested without a
//! database, a phone or a clock. `paging` applies them.

use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};

/// The tiers of the on-call rota, in the order they are called.
pub const TIERS: [i16; 3] = [1, 2, 3];

/// After this long unacknowledged, repeat pages slow to
/// [`SLOW_REPAGE_EVERY_S`]. They never stop.
const SLOW_REPAGE_AFTER_S: i64 = 60 * 60;
const SLOW_REPAGE_EVERY_S: i64 = 60 * 60;

/// How recent a tier's answered test page must be to go live.
const TEST_PAGE_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy)]
pub struct PageTimings {
    pub tier2_after_s: i64,
    pub tier3_after_s: i64,
    pub repage_every_s: i64,
}

/// What has happened to one tier in the current paging round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierHistory {
    pub tier: i16,
    /// Seconds since a page last went out to this tier; `None` if none has.
    pub since_paged_s: Option<i64>,
    /// The latest attempt reached nobody: it could not be sent, or no one
    /// picked up.
    pub unreached: bool,
}

/// The tiers to page now, for an incident nobody has acknowledged for
/// `open_for_s` seconds.
///
/// A tier is due by time, or early when the tier before it was tried and
/// nobody was reached: waiting out a timer for a phone that rang unanswered
/// only costs the caller time. A due tier is paged once, then again every
/// `repage_every_s` for as long as the incident stays unacknowledged.
pub fn tiers_to_page(
    open_for_s: i64,
    timings: PageTimings,
    history: &[TierHistory],
) -> Vec<i16> {
    let of = |tier: i16| history.iter().find(|h| h.tier == tier);
    let unreached = |tier: i16| of(tier).is_some_and(|h| h.unreached);
    let repage_after = if open_for_s >= SLOW_REPAGE_AFTER_S {
        timings.repage_every_s.max(SLOW_REPAGE_EVERY_S)
    } else {
        timings.repage_every_s
    };

    TIERS
        .into_iter()
        .filter(|&tier| match tier {
            1 => true,
            2 => open_for_s >= timings.tier2_after_s || unreached(1),
            _ => open_for_s >= timings.tier3_after_s || unreached(2),
        })
        .filter(|&tier| match of(tier).and_then(|h| h.since_paged_s) {
            None => true,
            Some(since) => since >= repage_after,
        })
        .collect()
}

/// Whether an acknowledged incident that no agent has touched for `idle_s`
/// needs bringing back to on-call. Each reminder that goes unheeded doubles
/// the wait before the next, up to eight times.
pub fn stall_reminder_due(
    idle_s: i64,
    reminders: i64,
    since_last_reminder_s: Option<i64>,
    every_s: i64,
) -> bool {
    match since_last_reminder_s {
        None => idle_s >= every_s,
        Some(since) => since >= every_s << reminders.clamp(0, 3),
    }
}

/// Who a stall reminder goes to: tier 1 first, then the backup as well.
pub fn stall_reminder_tiers(reminders: i64) -> &'static [i16] {
    if reminders == 0 { &[1] } else { &[1, 2] }
}

/// One person on the rota, as the go-live check sees them.
#[derive(Debug, Clone, Copy)]
pub struct RotaMember {
    pub tier: i16,
    pub active: bool,
    pub last_test_ok_at: Option<DateTime<FixedOffset>>,
}

/// What stops riders being told that a person has been alerted. Empty means
/// ready.
///
/// `sms_paging` says whether pages go out as SMS, the only channel that
/// carries the dashboard link: a voice page reads the alert out without it.
/// A link to this machine only matters when someone is sent it.
pub fn go_live_problems(
    rota: &[RotaMember],
    admin_url: &str,
    sms_paging: bool,
    is_dev: bool,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for tier in TIERS {
        let mut on_call =
            rota.iter().filter(|m| m.active && m.tier == tier).peekable();
        if on_call.peek().is_none() {
            problems.push(format!("Tier {tier} has nobody on call."));
            continue;
        }
        let tested = on_call.any(|m| {
            m.last_test_ok_at.is_some_and(|at| {
                now.signed_duration_since(at)
                    .to_std()
                    .is_ok_and(|age| age <= TEST_PAGE_MAX_AGE)
            })
        });
        if !tested {
            problems.push(format!(
                "Tier {tier} has no answered test page in the last 7 days."
            ));
        }
    }
    let local =
        ["localhost", "127.0.0.1"].iter().any(|h| admin_url.contains(h));
    if local && sms_paging && !is_dev {
        problems.push(
            "SAFETY_ADMIN_URL points at this machine, so the link in an SMS \
             page would not open."
                .to_string(),
        );
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: PageTimings = PageTimings {
        tier2_after_s: 90,
        tier3_after_s: 180,
        repage_every_s: 300,
    };

    fn reached(tier: i16, since: i64) -> TierHistory {
        TierHistory {
            tier,
            since_paged_s: Some(since),
            unreached: false,
        }
    }

    #[test]
    fn first_pages_follow_the_ladder() {
        assert_eq!(tiers_to_page(0, T, &[]), [1]);
        assert_eq!(tiers_to_page(89, T, &[reached(1, 89)]), [0i16; 0]);
        assert_eq!(tiers_to_page(90, T, &[reached(1, 90)]), [2]);
        assert_eq!(
            tiers_to_page(180, T, &[reached(1, 180), reached(2, 90)]),
            [3]
        );
        // After an outage every due tier goes at once.
        assert_eq!(tiers_to_page(500, T, &[]), [1, 2, 3]);
    }

    #[test]
    fn an_unanswered_tier_brings_the_next_forward() {
        let unanswered = TierHistory {
            unreached: true,
            ..reached(1, 35)
        };
        assert_eq!(tiers_to_page(40, T, &[unanswered]), [2]);
        // It is not a licence to skip the tier in between.
        assert!(!tiers_to_page(40, T, &[unanswered]).contains(&3));

        let t2 = TierHistory {
            unreached: true,
            ..reached(2, 30)
        };
        assert_eq!(tiers_to_page(80, T, &[unanswered, t2]), [3]);
    }

    /// A tier nobody could be paged at (an empty rota, a provider failure)
    /// keeps being tried, and the next tier does not wait for it.
    #[test]
    fn a_tier_that_could_not_be_paged_is_retried_and_passed() {
        let failed = TierHistory {
            tier: 1,
            since_paged_s: None,
            unreached: true,
        };
        assert_eq!(tiers_to_page(15, T, &[failed]), [1, 2]);
    }

    #[test]
    fn unacknowledged_incidents_are_paged_again_and_never_go_quiet() {
        let all =
            |since| [reached(1, since), reached(2, since), reached(3, since)];
        assert!(tiers_to_page(479, T, &all(299)).is_empty());
        assert_eq!(tiers_to_page(480, T, &all(300)), [1, 2, 3]);
        // Slower after an hour, but still going a day later.
        assert!(tiers_to_page(4000, T, &all(3599)).is_empty());
        assert_eq!(tiers_to_page(4000, T, &all(3600)), [1, 2, 3]);
        assert_eq!(tiers_to_page(86_400, T, &all(3600)), [1, 2, 3]);
    }

    #[test]
    fn stall_reminders_back_off_but_continue() {
        assert!(!stall_reminder_due(599, 0, None, 600));
        assert!(stall_reminder_due(600, 0, None, 600));
        assert!(!stall_reminder_due(1700, 1, Some(1199), 600));
        assert!(stall_reminder_due(1800, 1, Some(1200), 600));
        assert!(stall_reminder_due(99_999, 50, Some(4800), 600));
        assert_eq!(stall_reminder_tiers(0), [1]);
        assert_eq!(stall_reminder_tiers(1), [1, 2]);
    }

    fn member(tier: i16, tested_days_ago: Option<i64>) -> RotaMember {
        RotaMember {
            tier,
            active: true,
            last_test_ok_at: tested_days_ago.map(|d| {
                (Utc::now() - chrono::Duration::days(d)).fixed_offset()
            }),
        }
    }

    #[test]
    fn going_live_needs_every_tier_staffed_and_tested() {
        let url = "https://admin.sitwego.com";
        let ready: Vec<_> = TIERS.iter().map(|&t| member(t, Some(1))).collect();
        assert!(
            go_live_problems(&ready, url, true, false, Utc::now()).is_empty()
        );

        let empty = go_live_problems(&[], url, true, false, Utc::now());
        assert_eq!(empty.len(), 3);
        assert!(empty[0].contains("Tier 1 has nobody"));

        let stale = [member(1, Some(8)), member(2, None), member(3, Some(1))];
        let problems = go_live_problems(&stale, url, true, false, Utc::now());
        assert_eq!(problems.len(), 2);

        // Someone taken off the rota does not count.
        let mut off = ready.clone();
        off[2].active = false;
        assert_eq!(
            go_live_problems(&off, url, true, false, Utc::now()).len(),
            1
        );

        // One tested person is enough for a tier.
        let mut two = ready.clone();
        two.push(member(1, None));
        assert!(
            go_live_problems(&two, url, true, false, Utc::now()).is_empty()
        );
    }

    #[test]
    fn a_local_dashboard_link_blocks_only_outside_dev() {
        let ready: Vec<_> = TIERS.iter().map(|&t| member(t, Some(1))).collect();
        let url = "http://localhost:3000";
        assert!(
            go_live_problems(&ready, url, true, true, Utc::now()).is_empty()
        );
        let problems = go_live_problems(&ready, url, true, false, Utc::now());
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("SAFETY_ADMIN_URL"));
    }

    #[test]
    fn a_local_dashboard_link_is_fine_when_no_page_carries_it() {
        // Voice-only paging reads the alert out; the link is never sent.
        let ready: Vec<_> = TIERS.iter().map(|&t| member(t, Some(1))).collect();
        for url in ["http://localhost:3000", "http://127.0.0.1:3000"] {
            assert!(
                go_live_problems(&ready, url, false, false, Utc::now())
                    .is_empty()
            );
        }
        // The rota still has to be ready.
        assert_eq!(
            go_live_problems(
                &[],
                "http://localhost:3000",
                false,
                false,
                Utc::now()
            )
            .len(),
            3
        );
    }
}
