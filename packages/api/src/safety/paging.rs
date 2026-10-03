//! Paging on-call by SMS (Twilio, or Africa's Talking), and the escalation
//! ladder.
//!
//! One code path serves both the immediate page (spawned right after an alert
//! opens an incident) and the 15-second escalator sweep, so a crash between
//! committing the incident and sending the SMS is repaired by the next sweep
//! rather than lost. The rules for every step:
//!
//! * **Write before sending.** The incident is committed before any SMS goes
//!   out, so the dashboard shows it even if the provider is down.
//! * **Re-read before acting.** The sweep loads the current `open` incidents;
//!   one acknowledged in the meantime is simply not in the list.
//! * **Once per tier per round.** A successful page is a `paged` event keyed
//!   by `(tier, round)`; a tier with one is never paged again in that round.
//!   A short Redis lock stops two API instances (or the immediate page and a
//!   sweep) from sending the same page twice while it is in flight.
//! * **Failures are loud.** A failed page is logged at `error` and written as
//!   a `page_failed` event (shown in red on the incident page). The lock then
//!   expires and the next sweep retries, about once a minute.

use std::sync::Arc;

use sms_api::{
    AfricasTalkingClient, SmsMessage, SmsReceipt, SmsSender, TwilioClient,
};
use tracing::{error, info, warn};
use utils::gen_strings::ulid_string;

use crate::APIContext;
use crate::config::config::SafetySmsProvider;
use crate::queries::safety::{
    EscalationCandidate, OncallRow, SafetyConfigRow, SafetyQueries,
};
use crate::safety::{
    IncidentSnapshot, due_tiers, page_message, rider_safe_message,
};

/// How long an in-flight page holds its lock. Also the retry interval after
/// a failed page, since the lock is left to expire rather than released.
const PAGE_LOCK_SECS: i64 = 60;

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
        page_tier(ctx, incident, tier).await;
    }
}

async fn page_tier(
    ctx: &Arc<APIContext>,
    incident: &EscalationCandidate,
    tier: i16,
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
    let message = page_message(
        &incident.id,
        tier,
        &snapshot,
        &ctx.config.safety_admin_url,
    );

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

    match send_sms(ctx, &oncall, message).await {
        Ok(receipts) if receipts.iter().any(|r| r.success) => {
            info!(tag = "safety", incident_id = %incident.id, tier, round,
                "Paged on-call");
            let data = serde_json::json!({
                "tier": tier,
                "round": round,
                "recipients": recipients_json(&oncall, &receipts),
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
        }
        Ok(receipts) => {
            record_failure(
                ctx,
                &incident.id,
                tier,
                round,
                "every_recipient_rejected",
                &recipients_json(&oncall, &receipts),
            )
            .await;
        }
        Err(reason) => {
            record_failure(ctx, &incident.id, tier, round, &reason, &[]).await;
        }
    }
}

async fn record_failure(
    ctx: &Arc<APIContext>,
    incident_id: &str,
    tier: i16,
    round: i32,
    reason: &str,
    recipients: &[serde_json::Value],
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

/// Who was paged and what the provider said, for the timeline. Staff phone
/// numbers are fine here: this is the rota's own data, behind the admin login.
fn recipients_json(
    oncall: &[OncallRow],
    receipts: &[SmsReceipt],
) -> Vec<serde_json::Value> {
    oncall
        .iter()
        .map(|person| {
            let receipt = receipts.iter().find(|r| r.to == person.phone);
            serde_json::json!({
                "oncall_id": person.id,
                "name": person.name,
                "phone": person.phone,
                "delivered": receipt.map(|r| r.success),
                "status": receipt.map(|r| r.status.clone()),
                "message_id": receipt.and_then(|r| r.message_id.clone()),
            })
        })
        .collect()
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
    let config = &ctx.config;
    let from = config
        .safety_sms_sender_id
        .clone()
        .or_else(|| config.twilio_from_number.clone())
        .filter(|s| !s.is_empty())
        .ok_or("sms_not_configured (TWILIO_FROM_NUMBER)")?;
    if config.twilio_account_sid.is_empty()
        || config.twilio_auth_token.is_empty()
    {
        return Err(
            "sms_not_configured (TWILIO_ACCOUNT_SID / TWILIO_AUTH_TOKEN)"
                .into(),
        );
    }
    let client = TwilioClient::new(
        config.twilio_account_sid.clone(),
        config.twilio_auth_token.clone(),
        from,
    );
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
                    "Twilio rejected a page");
                receipts.push(SmsReceipt {
                    to: person.phone.clone(),
                    message_id: None,
                    status: format!("failed: {err}"),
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
        return Err("sms_not_configured (AT_USERNAME / AT_API_KEY)".into());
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
    let message = rider_safe_message(incident_id, &ctx.config.safety_admin_url);
    let (kind, data) = match send_sms(ctx, &oncall, message).await {
        Ok(receipts) => (
            "notified_safe",
            serde_json::json!({ "round": round, "recipients": recipients_json(&oncall, &receipts) }),
        ),
        Err(reason) => {
            error!(
                tag = "safety",
                incident_id, reason, "Failed to send rider-safe notice"
            );
            (
                "notify_safe_failed",
                serde_json::json!({ "round": round, "reason": reason }),
            )
        }
    };
    if let Err(err) =
        ctx.db.insert_event(incident_id, "system", None, kind, data).await
    {
        error!(tag = "safety", incident_id, error = ?err, "Failed to record rider-safe notice");
    }
}

/// A test SMS to one person on the rota: the go-live check and weekly drill.
pub async fn send_test_page(
    ctx: &Arc<APIContext>,
    person: &OncallRow,
    actor: &str,
) -> Result<Vec<SmsReceipt>, String> {
    let message = format!(
        "SITWEGO SAFETY TEST page for {} (tier {}). No action needed. Sent by an admin from {}.",
        person.name,
        person.tier,
        ctx.config.safety_admin_url.trim_end_matches('/'),
    );
    let result = send_sms(ctx, std::slice::from_ref(person), message).await;
    match &result {
        Ok(receipts) => info!(
            tag = "safety",
            actor,
            oncall_id = person.id,
            delivered = receipts.iter().any(|r| r.success),
            "Test page sent"
        ),
        Err(reason) => error!(
            tag = "safety",
            actor,
            oncall_id = person.id,
            reason,
            "Test page failed"
        ),
    }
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
