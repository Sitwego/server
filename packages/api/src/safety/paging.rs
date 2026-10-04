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
//! * **Once per tier per round.** A successful page is a `paged` event keyed
//!   by `(tier, round)`; a tier with one is never paged again in that round.
//!   A short Redis lock stops two API instances (or the immediate page and a
//!   sweep) from sending the same page twice while it is in flight.
//! * **Every channel, every person.** Each page is tried on every configured
//!   channel (`SAFETY_PAGE_CHANNELS`, default `call,sms`) for each person, and
//!   the tier counts as paged if any of them got through. One channel being
//!   down (Twilio SMS has no route to Kenya on our account) never stops the
//!   other.
//! * **Failures are loud.** A page nobody received is logged at `error` and
//!   written as a `page_failed` event (shown in red on the incident page). The
//!   lock then expires and the next sweep retries, about once a minute.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use sms_api::{
    AfricasTalkingClient, SmsMessage, SmsReceipt, SmsSender, TwilioClient,
};
use tracing::{error, info, warn};
use utils::gen_strings::ulid_string;
use utils::http_reqwest::ReqwClient;

use crate::APIContext;
use crate::config::config::SafetySmsProvider;
use crate::queries::safety::{
    EscalationCandidate, OncallRow, SafetyConfigRow, SafetyQueries,
};
use crate::safety::{
    IncidentSnapshot, PageChannel, due_tiers, page_channels, page_message,
    page_speech, rider_safe_message, rider_safe_speech, test_speech,
};

/// How long an in-flight page holds its lock. Also the retry interval after
/// a failed page, since the lock is left to expire rather than released.
const PAGE_LOCK_SECS: i64 = 60;

/// How long Twilio lets an on-call phone ring before giving up.
const CALL_RING_SECS: u32 = 30;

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

/// Pages whatever is due for `open` incidents: all of them (the sweep), or
/// just one (right after it opened). Never returns an error: every failure is
/// logged and recorded on the incident, and retried by the next sweep.
pub async fn escalate(ctx: &Arc<APIContext>, incident_id: Option<&str>) {
    let config = match ctx.db.safety_config().await {
        Ok(config) => config,
        Err(err) => {
            // Page anyway, with the default timings: a missing config row
            // must not silence an emergency.
            error!(tag = "safety", error = ?err, "No safety config; using defaults");
            default_config()
        }
    };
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
    let due = due_tiers(
        incident.open_for_s,
        config.escalate_tier2_after_s.into(),
        config.escalate_tier3_after_s.into(),
    );
    let done =
        match ctx.db.paged_tiers(&incident.id, incident.reopen_count).await {
            Ok(done) => done,
            Err(err) => {
                // Better a duplicate page than a missed one.
                error!(tag = "safety", incident_id = %incident.id, error = ?err,
                "Cannot read paging history; paging every due tier");
                Vec::new()
            }
        };
    for tier in due.into_iter().filter(|t| !done.contains(t)) {
        page_tier(ctx, incident, tier, config).await;
    }
}

async fn page_tier(
    ctx: &Arc<APIContext>,
    incident: &EscalationCandidate,
    tier: i16,
    config: &SafetyConfigRow,
) {
    let round = incident.reopen_count;
    let lock_key = format!("safety:page:{}:{round}:{tier}", incident.id);
    match ctx
        .redis
        .acquire_lock(&lock_key, &ulid_string(), PAGE_LOCK_SECS)
        .await
    {
        Ok(true) => {}
        Ok(false) => return, // in flight elsewhere, or failed < a minute ago
        Err(err) => {
            // Fail open: a double page is acceptable, a missed one is not.
            warn!(tag = "safety", incident_id = %incident.id, error = ?err,
                "Page lock unavailable; paging without it");
        }
    }

    let snapshot: IncidentSnapshot =
        serde_json::from_value(incident.snapshot.clone()).unwrap_or_default();
    let content = PageContent {
        sms: page_message(
            &incident.id,
            tier,
            &snapshot,
            &ctx.config.safety_admin_url,
        ),
        speech: page_speech(
            tier,
            &snapshot,
            incident.open_for_s,
            next_tier_in(tier, incident.open_for_s, config),
        ),
    };

    let oncall = match ctx.db.oncall(Some(tier), true).await {
        Ok(oncall) => oncall,
        Err(err) => {
            record_failure(
                ctx,
                &incident.id,
                tier,
                round,
                &format!("db: {err}"),
                &[],
            )
            .await;
            return;
        }
    };
    if oncall.is_empty() {
        record_failure(ctx, &incident.id, tier, round, "no_active_oncall", &[])
            .await;
        return;
    }

    let results = deliver(ctx, &oncall, &content).await;
    if results.iter().any(|r| r.delivered) {
        info!(tag = "safety", incident_id = %incident.id, tier, round,
            "Paged on-call");
        let data = serde_json::json!({
            "tier": tier,
            "round": round,
            "recipients": results,
        });
        if let Err(err) = ctx
            .db
            .insert_event(&incident.id, "system", None, "paged", data)
            .await
        {
            // The page went out but isn't recorded, so the next sweep
            // will page this tier again. Noisy, never silent.
            error!(tag = "safety", incident_id = %incident.id, tier, error = ?err,
                "Paged but failed to record it; tier will be re-paged");
        }
    } else {
        record_failure(
            ctx,
            &incident.id,
            tier,
            round,
            &failure_summary(&results),
            &results,
        )
        .await;
    }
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
    incident_id: &str,
    tier: i16,
    round: i32,
    reason: &str,
    recipients: &[RecipientResult],
) {
    error!(
        tag = "safety",
        incident_id,
        tier,
        round,
        reason,
        "CRITICAL: failed to page on-call for a safety incident; retrying"
    );
    let data = serde_json::json!({
        "tier": tier,
        "round": round,
        "reason": reason,
        "recipients": recipients,
    });
    if let Err(err) = ctx
        .db
        .insert_event(incident_id, "system", None, "page_failed", data)
        .await
    {
        error!(tag = "safety", incident_id, error = ?err, "Failed to record page failure");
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
/// SID: Twilio accepted the call (it does not mean anyone answered; the
/// incident stays open, and escalating, until someone acknowledges it).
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
    let client = ReqwClient::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let response = client
        .post(format!(
            "https://api.twilio.com/2010-04-01/Accounts/{sid}/Calls.json"
        ))
        .basic_auth(sid, Some(token))
        .form(&[
            ("To", to),
            ("From", from),
            ("Twiml", &call_twiml(speech)),
            ("Timeout", &CALL_RING_SECS.to_string()),
        ])
        .send()
        .await
        .map_err(|e| format!("Twilio unreachable: {e}"))?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if status.is_success() {
        body["sid"].as_str().map(str::to_owned).ok_or_else(|| {
            "Twilio accepted the call but returned no SID".into()
        })
    } else {
        Err(match body["code"].as_i64() {
            Some(code) => format!(
                "Twilio {code}: {}",
                body["message"].as_str().unwrap_or("call rejected")
            ),
            None => format!("Twilio {status}"),
        })
    }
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
    result
}

fn default_config() -> SafetyConfigRow {
    SafetyConfigRow {
        region: "default".into(),
        enabled: false,
        emergency_number: "999".into(),
        support_line: None,
        escalate_tier2_after_s: 90,
        escalate_tier3_after_s: 180,
        updated_at: chrono::Utc::now().fixed_offset(),
        updated_by: None,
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
