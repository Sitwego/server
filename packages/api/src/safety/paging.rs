//! Paging on-call by phone call and SMS, and the escalation ladder.
//!
//! One code path serves both the immediate page (spawned right after an alert
//! opens an incident) and the 15-second escalator sweep, so a crash between
//! committing the incident and sending the page is repaired by the next sweep
//! rather than lost. The rules for every step:
//!
//! * **Write before sending.** The incident is committed before any page goes
//!   out, so the dashboard shows it even if the provider is down.
//! * **Re-read before acting.** The sweep loads the current `open` incidents;
//!   one acknowledged in the meantime is simply not in the list.
//! * **Paged until acknowledged.** A page is a `paged` event keyed by
//!   `(tier, round)`. `schedule::tiers_to_page` repeats it for as long as
//!   nobody acknowledges, and brings the next tier forward when a tier's
//!   calls go unanswered. A short Redis lock stops two API instances (or the immediate page and a
//!   sweep) from sending the same page twice while it is in flight.
//! * **Every channel, every person.** Each page is tried on every configured
//!   channel (`SAFETY_PAGE_CHANNELS`, default `call,sms`) for each person, and
//!   the page counts as sent if any of them got through. Sent is not
//!   answered: the sweep reads each call back (`page_answered` /
//!   `page_unanswered`). One channel being
//!   down (Twilio SMS has no route to Kenya on our account) never stops the
//!   other.
//! * **Failures are loud.** A page nobody received is logged at `error` and
//!   written as a `page_failed` event (shown in red on the incident page). The
//!   lock then expires and the next sweep retries, about once a minute.

use std::sync::Arc;

use chrono::Utc;
use serde::Serialize;
use sms_api::{
    AfricasTalkingClient, SmsMessage, SmsReceipt, SmsSender, TwilioClient,
};
use tracing::{error, info, warn};
use utils::gen_strings::ulid_string;

use crate::APIContext;
use crate::config::config::SafetySmsProvider;
use crate::queries::safety::{
    EscalationCandidate, OncallRow, SafetyConfigRow, SafetyQueries, Timeline,
    UncheckedPage,
};
use crate::queries::safety_cases;
use crate::safety::cases::{self, CaseKind};
use crate::safety::schedule::{
    PageTimings, go_live_problems, stall_reminder_due, stall_reminder_tiers,
    tiers_to_page,
};
use crate::safety::voice::{CallOutcome, DEFAULT_API_BASE, TwilioVoice};
use crate::safety::{
    IncidentSnapshot, PageChannel, page_channels, page_message, page_speech,
    rider_safe_message, rider_safe_speech, stalled_message, stalled_speech,
    test_speech,
};

/// How long an in-flight page holds its lock. Also the retry interval after
/// a failed page, since the lock is left to expire rather than released.
const PAGE_LOCK_SECS: i64 = 60;

/// A call still not settled after this long is treated as unanswered.
const CALL_OUTCOME_DEADLINE_S: i64 = 5 * 60;

/// How far back the sweep looks for calls to check. Past the deadline by a
/// margin, so an outage does not leave a page's outcome unrecorded.
const CALL_OUTCOME_WINDOW_S: i64 = 30 * 60;

/// What a page says, written once for each channel.
pub struct PageContent {
    pub sms: String,
    /// Read with a pause between parts; the whole set plays three times.
    pub speech: Vec<String>,
}

/// One channel's attempt at one person.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelResult {
    pub channel: PageChannel,
    pub ok: bool,
    /// The provider's status on success, its reason on failure.
    pub detail: String,
    /// Twilio call / message SID, when there is one.
    pub id: Option<String>,
}

/// Everything tried for one person on the rota.
#[derive(Debug, Clone, Serialize)]
pub struct RecipientResult {
    pub oncall_id: i32,
    pub name: String,
    pub phone: String,
    /// At least one channel reached them.
    pub delivered: bool,
    pub channels: Vec<ChannelResult>,
}

/// The thing being paged about, on whichever timeline it lives.
struct Subject<'a> {
    timeline: Timeline,
    id: &'a str,
    round: i32,
    open_for_s: i64,
}

async fn load_config(ctx: &APIContext) -> SafetyConfigRow {
    match ctx.db.safety_config().await {
        Ok(config) => config,
        Err(err) => {
            // Page anyway, with the default timings: a missing config row
            // must not silence an emergency.
            error!(tag = "safety", error = ?err, "No safety config; using defaults");
            default_config()
        }
    }
}

/// Pages whatever is due for unacknowledged rider incidents: all of them (the
/// sweep), or just one (right after it opened). Never returns an error: every
/// failure is logged and recorded, and retried by the next sweep.
pub async fn escalate(ctx: &Arc<APIContext>, incident_id: Option<&str>) {
    let config = load_config(ctx).await;
    let candidates = match ctx.db.escalation_candidates(incident_id).await {
        Ok(c) => c,
        Err(err) => {
            error!(tag = "safety", error = ?err, "CRITICAL: cannot load open incidents to page");
            return;
        }
    };
    for incident in &candidates {
        escalate_incident(ctx, incident, &config).await;
    }
}

async fn escalate_incident(
    ctx: &Arc<APIContext>,
    incident: &EscalationCandidate,
    config: &SafetyConfigRow,
) {
    let snapshot: IncidentSnapshot =
        serde_json::from_value(incident.snapshot.clone()).unwrap_or_default();
    let subject = Subject {
        timeline: Timeline::RiderIncident,
        id: &incident.id,
        round: incident.reopen_count,
        open_for_s: incident.open_for_s,
    };
    page_due(ctx, &subject, config, |tier| PageContent {
        sms: page_message(
            &incident.id,
            tier,
            &snapshot,
            incident.rider_says_safe,
            &ctx.config.safety_admin_url,
        ),
        speech: page_speech(
            tier,
            &snapshot,
            incident.rider_says_safe,
            incident.open_for_s,
            next_tier_in(tier, incident.open_for_s, config),
        ),
    })
    .await;
}

/// Pages whatever is due for unacknowledged urgent driver cases, as
/// [`escalate`] does for riders.
pub async fn escalate_cases(ctx: &Arc<APIContext>, case_id: Option<&str>) {
    let config = load_config(ctx).await;
    let staffed = config.staffed_at(Utc::now());
    let urgent = match safety_cases::urgent_unacknowledged(&ctx.db, case_id)
        .await
    {
        Ok(urgent) => urgent,
        Err(err) => {
            error!(tag = "safety", error = ?err, "CRITICAL: cannot load urgent driver cases to page");
            return;
        }
    };
    for case in &urgent {
        if !cases::should_page(
            case.waited_s,
            config.delayed_sos_page_max_s.into(),
            staffed,
            config.page_out_of_hours,
        ) {
            continue;
        }
        let kind = case.kind.parse().unwrap_or(CaseKind::Sos);
        let subject = Subject {
            timeline: Timeline::DriverCase,
            id: &case.id,
            round: case.reopen_count,
            open_for_s: case.open_for_s,
        };
        let paged = page_due(ctx, &subject, &config, |tier| PageContent {
            sms: cases::case_page_message(
                &case.id,
                tier,
                kind,
                case.waited_s,
                case.driver_says_safe,
                &ctx.config.safety_admin_url,
            ),
            speech: cases::case_page_speech(
                &case.reference,
                tier,
                kind,
                case.waited_s,
                case.driver_says_safe,
                case.open_for_s,
            ),
        })
        .await;
        // Going past tier 1 is an escalation, and is recorded as one.
        let level = paged.into_iter().max().unwrap_or(1) - 1;
        if level > case.escalation_level {
            auto_escalate(ctx, &case.id, level).await;
        }
    }
}

async fn auto_escalate(ctx: &APIContext, case_id: &str, level: i16) -> bool {
    match safety_cases::escalate_to(
        &ctx.db,
        case_id,
        level,
        "not acknowledged in time",
    )
    .await
    {
        Ok(moved) => moved,
        Err(err) => {
            error!(tag = "safety", case_id, error = ?err, "Cannot record an escalation");
            false
        }
    }
}

/// Escalates non-urgent cases nobody acknowledged in time, and tells tier 1.
/// Waits for staffed hours: nobody is woken for these.
pub async fn escalate_overdue_cases(ctx: &Arc<APIContext>) {
    let config = load_config(ctx).await;
    if config.staffed_at(Utc::now()) == Some(false) {
        return;
    }
    let overdue = match safety_cases::overdue(
        &ctx.db,
        config.high_ack_after_s.into(),
        config.standard_ack_after_s.into(),
    )
    .await
    {
        Ok(overdue) => overdue,
        Err(err) => {
            error!(tag = "safety", error = ?err, "Cannot load overdue driver cases");
            return;
        }
    };
    for case in &overdue {
        // Moving the level first makes this happen once.
        if auto_escalate(ctx, &case.id, 1).await {
            notify_escalated(ctx, &case.id, &case.reference, 1).await;
        }
    }
}

/// Tells one tier that a case has been escalated to it.
pub async fn notify_escalated(
    ctx: &Arc<APIContext>,
    case_id: &str,
    reference: &str,
    tier: i16,
) {
    let content = PageContent {
        sms: cases::case_escalated_message(
            case_id,
            &ctx.config.safety_admin_url,
        ),
        speech: cases::case_escalated_speech(reference),
    };
    let people = match ctx.db.oncall(Some(tier), true).await {
        Ok(people) => people,
        Err(err) => {
            error!(tag = "safety", case_id, tier, error = ?err, "Cannot load on-call");
            Vec::new()
        }
    };
    let results = deliver(ctx, &people, &content).await;
    let delivered = results.iter().any(|r| r.delivered);
    let reason = if people.is_empty() {
        "no_active_oncall".to_string()
    } else {
        failure_summary(&results)
    };
    if !delivered {
        error!(
            tag = "safety",
            case_id,
            tier,
            reason,
            "Failed to tell on-call about an escalated case"
        );
    }
    let kind = if delivered {
        "escalation_notified"
    } else {
        "escalation_notify_failed"
    };
    let data = serde_json::json!({
        "tier": tier,
        "recipients": results,
        "reason": (!delivered).then_some(reason),
    });
    if let Err(err) = ctx
        .db
        .insert_system_event(Timeline::DriverCase, case_id, kind, data)
        .await
    {
        error!(tag = "safety", case_id, error = ?err, "Failed to record an escalation notice");
    }
}

/// Pages every due tier; returns those that were.
async fn page_due(
    ctx: &Arc<APIContext>,
    subject: &Subject<'_>,
    config: &SafetyConfigRow,
    content: impl Fn(i16) -> PageContent,
) -> Vec<i16> {
    let history = match ctx
        .db
        .tier_history(subject.timeline, subject.id, subject.round)
        .await
    {
        Ok(history) => history,
        Err(err) => {
            // Better a duplicate page than a missed one.
            error!(tag = "safety", incident_id = subject.id, error = ?err,
                "Cannot read paging history; paging every due tier");
            Vec::new()
        }
    };
    let timings = PageTimings {
        tier2_after_s: config.escalate_tier2_after_s.into(),
        tier3_after_s: config.escalate_tier3_after_s.into(),
        repage_every_s: config.repage_every_s.into(),
    };
    let mut paged = Vec::new();
    for tier in tiers_to_page(subject.open_for_s, timings, &history) {
        if page_tier(ctx, subject, tier, &content(tier)).await {
            paged.push(tier);
        }
    }
    paged
}

/// Reads back the calls of recent pages and test pages: did a person answer?
pub async fn check_answers(ctx: &Arc<APIContext>) {
    for timeline in Timeline::ALL {
        match ctx.db.unchecked_pages(timeline, CALL_OUTCOME_WINDOW_S).await {
            Ok(pages) => {
                futures::future::join_all(
                    pages.iter().map(|page| check_page(ctx, timeline, page)),
                )
                .await;
            }
            Err(err) => {
                error!(tag = "safety", error = ?err, "Cannot load pages to check");
            }
        }
    }

    let tests = match ctx.db.unchecked_tests().await {
        Ok(tests) => tests,
        Err(err) => {
            error!(tag = "safety", error = ?err, "Cannot load test pages to check");
            return;
        }
    };
    for test in tests {
        let (ok, result) = match call_outcome(ctx, &test.call_id).await {
            Ok(CallOutcome::Answered) => (true, "answered".to_string()),
            Ok(CallOutcome::Unanswered(why)) => (false, why),
            Ok(CallOutcome::Pending) | Err(_)
                if test.age_s < CALL_OUTCOME_DEADLINE_S =>
            {
                continue;
            }
            Ok(CallOutcome::Pending) => (false, "no answer seen".to_string()),
            Err(reason) => (false, reason),
        };
        if let Err(err) = ctx
            .db
            .record_test_outcome(test.oncall_id, &test.call_id, ok, &result)
            .await
        {
            error!(tag = "safety", oncall_id = test.oncall_id, error = ?err,
                "Cannot record a test page outcome");
        }
    }
}

/// A recipient of a past page and their call, read back off the timeline.
fn page_calls(data: &serde_json::Value) -> Vec<(String, String)> {
    let recipients = data["recipients"].as_array();
    recipients
        .into_iter()
        .flatten()
        .flat_map(|r| {
            let name = r["name"].as_str().unwrap_or("?").to_string();
            r["channels"].as_array().into_iter().flatten().filter_map(
                move |c| {
                    (c["channel"] == "call" && c["ok"] == true)
                        .then(|| c["id"].as_str())
                        .flatten()
                        .map(|id| (name.clone(), id.to_string()))
                },
            )
        })
        .collect()
}

async fn check_page(
    ctx: &Arc<APIContext>,
    timeline: Timeline,
    page: &UncheckedPage,
) {
    let calls = page_calls(&page.data);
    if calls.is_empty() {
        return; // SMS only: there is nothing to have answered.
    }
    let mut answered_by = Vec::new();
    let mut unanswered = Vec::new();
    let mut pending = false;
    for (name, call_id) in &calls {
        match call_outcome(ctx, call_id).await {
            Ok(CallOutcome::Answered) => answered_by.push(name.clone()),
            Ok(CallOutcome::Unanswered(why)) => {
                unanswered.push(format!("{name}: {why}"));
            }
            Ok(CallOutcome::Pending) => pending = true,
            Err(reason) => {
                warn!(tag = "safety", incident_id = %page.incident_id, reason,
                    "Cannot read a page call back; will retry");
                pending = true;
            }
        }
    }
    let answered = !answered_by.is_empty();
    if !answered && pending && page.age_s < CALL_OUTCOME_DEADLINE_S {
        return;
    }
    let data = serde_json::json!({
        "page_event_id": page.event_id,
        "tier": page.data["tier"],
        "round": page.data["round"],
        "answered_by": answered_by,
        "unanswered": unanswered,
    });
    match ctx.db.record_page_outcome(timeline, page, answered, data).await {
        Ok(true) if !answered => {
            warn!(tag = "safety", incident_id = %page.incident_id,
                tier = %page.data["tier"],
                "Nobody answered a safety page; moving to the next tier");
        }
        Ok(_) => {}
        Err(err) => {
            error!(tag = "safety", incident_id = %page.incident_id, error = ?err,
                "Cannot record whether a page was answered");
        }
    }
}

/// Reminds on-call about acknowledged incidents, and urgent driver cases,
/// that nobody is working.
pub async fn remind_stalled(ctx: &Arc<APIContext>) {
    let config = load_config(ctx).await;
    let every_s = i64::from(config.stall_reminder_after_s);
    let admin_url = &ctx.config.safety_admin_url;
    match ctx.db.stalled_incidents(every_s).await {
        Ok(stalled) => {
            for i in &stalled {
                if !stall_reminder_due(
                    i.idle_s,
                    i.reminders,
                    i.since_last_reminder_s,
                    every_s,
                ) {
                    continue;
                }
                let snapshot: IncidentSnapshot =
                    serde_json::from_value(i.snapshot.clone())
                        .unwrap_or_default();
                let who = i.assigned_name.as_deref();
                let content = PageContent {
                    sms: stalled_message(&i.id, i.idle_s, who, admin_url),
                    speech: stalled_speech(&snapshot, i.idle_s, who),
                };
                let reminder = Reminder {
                    timeline: Timeline::RiderIncident,
                    id: &i.id,
                    round: i.reopen_count,
                    idle_s: i.idle_s,
                    earlier: i.reminders,
                };
                remind(ctx, reminder, &content).await;
            }
        }
        Err(err) => {
            error!(tag = "safety", error = ?err, "Cannot load stalled incidents");
        }
    }
    match safety_cases::stalled(&ctx.db, every_s).await {
        Ok(stalled) => {
            for c in &stalled {
                if !stall_reminder_due(
                    c.idle_s,
                    c.reminders,
                    c.since_last_reminder_s,
                    every_s,
                ) {
                    continue;
                }
                let content = PageContent {
                    sms: cases::case_stalled_message(
                        &c.id, c.idle_s, admin_url,
                    ),
                    speech: cases::case_stalled_speech(&c.reference, c.idle_s),
                };
                let reminder = Reminder {
                    timeline: Timeline::DriverCase,
                    id: &c.id,
                    round: c.reopen_count,
                    idle_s: c.idle_s,
                    earlier: c.reminders,
                };
                remind(ctx, reminder, &content).await;
            }
        }
        Err(err) => {
            error!(tag = "safety", error = ?err, "Cannot load stalled driver cases");
        }
    }
}

struct Reminder<'a> {
    timeline: Timeline,
    id: &'a str,
    round: i32,
    idle_s: i64,
    /// Reminders already sent since an agent last did something.
    earlier: i64,
}

async fn remind(
    ctx: &Arc<APIContext>,
    reminder: Reminder<'_>,
    content: &PageContent,
) {
    let id = reminder.id;
    let lock_key = format!("safety:stall:{id}");
    if let Ok(false) =
        ctx.redis.acquire_lock(&lock_key, &ulid_string(), PAGE_LOCK_SECS).await
    {
        return;
    }
    let tiers = stall_reminder_tiers(reminder.earlier);
    let mut people = Vec::new();
    for &tier in tiers {
        match ctx.db.oncall(Some(tier), true).await {
            Ok(rows) => people.extend(rows),
            Err(err) => {
                error!(tag = "safety", incident_id = id, tier, error = ?err,
                    "Cannot load on-call for a stall reminder");
            }
        }
    }
    let results = deliver(ctx, &people, content).await;
    let delivered = results.iter().any(|r| r.delivered);
    if !delivered {
        error!(tag = "safety", incident_id = id,
            reason = %failure_summary(&results),
            "Failed to remind on-call of a stalled incident; retrying");
    }
    let kind = if delivered {
        "stall_reminder"
    } else {
        "stall_reminder_failed"
    };
    let data = serde_json::json!({
        "round": reminder.round,
        "idle_s": reminder.idle_s,
        "tiers": tiers,
        "recipients": results,
        "reason": (!delivered).then(|| failure_summary(&results)),
    });
    if let Err(err) =
        ctx.db.insert_system_event(reminder.timeline, id, kind, data).await
    {
        error!(tag = "safety", incident_id = id, error = ?err,
            "Failed to record a stall reminder");
    }
}

/// What stops Send SOS being offered to drivers.
pub async fn driver_sos_readiness(
    ctx: &APIContext,
    owner: Option<&str>,
    hours: Option<&cases::StaffedHours>,
) -> Result<Vec<String>, redis_store::r_types::AppError> {
    let mut problems = cases::driver_sos_problems(owner, hours);
    problems.extend(readiness(ctx).await?);
    Ok(problems)
}

/// What stops the go-live switch. Empty when it may be turned on.
pub async fn readiness(
    ctx: &APIContext,
) -> Result<Vec<String>, redis_store::r_types::AppError> {
    let rota: Vec<_> = ctx
        .db
        .oncall(None, false)
        .await?
        .iter()
        .map(OncallRow::rota_member)
        .collect();
    let sms_paging = page_channels(&ctx.config.safety_page_channels)
        .contains(&PageChannel::Sms);
    Ok(go_live_problems(
        &rota,
        &ctx.config.safety_admin_url,
        sms_paging,
        ctx.config.is_dev(),
        Utc::now(),
    ))
}

/// Pages one tier; whether a page went out.
async fn page_tier(
    ctx: &Arc<APIContext>,
    subject: &Subject<'_>,
    tier: i16,
    content: &PageContent,
) -> bool {
    let round = subject.round;
    let lock_key = format!("safety:page:{}:{round}:{tier}", subject.id);
    match ctx
        .redis
        .acquire_lock(&lock_key, &ulid_string(), PAGE_LOCK_SECS)
        .await
    {
        Ok(true) => {}
        Ok(false) => return false, // in flight elsewhere, or failed < a minute ago
        Err(err) => {
            // Fail open: a double page is acceptable, a missed one is not.
            warn!(tag = "safety", incident_id = subject.id, error = ?err,
                "Page lock unavailable; paging without it");
        }
    }

    let oncall = match ctx.db.oncall(Some(tier), true).await {
        Ok(oncall) => oncall,
        Err(err) => {
            record_failure(ctx, subject, tier, &format!("db: {err}"), &[])
                .await;
            return false;
        }
    };
    if oncall.is_empty() {
        record_failure(ctx, subject, tier, "no_active_oncall", &[]).await;
        return false;
    }

    let results = deliver(ctx, &oncall, content).await;
    if !results.iter().any(|r| r.delivered) {
        let reason = failure_summary(&results);
        record_failure(ctx, subject, tier, &reason, &results).await;
        return false;
    }
    info!(
        tag = "safety",
        incident_id = subject.id,
        tier,
        round,
        "Paged on-call"
    );
    let data = serde_json::json!({
        "tier": tier,
        "round": round,
        "recipients": results,
    });
    if let Err(err) = ctx
        .db
        .insert_system_event(subject.timeline, subject.id, "paged", data)
        .await
    {
        // The page went out but isn't recorded, so the next sweep
        // will page this tier again. Noisy, never silent.
        error!(tag = "safety", incident_id = subject.id, tier, error = ?err,
            "Paged but failed to record it; tier will be re-paged");
    }
    true
}

/// Seconds until the tier after `tier` is paged, or `None` after the last.
fn next_tier_in(
    tier: i16,
    open_for_s: i64,
    config: &SafetyConfigRow,
) -> Option<i64> {
    let at = match tier {
        1 => i64::from(config.escalate_tier2_after_s),
        2 => i64::from(config.escalate_tier3_after_s),
        _ => return None,
    };
    Some((at - open_for_s).max(0))
}

/// "call: Twilio 13227 ...; sms: Twilio 21612 ..." for the timeline line.
fn failure_summary(results: &[RecipientResult]) -> String {
    let mut reasons: Vec<String> = results
        .iter()
        .flat_map(|r| &r.channels)
        .map(|c| format!("{}: {}", c.channel.as_str(), c.detail))
        .collect();
    reasons.dedup();
    if reasons.is_empty() {
        "no_page_channels".into()
    } else {
        reasons.join("; ")
    }
}

async fn record_failure(
    ctx: &Arc<APIContext>,
    subject: &Subject<'_>,
    tier: i16,
    reason: &str,
    recipients: &[RecipientResult],
) {
    error!(
        tag = "safety",
        incident_id = subject.id,
        tier,
        round = subject.round,
        reason,
        "CRITICAL: failed to page on-call for a safety incident; retrying"
    );
    let data = serde_json::json!({
        "tier": tier,
        "round": subject.round,
        "reason": reason,
        "recipients": recipients,
    });
    if let Err(err) = ctx
        .db
        .insert_system_event(subject.timeline, subject.id, "page_failed", data)
        .await
    {
        error!(tag = "safety", incident_id = subject.id, error = ?err, "Failed to record page failure");
    }
}

/// Tries every configured channel for every person. Staff phone numbers in
/// the result are fine on the timeline: it is the rota's own data, behind the
/// admin login.
pub async fn deliver(
    ctx: &Arc<APIContext>,
    people: &[OncallRow],
    content: &PageContent,
) -> Vec<RecipientResult> {
    let channels = page_channels(&ctx.config.safety_page_channels);
    let mut results: Vec<RecipientResult> = people
        .iter()
        .map(|p| RecipientResult {
            oncall_id: p.id,
            name: p.name.clone(),
            phone: p.phone.clone(),
            delivered: false,
            channels: Vec::new(),
        })
        .collect();

    for channel in channels {
        match channel {
            // Calls first: they are what wakes someone up.
            PageChannel::Call => {
                for (person, result) in people.iter().zip(results.iter_mut()) {
                    let attempt =
                        place_call(ctx, &person.phone, &content.speech).await;
                    if let Err(reason) = &attempt {
                        warn!(
                            tag = "safety",
                            oncall_id = person.id,
                            reason,
                            "Page call failed"
                        );
                    }
                    result.channels.push(ChannelResult {
                        channel,
                        ok: attempt.is_ok(),
                        detail: attempt
                            .as_ref()
                            .map(|_| "call placed".to_string())
                            .unwrap_or_else(|r| r.clone()),
                        id: attempt.ok(),
                    });
                }
            }
            PageChannel::Sms => {
                match send_sms(ctx, people, content.sms.clone()).await {
                    Ok(receipts) => {
                        for result in results.iter_mut() {
                            let receipt =
                                receipts.iter().find(|r| r.to == result.phone);
                            result.channels.push(ChannelResult {
                                channel,
                                ok: receipt.is_some_and(|r| r.success),
                                detail: receipt
                                    .map(|r| r.status.clone())
                                    .unwrap_or_else(|| "no receipt".into()),
                                id: receipt.and_then(|r| r.message_id.clone()),
                            });
                        }
                    }
                    Err(reason) => {
                        for result in results.iter_mut() {
                            result.channels.push(ChannelResult {
                                channel,
                                ok: false,
                                detail: reason.clone(),
                                id: None,
                            });
                        }
                    }
                }
            }
        }
    }

    for result in &mut results {
        result.delivered = result.channels.iter().any(|c| c.ok);
    }
    results
}

fn twilio_credentials(ctx: &APIContext) -> Result<(&str, &str), String> {
    let c = &ctx.config;
    if c.twilio_account_sid.is_empty() || c.twilio_auth_token.is_empty() {
        return Err(
            "not_configured (TWILIO_ACCOUNT_SID / TWILIO_AUTH_TOKEN)".into()
        );
    }
    Ok((&c.twilio_account_sid, &c.twilio_auth_token))
}

/// Escapes text for a TwiML element body.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// How many times a page call reads its message.
const CALL_REPEATS: usize = 3;

/// The TwiML for a page call: a short pause (people say "hello" first), then
/// the parts with a one-second pause between each, the whole set three
/// times. Inline, so Twilio needs no webhook into us.
pub fn call_twiml(parts: &[String]) -> String {
    let once = parts
        .iter()
        .map(|p| format!(r#"<Say voice="Polly.Amy">{}</Say>"#, xml_escape(p)))
        .collect::<Vec<_>>()
        .join(r#"<Pause length="1"/>"#);
    let body = vec![once; CALL_REPEATS].join(r#"<Pause length="2"/>"#);
    format!(r#"<Response><Pause length="1"/>{body}</Response>"#)
}

/// Rings `to` from `TWILIO_FROM_NUMBER` and reads `speech`. Returns the call
/// SID: Twilio accepted the call. Whether anyone answered is read back later
/// (`check_answers`).
async fn place_call(
    ctx: &Arc<APIContext>,
    to: &str,
    speech: &[String],
) -> Result<String, String> {
    let (sid, token) = twilio_credentials(ctx)?;
    let from = ctx
        .config
        .twilio_from_number
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("not_configured (TWILIO_FROM_NUMBER)")?;
    voice(ctx, sid, token).place(from, to, &call_twiml(speech)).await
}

fn voice<'a>(
    ctx: &'a APIContext,
    account_sid: &'a str,
    auth_token: &'a str,
) -> TwilioVoice<'a> {
    TwilioVoice {
        base: ctx
            .config
            .safety_twilio_api_base
            .as_deref()
            // Never in production: a page must reach a phone.
            .filter(|_| ctx.config.allows_simulators())
            .unwrap_or(DEFAULT_API_BASE),
        account_sid,
        auth_token,
    }
}

async fn call_outcome(
    ctx: &APIContext,
    call_id: &str,
) -> Result<CallOutcome, String> {
    let (sid, token) = twilio_credentials(ctx)?;
    voice(ctx, sid, token).outcome(call_id).await
}

/// Sends one SMS to every given on-call person through the configured
/// provider (`SAFETY_SMS_PROVIDER`, Twilio by default). `Err` carries a
/// reason fit for the timeline; a per-recipient failure is a receipt with
/// `success: false` instead, so one bad number never stops the others.
pub async fn send_sms(
    ctx: &Arc<APIContext>,
    to: &[OncallRow],
    message: String,
) -> Result<Vec<SmsReceipt>, String> {
    match ctx.config.safety_sms_provider {
        SafetySmsProvider::Twilio => send_twilio(ctx, to, message).await,
        SafetySmsProvider::AfricasTalking => {
            send_africas_talking(ctx, to, message).await
        }
    }
}

async fn send_twilio(
    ctx: &Arc<APIContext>,
    to: &[OncallRow],
    message: String,
) -> Result<Vec<SmsReceipt>, String> {
    let (sid, token) = twilio_credentials(ctx)?;
    let config = &ctx.config;
    let from = config
        .safety_sms_sender_id
        .clone()
        .or_else(|| config.twilio_from_number.clone())
        .filter(|s| !s.is_empty())
        .ok_or("not_configured (TWILIO_FROM_NUMBER)")?;
    let client = TwilioClient::new(sid, token, from);
    // One request per person: Twilio's client stops at the first failure,
    // and a mistyped number must not keep the rest of the rota from a page.
    let mut receipts = Vec::with_capacity(to.len());
    for person in to {
        let sent = client
            .send(SmsMessage {
                to: vec![person.phone.clone()],
                message: message.clone(),
                from: None,
            })
            .await;
        match sent {
            Ok(r) => receipts.extend(r),
            Err(err) => {
                warn!(tag = "safety", oncall_id = person.id, error = %err,
                    "Twilio rejected a page SMS");
                receipts.push(SmsReceipt {
                    to: person.phone.clone(),
                    message_id: None,
                    status: err.to_string(),
                    cost: None,
                    success: false,
                });
            }
        }
    }
    Ok(receipts)
}

async fn send_africas_talking(
    ctx: &Arc<APIContext>,
    to: &[OncallRow],
    message: String,
) -> Result<Vec<SmsReceipt>, String> {
    let (Some(username), Some(key)) = (
        ctx.config.at_username.as_deref().filter(|s| !s.is_empty()),
        ctx.config.at_api_key.as_deref().filter(|s| !s.is_empty()),
    ) else {
        return Err("not_configured (AT_USERNAME / AT_API_KEY)".into());
    };
    let client = AfricasTalkingClient::new(username, key);
    client
        .send(SmsMessage {
            to: to.iter().map(|p| p.phone.clone()).collect(),
            message,
            from: ctx
                .config
                .safety_sms_sender_id
                .clone()
                .filter(|s| !s.is_empty()),
        })
        .await
        .map_err(|err| format!("provider: {err}"))
}

/// Tells tier 1 that the rider marked themselves safe, if anyone was paged in
/// the current round (otherwise there is nobody to stand down).
pub async fn notify_rider_safe(
    ctx: &Arc<APIContext>,
    incident_id: &str,
    round: i32,
) {
    match ctx.db.paged_tiers(incident_id, round).await {
        Ok(tiers) if tiers.is_empty() => return,
        Ok(_) => {}
        Err(err) => {
            warn!(tag = "safety", incident_id, error = ?err,
                "Cannot read paging history; notifying tier 1 anyway");
        }
    }
    let oncall = match ctx.db.oncall(Some(1), true).await {
        Ok(oncall) if !oncall.is_empty() => oncall,
        Ok(_) => return,
        Err(err) => {
            error!(tag = "safety", incident_id, error = ?err, "Cannot load tier 1 on-call");
            return;
        }
    };
    // The call names the car, so it needs the incident's snapshot.
    let snapshot: IncidentSnapshot = match ctx.db.incident(incident_id).await {
        Ok(Some(row)) => row.snapshot(),
        _ => IncidentSnapshot::default(),
    };
    let content = PageContent {
        sms: rider_safe_message(incident_id, &ctx.config.safety_admin_url),
        speech: rider_safe_speech(&snapshot),
    };
    let results = deliver(ctx, &oncall, &content).await;
    let delivered = results.iter().any(|r| r.delivered);
    if !delivered {
        error!(
            tag = "safety",
            incident_id,
            reason = %failure_summary(&results),
            "Failed to send rider-safe notice"
        );
    }
    let kind = if delivered {
        "notified_safe"
    } else {
        "notify_safe_failed"
    };
    let data = serde_json::json!({
        "round": round,
        "recipients": results,
        "reason": (!delivered).then(|| failure_summary(&results)),
    });
    if let Err(err) =
        ctx.db.insert_event(incident_id, "system", None, kind, data).await
    {
        error!(tag = "safety", incident_id, error = ?err, "Failed to record rider-safe notice");
    }
}

/// A test page to one person on the rota, on every channel: the go-live
/// check and weekly drill.
pub async fn send_test_page(
    ctx: &Arc<APIContext>,
    person: &OncallRow,
    actor: &str,
) -> RecipientResult {
    let content = PageContent {
        sms: format!(
            "SITWEGO SAFETY TEST page for {} (tier {}). No action needed. Sent by an admin from {}.",
            person.name,
            person.tier,
            ctx.config.safety_admin_url.trim_end_matches('/'),
        ),
        speech: test_speech(&person.name, person.tier),
    };
    let result = deliver(ctx, std::slice::from_ref(person), &content)
        .await
        .into_iter()
        .next()
        .unwrap_or(RecipientResult {
            oncall_id: person.id,
            name: person.name.clone(),
            phone: person.phone.clone(),
            delivered: false,
            channels: Vec::new(),
        });
    info!(
        tag = "safety",
        actor,
        oncall_id = person.id,
        delivered = result.delivered,
        "Test page sent"
    );
    record_test(ctx, &result).await;
    result
}

/// Remembers a test page for the go-live check. A call counts once it is
/// answered; with SMS only, being accepted is all there is to know.
async fn record_test(ctx: &Arc<APIContext>, result: &RecipientResult) {
    let call = result.channels.iter().find(|c| c.channel == PageChannel::Call);
    let sms = result.channels.iter().find(|c| c.channel == PageChannel::Sms);
    let (call_id, ok, text) = match (call, sms) {
        (Some(c), _) if c.ok => (c.id.as_deref(), false, "calling"),
        (Some(c), _) => (None, false, c.detail.as_str()),
        (None, Some(s)) => (None, s.ok, s.detail.as_str()),
        (None, None) => (None, false, "no_page_channels"),
    };
    if let Err(err) =
        ctx.db.record_test_sent(result.oncall_id, call_id, ok, text).await
    {
        error!(tag = "safety", oncall_id = result.oncall_id, error = ?err,
            "Cannot record a test page");
    }
}

fn default_config() -> SafetyConfigRow {
    SafetyConfigRow {
        region: "default".into(),
        enabled: false,
        emergency_number: "999".into(),
        support_line: None,
        escalate_tier2_after_s: 90,
        escalate_tier3_after_s: 180,
        repage_every_s: 300,
        stall_reminder_after_s: 600,
        updated_at: Utc::now().fixed_offset(),
        updated_by: None,
        driver_sos_enabled: false,
        driver_reports_enabled: false,
        response_owner: None,
        staffed_hours: None,
        page_out_of_hours: true,
        delayed_sos_page_max_s: 7200,
        high_ack_after_s: 3600,
        standard_ack_after_s: 86_400,
        emergency_numbers: serde_json::json!([
            { "label": "Police", "number": "999" },
            { "label": "Police", "number": "112" },
        ]),
        numbers_verified_at: None,
        numbers_verified_by: None,
        location_retention_days: 90,
        case_retention_days: 730,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twiml_escapes_pauses_and_repeats() {
        let xml = call_twiml(&["Urgent.".into(), "Rider <Ann> & co".into()]);
        assert!(xml.starts_with(r#"<Response><Pause length="1"/><Say"#));
        assert!(xml.contains("Rider &lt;Ann&gt; &amp; co"));
        // Three plays of two parts, a pause between parts and between plays.
        assert_eq!(xml.matches("<Say ").count(), 6);
        assert_eq!(xml.matches(r#"<Pause length="1"/>"#).count(), 1 + 3);
        assert_eq!(xml.matches(r#"<Pause length="2"/>"#).count(), 2);
    }

    fn config(t2: i32, t3: i32) -> SafetyConfigRow {
        SafetyConfigRow {
            escalate_tier2_after_s: t2,
            escalate_tier3_after_s: t3,
            ..default_config()
        }
    }

    #[test]
    fn next_tier_countdown_uses_the_configured_timings() {
        assert_eq!(next_tier_in(1, 10, &config(90, 180)), Some(80));
        assert_eq!(next_tier_in(2, 100, &config(90, 180)), Some(80));
        assert_eq!(next_tier_in(1, 200, &config(90, 180)), Some(0));
        assert_eq!(next_tier_in(3, 200, &config(90, 180)), None);
    }

    fn result(channels: Vec<(PageChannel, bool, &str)>) -> RecipientResult {
        RecipientResult {
            oncall_id: 1,
            name: "A".into(),
            phone: "+254700000000".into(),
            delivered: channels.iter().any(|c| c.1),
            channels: channels
                .into_iter()
                .map(|(channel, ok, detail)| ChannelResult {
                    channel,
                    ok,
                    detail: detail.into(),
                    id: None,
                })
                .collect(),
        }
    }

    /// The outcome check reads what `page_tier` wrote: the two must agree.
    #[test]
    fn calls_are_read_back_off_a_page_event() {
        let mut r = result(vec![
            (PageChannel::Call, true, "call placed"),
            (PageChannel::Sms, true, "sent"),
        ]);
        r.channels[0].id = Some("CA1".into());
        r.channels[1].id = Some("SM1".into());
        let failed = result(vec![(PageChannel::Call, false, "Twilio 13227")]);
        let data = serde_json::json!({ "recipients": [r, failed] });
        assert_eq!(page_calls(&data), [("A".to_string(), "CA1".to_string())]);
        assert!(page_calls(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn failure_summary_names_each_channel() {
        let r = result(vec![
            (PageChannel::Call, false, "Twilio 13227: no permission"),
            (PageChannel::Sms, false, "Twilio 21612: no route"),
        ]);
        assert_eq!(
            failure_summary(&[r]),
            "call: Twilio 13227: no permission; sms: Twilio 21612: no route"
        );
        assert_eq!(failure_summary(&[]), "no_page_channels");
    }
}
