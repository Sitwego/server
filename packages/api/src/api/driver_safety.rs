//! Driver safety endpoints (JWT; `sub` is the driver's profile id).
//!
//! Nothing here trusts the request about who is calling or which trip they
//! were on. Tokens carry no role, so being a driver is checked against the
//! `driver` row; a trip is accepted only if it was assigned to the caller; and
//! every `{id}` route is the caller's own case or a 404.
//!
//! A receipt is sent only after the case is committed. Sending the same
//! `submission_id` again returns the same receipt and writes nothing.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::Path;
use axum::{Extension, Json};
use chrono::{DateTime, Duration, FixedOffset, Utc};
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};
use utils::hashing_algo::encrypt_data;
use uuid::Uuid;

use crate::APIContext;
use crate::queries::safety::{EmergencyNumber, SafetyQueries};
use crate::queries::safety_cases::{
    self as store, CaseRow, DriverTrip, Fix, Receipt, Sealed, Submission,
};
use crate::safety::cases::{
    CaseSnapshot, ReportCategory, Severity, StaffedHours, severity_of,
    trigger_time,
};
use crate::safety::paging;

/// Characters a driver may write in one go.
const MAX_TEXT: usize = 4000;
/// How far back a trip can be reported on.
const TRIP_DAYS: i32 = 30;
/// A fix claiming to be this far in the future has no credible time.
const FUTURE_FIX: Duration = Duration::seconds(60);

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct FixBody {
    pub lat: f64,
    pub lng: f64,
    pub accuracy_m: Option<f32>,
    /// By the phone's clock, as `sent_at` is.
    pub sampled_at: Option<DateTime<FixedOffset>>,
}

impl FixBody {
    /// Puts the sample time on our clock: only how old the fix was when it
    /// was sent is taken from the phone's. An impossible position is dropped
    /// rather than refused: a bad fix must not cost a driver their SOS.
    fn to_fix(
        self,
        sent_at: DateTime<FixedOffset>,
        received_at: DateTime<Utc>,
    ) -> Option<Fix> {
        let valid = (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lng);
        let sampled_at = self
            .sampled_at
            .map(|at| sent_at - at)
            .filter(|age| *age >= -FUTURE_FIX)
            .map(|age| {
                (received_at - age.max(Duration::zero())).fixed_offset()
            });
        valid.then_some(Fix {
            lat: self.lat,
            lng: self.lng,
            accuracy_m: self.accuracy_m.filter(|a| a.is_finite() && *a >= 0.0),
            sampled_at,
        })
    }
}

/// What every submission carries. All times are by the phone's clock, which
/// may be wrong; see `safety::cases::trigger_time`.
#[derive(Debug, Deserialize)]
pub struct Envelope {
    /// Made once per press or form, and kept across retries and restarts.
    pub submission_id: Uuid,
    /// When the driver acted.
    pub triggered_at: DateTime<FixedOffset>,
    /// When this attempt left the phone.
    pub sent_at: DateTime<FixedOffset>,
    #[serde(default)]
    pub attempts: i32,
    pub location: Option<FixBody>,
}

impl Envelope {
    fn submission<'a>(&self, reporter_id: &'a str) -> Submission<'a> {
        let received_at = Utc::now();
        Submission {
            reporter_id,
            submission_id: self.submission_id,
            trigger: trigger_time(self.triggered_at, self.sent_at, received_at),
            location: self
                .location
                .and_then(|f| f.to_fix(self.sent_at, received_at)),
            attempts: self.attempts.clamp(0, 10_000),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SosBody {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub ride_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReportBody {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub ride_id: Option<String>,
    pub category: ReportCategory,
    /// "I need help now": goes to the SOS queue whatever the category.
    #[serde(default)]
    pub urgent: bool,
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DetailsBody {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct LocationBody {
    pub sent_at: DateTime<FixedOffset>,
    pub location: FixBody,
}

/// A case as its driver sees it. No staff ids, no internal notes.
#[derive(Debug, Serialize)]
pub struct MyCase {
    pub case_id: String,
    pub reference: String,
    pub kind: String,
    pub category: String,
    pub status: String,
    pub ride_id: Option<String>,
    pub triggered_at: DateTime<FixedOffset>,
    pub received_at: DateTime<FixedOffset>,
    pub delayed: bool,
    pub acknowledged_at: Option<DateTime<FixedOffset>>,
    /// First name of whoever took it.
    pub assigned_name: Option<String>,
    pub driver_safe_at: Option<DateTime<FixedOffset>>,
    pub resolved_at: Option<DateTime<FixedOffset>>,
}

impl From<CaseRow> for MyCase {
    fn from(c: CaseRow) -> Self {
        Self {
            case_id: c.id,
            reference: c.reference,
            kind: c.kind,
            category: c.category,
            status: c.status,
            ride_id: c.ride_id,
            triggered_at: c.triggered_at,
            received_at: c.received_at,
            delayed: c.delayed,
            // A name set by assigning is not yet a person on the case.
            assigned_name: c.acknowledged_at.and(c.assigned_name),
            acknowledged_at: c.acknowledged_at,
            driver_safe_at: c.driver_safe_at,
            resolved_at: c.resolved_at,
        }
    }
}

fn ensure_enabled(ctx: &APIContext) -> Result<(), AppError> {
    if ctx.config.safety_incidents_enabled {
        Ok(())
    } else {
        Err(AppError::NotFound("Not found".into()))
    }
}

fn not_found() -> AppError {
    AppError::NotFound("Case not found".into())
}

/// Encrypts text under KMS. A failure is a retryable 500, so the app keeps
/// the submission queued instead of losing it or storing it in the clear.
pub(crate) async fn seal(
    ctx: &APIContext,
    text: &str,
) -> Result<Sealed, AppError> {
    let record = encrypt_data(&ctx.config.kms_key_id, text.as_bytes())
        .await
        .map_err(|err| {
            error!(tag = "safety", error = ?err, "Cannot encrypt a safety statement");
            AppError::InternalError("Temporarily unavailable".into())
        })?;
    Ok(Sealed {
        ciphertext: record.ciphertext,
        nonce: record.nonce,
        encrypted_key: record.encrypted_key,
    })
}

pub(crate) fn check_text(text: &str) -> Result<&str, AppError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_TEXT {
        return Err(AppError::ValidationError(format!(
            "Text must be 1-{MAX_TEXT} characters"
        )));
    }
    Ok(text)
}

async fn snapshot_of(
    ctx: &APIContext,
    driver_id: &str,
    ride: Option<&store::DriverRide>,
) -> Result<CaseSnapshot, AppError> {
    store::driver_snapshot(&ctx.db, driver_id, ride)
        .await?
        .ok_or_else(|| AppError::Forbidden("Drivers only".into()))
}

/// Logs a receipt, and pages at once for a case that opened. The case is
/// already committed: if this task dies the sweep pages within 15 s.
fn settle(ctx: &Arc<APIContext>, what: &'static str, receipt: &Receipt) {
    let case = &receipt.case;
    if receipt.opened {
        warn!(
            tag = "safety",
            case_id = %case.id,
            kind = %case.kind,
            delayed = case.delayed,
            on_trip = case.ride_id.is_some(),
            "DRIVER SAFETY CASE opened; paging on-call"
        );
        let (ctx, id) = (ctx.clone(), case.id.clone());
        tokio::spawn(async move {
            paging::escalate_cases(&ctx, Some(&id)).await;
        });
    } else {
        info!(
            tag = "safety",
            case_id = %case.id,
            duplicate = receipt.duplicate,
            what,
            "Driver safety submission received"
        );
    }
}

/// `POST /api/driver/safety/sos` — needs neither a trip nor a position.
///
/// Not rate-limited, and accepted whenever the feature is on at all: the
/// driver switch decides whether the app OFFERS it, and an SOS queued before
/// a switch-off must still arrive. The work is bounded: one open SOS per
/// driver, and presses past a limit add nothing.
pub async fn send_sos(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(body): Json<SosBody>,
) -> Result<Json<MyCase>, AppError> {
    ensure_enabled(&ctx)?;
    let sub = body.envelope.submission(&driver_id);
    let claimed = match body.ride_id.as_deref() {
        Some(id) => store::driver_ride(&ctx.db, &driver_id, id).await?,
        None => None,
    };
    let refused = body.ride_id.is_some() && claimed.is_none();
    if refused {
        warn!(tag = "safety", driver_id = %driver_id,
            "SOS named a trip this driver was not on; accepted without it");
    }
    // A live SOS belongs to the trip under way even if the app did not say.
    let ride = match claimed {
        Some(ride) => Some(ride),
        None if !sub.trigger.delayed => {
            store::current_ride(&ctx.db, &driver_id).await?
        }
        None => None,
    };
    let snapshot = snapshot_of(&ctx, &driver_id, ride.as_ref()).await?;
    let receipt = store::submit_sos(
        &ctx.db,
        sub,
        ride.as_ref().map(|r| r.ride_id.as_str()),
        refused,
        &snapshot,
    )
    .await?;
    settle(&ctx, "sos", &receipt);
    Ok(Json(receipt.case.into()))
}

#[derive(Debug, Serialize)]
pub struct ReportReceipt {
    #[serde(flatten)]
    pub case: MyCase,
    /// The report is in, but what the driver wrote is not: send it again as
    /// details. Happens only when an urgent report could not be encrypted.
    pub text_pending: bool,
}

/// `POST /api/driver/safety/reports`
///
/// Encryption being down delays an ordinary report (the app retries) but
/// never an urgent one, which goes in at once without its text.
pub async fn send_report(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(body): Json<ReportBody>,
) -> Result<Json<ReportReceipt>, AppError> {
    ensure_enabled(&ctx)?;
    let text = match body.text.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => Some(check_text(t)?),
        _ => None,
    };
    let ride = match body.ride_id.as_deref() {
        Some(id) => Some(
            store::driver_ride(&ctx.db, &driver_id, id)
                .await?
                .ok_or_else(|| AppError::NotFound("Ride not found".into()))?,
        ),
        None => None,
    };
    let snapshot = snapshot_of(&ctx, &driver_id, ride.as_ref()).await?;
    let severity = severity_of(body.category, body.urgent);
    let sealed = match text {
        Some(text) => match seal(&ctx, text).await {
            Ok(sealed) => Some(sealed),
            Err(_) if severity == Severity::Critical => None,
            Err(err) => return Err(err),
        },
        None => None,
    };
    let receipt = store::submit_report(
        &ctx.db,
        body.envelope.submission(&driver_id),
        body.category,
        severity,
        ride.as_ref().map(|r| r.ride_id.as_str()),
        &snapshot,
        sealed,
    )
    .await?;
    settle(&ctx, "report", &receipt);
    // Read back rather than remembered: a retry of a lost reply must say the
    // same thing.
    let text_pending = text.is_some()
        && !store::statements(&ctx.db, &receipt.case.id)
            .await?
            .iter()
            .any(|s| s.author_type == "driver");
    Ok(Json(ReportReceipt {
        case: receipt.case.into(),
        text_pending,
    }))
}

/// `POST /api/driver/safety/cases/{id}/details` — at any time, open or closed.
pub async fn add_details(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(case_id): Path<String>,
    Json(body): Json<DetailsBody>,
) -> Result<Json<MyCase>, AppError> {
    ensure_enabled(&ctx)?;
    let text = check_text(&body.text)?;
    store::my_case(&ctx.db, &driver_id, &case_id)
        .await?
        .ok_or_else(not_found)?;
    let sealed = seal(&ctx, text).await?;
    let receipt = store::add_details(
        &ctx.db,
        body.envelope.submission(&driver_id),
        &case_id,
        sealed,
    )
    .await?
    .ok_or_else(not_found)?;
    settle(&ctx, "details", &receipt);
    Ok(Json(receipt.case.into()))
}

/// `POST /api/driver/safety/cases/{id}/location` — while an SOS is open.
pub async fn add_location(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(case_id): Path<String>,
    Json(body): Json<LocationBody>,
) -> Result<axum::http::StatusCode, AppError> {
    ensure_enabled(&ctx)?;
    let fix = body
        .location
        .to_fix(body.sent_at, Utc::now())
        .ok_or_else(|| AppError::ValidationError("Invalid location".into()))?;
    if store::add_location(&ctx.db, &driver_id, &case_id, &fix).await? {
        Ok(axum::http::StatusCode::NO_CONTENT)
    } else {
        Err(not_found())
    }
}

#[derive(Debug, Default, Deserialize)]
struct SafeBody {
    /// The SOS it answers, so one that arrives after a newer SOS is ignored.
    submission_id: Option<Uuid>,
}

impl SafeBody {
    /// Never a reason to refuse: apps send no body, or an empty one marked as
    /// JSON, and an "I'm safe" closes nothing. Unreadable counts as none.
    fn lenient(body: &[u8]) -> Self {
        serde_json::from_slice(body).unwrap_or_default()
    }
}

/// `POST /api/driver/safety/cases/{id}/safe` — "I'm safe". Closes nothing.
///
/// The body is optional. The answer is the case: `driver_safe_at` null in it
/// means a newer SOS stands.
pub async fn mark_safe(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(case_id): Path<String>,
    body: Bytes,
) -> Result<Json<MyCase>, AppError> {
    ensure_enabled(&ctx)?;
    let answers = SafeBody::lenient(&body).submission_id;
    let case = store::mark_safe(&ctx.db, &driver_id, &case_id, answers)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(case.into()))
}

/// `GET /api/driver/safety/cases`
pub async fn my_cases(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<Vec<MyCase>>, AppError> {
    ensure_enabled(&ctx)?;
    let cases = store::my_cases(&ctx.db, &driver_id).await?;
    Ok(Json(cases.into_iter().map(MyCase::from).collect()))
}

/// `GET /api/driver/safety/cases/{id}`
pub async fn my_case(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(case_id): Path<String>,
) -> Result<Json<MyCase>, AppError> {
    ensure_enabled(&ctx)?;
    let case = store::my_case(&ctx.db, &driver_id, &case_id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(case.into()))
}

/// `GET /api/driver/safety/trips` — recent trips, cancelled ones included.
pub async fn my_trips(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<Vec<DriverTrip>>, AppError> {
    ensure_enabled(&ctx)?;
    Ok(Json(
        store::recent_trips(&ctx.db, &driver_id, TRIP_DAYS).await?,
    ))
}

#[derive(Debug, Serialize)]
pub struct Coverage {
    /// Nobody has decided the hours yet: the app must not imply any.
    pub configured: bool,
    pub staffed_now: Option<bool>,
    pub hours: Option<StaffedHours>,
    pub timezone: &'static str,
    pub response_owner: Option<String>,
    /// Outside those hours, whether an SOS still rings someone.
    pub pages_out_of_hours: bool,
}

#[derive(Debug, Serialize)]
pub struct DriverSafetyConfig {
    pub sos_available: bool,
    pub reports_available: bool,
    /// Share my trip is switched on (`TRIP_SHARE_ENABLED`).
    pub share_available: bool,
    pub emergency_numbers: Vec<EmergencyNumber>,
    /// Whether a person has confirmed those numbers.
    pub numbers_verified: bool,
    pub support_line: Option<String>,
    pub coverage: Coverage,
}

/// `GET /api/driver/safety/config` — the app caches it, and calling an
/// emergency number never depends on it.
pub async fn driver_config(
    Extension(ctx): Extension<Arc<APIContext>>,
) -> Result<Json<DriverSafetyConfig>, AppError> {
    ensure_enabled(&ctx)?;
    let config = ctx.db.safety_config().await?;
    Ok(Json(DriverSafetyConfig {
        sos_available: config.driver_sos_enabled,
        reports_available: config.driver_reports_enabled,
        share_available: ctx.config.trip_share_enabled,
        emergency_numbers: config.emergency_numbers(),
        numbers_verified: config.numbers_verified_at.is_some(),
        coverage: Coverage {
            configured: config.staffed_hours().is_some(),
            staffed_now: config.staffed_at(Utc::now()),
            hours: config.staffed_hours(),
            timezone: "Africa/Nairobi",
            pages_out_of_hours: config.page_out_of_hours,
            response_owner: config.response_owner,
        },
        support_line: config.support_line,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).unwrap()
    }

    fn fix(lat: f64, sampled_at: Option<&str>) -> FixBody {
        FixBody {
            lat,
            lng: 36.82,
            accuracy_m: Some(f32::NAN),
            sampled_at: sampled_at.map(at),
        }
    }

    #[test]
    fn a_fix_is_aged_by_the_phones_own_clock() {
        let sent = at("2020-01-01T00:10:00Z"); // a phone years behind
        let received = at("2026-11-24T10:00:00Z").to_utc();
        let got = fix(-1.28, Some("2020-01-01T00:04:00Z"))
            .to_fix(sent, received)
            .unwrap();
        assert_eq!(got.sampled_at, Some(at("2026-11-24T09:54:00Z")));
        assert_eq!(got.accuracy_m, None, "an unusable accuracy is unknown");

        let none = fix(-1.28, None).to_fix(sent, received).unwrap();
        assert_eq!(none.sampled_at, None, "age unknown, not now");
        let future =
            fix(-1.28, Some("2020-01-02T00:00:00Z")).to_fix(sent, received);
        assert_eq!(future.unwrap().sampled_at, None);
    }

    #[test]
    fn an_impossible_position_is_dropped_not_refused() {
        let t = at("2026-11-24T10:00:00Z");
        assert!(fix(91.0, None).to_fix(t, t.to_utc()).is_none());
        assert!(fix(f64::NAN, None).to_fix(t, t.to_utc()).is_none());
    }

    #[test]
    fn a_safe_is_never_refused_for_its_body() {
        for body in ["", "{}", "null", "[]", "{", r#"{"submission_id": 7}"#] {
            let got = SafeBody::lenient(body.as_bytes());
            assert_eq!(got.submission_id, None, "{body}");
        }
        let id = "0193a5b0-7c1e-7000-8000-000000000001";
        let got = SafeBody::lenient(
            format!(r#"{{"submission_id": "{id}", "x": 1}}"#).as_bytes(),
        );
        assert_eq!(got.submission_id, id.parse().ok());
    }

    #[test]
    fn the_wire_format_is_flat() {
        let body: ReportBody = serde_json::from_value(serde_json::json!({
            "submission_id": "0193a5b0-7c1e-7000-8000-000000000001",
            "triggered_at": "2026-11-24T10:00:00+03:00",
            "sent_at": "2026-11-24T10:00:01+03:00",
            "attempts": 2,
            "location": { "lat": -1.28, "lng": 36.82, "accuracy_m": 8.5,
                          "sampled_at": "2026-11-24T09:59:58+03:00" },
            "ride_id": null,
            "category": "harassment",
            "urgent": false,
            "text": "…"
        }))
        .unwrap();
        assert_eq!(body.category, ReportCategory::Harassment);
        assert!(body.envelope.location.is_some());

        // The least an SOS can be.
        let sos: SosBody = serde_json::from_value(serde_json::json!({
            "submission_id": "0193a5b0-7c1e-7000-8000-000000000001",
            "triggered_at": "2026-11-24T10:00:00Z",
            "sent_at": "2026-11-24T10:00:00Z",
        }))
        .unwrap();
        assert!(sos.ride_id.is_none() && sos.envelope.location.is_none());
    }
}
