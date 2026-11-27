//! Safety incidents: storage and the transitions of `crate::safety`, applied
//! under a row lock.
//!
//! Every state change locks the incident row (`SELECT ... FOR UPDATE`) inside
//! a READ COMMITTED transaction, decides the transition with the pure rules in
//! `crate::safety`, writes it, and appends a timeline event in the same
//! transaction. Two simultaneous presses on the same ride therefore queue on
//! one row: the first opens the incident and pages, the second sees it open
//! and is only recorded.

use std::future::Future;

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbBackend, FromQueryResult,
    IsolationLevel, Statement, TransactionTrait, Value,
};
use serde::{Deserialize, Serialize};
use utils::gen_strings::ulid_string;

use crate::safety::cases::StaffedHours;
use crate::safety::schedule::{RotaMember, TierHistory};
use crate::safety::{
    AgentAction, IncidentOutcome, IncidentSnapshot, IncidentSource,
    IncidentStatus, SnapshotPlace, TransitionError, TriggerEffect, on_ack,
    on_action, on_resolve, on_rider_safe, on_trigger,
};

/// Every column of `safety_incidents`, in the order of [`IncidentRow`].
const INCIDENT_COLUMNS: &str = "id, ride_id, rider_id, driver_id, \
    first_source, last_source, status, is_drill, snapshot, assigned_admin, \
    assigned_name, outcome, summary, police_reference, reopen_count, \
    created_at, updated_at, opened_at, acknowledged_at, resolved_at";

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct IncidentRow {
    pub id: String,
    pub ride_id: String,
    pub rider_id: String,
    pub driver_id: Option<String>,
    pub first_source: String,
    pub last_source: String,
    pub status: String,
    pub is_drill: bool,
    pub snapshot: serde_json::Value,
    pub assigned_admin: Option<String>,
    pub assigned_name: Option<String>,
    pub outcome: Option<String>,
    pub summary: Option<String>,
    pub police_reference: Option<String>,
    pub reopen_count: i32,
    pub created_at: DateTime<FixedOffset>,
    pub updated_at: DateTime<FixedOffset>,
    pub opened_at: Option<DateTime<FixedOffset>>,
    pub acknowledged_at: Option<DateTime<FixedOffset>>,
    pub resolved_at: Option<DateTime<FixedOffset>>,
}

impl IncidentRow {
    /// The stored status. The CHECK constraint makes an unknown value
    /// impossible, so failing to parse is a corrupted row.
    pub fn status(&self) -> Result<IncidentStatus, AppError> {
        self.status.parse().map_err(AppError::InternalError)
    }

    pub fn snapshot(&self) -> IncidentSnapshot {
        serde_json::from_value(self.snapshot.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct IncidentEventRow {
    pub id: i64,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub kind: String,
    pub data: Option<serde_json::Value>,
    pub created_at: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct IncidentLocationRow {
    pub lat: f64,
    pub lng: f64,
    pub accuracy_m: Option<f32>,
    /// When the device took the fix, or when we received it if
    /// `sampled_at_known` is false: its age is then unknown.
    pub recorded_at: DateTime<FixedOffset>,
    pub sampled_at_known: bool,
}

const ONCALL_COLUMNS: &str = "id, name, phone, tier, active, \
    last_test_sent_at, last_test_ok_at, last_test_result";

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct OncallRow {
    pub id: i32,
    pub name: String,
    pub phone: String,
    pub tier: i16,
    pub active: bool,
    pub last_test_sent_at: Option<DateTime<FixedOffset>>,
    /// The last test page this person answered on their current number.
    pub last_test_ok_at: Option<DateTime<FixedOffset>>,
    /// What became of the last test page, in words.
    pub last_test_result: Option<String>,
}

impl OncallRow {
    pub fn rota_member(&self) -> RotaMember {
        RotaMember {
            tier: self.tier,
            active: self.active,
            last_test_ok_at: self.last_test_ok_at,
        }
    }
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct SafetyConfigRow {
    pub region: String,
    pub enabled: bool,
    pub emergency_number: String,
    pub support_line: Option<String>,
    pub escalate_tier2_after_s: i32,
    pub escalate_tier3_after_s: i32,
    /// An unacknowledged incident is paged again this often.
    pub repage_every_s: i32,
    /// An acknowledged incident nobody has touched for this long goes back
    /// to on-call.
    pub stall_reminder_after_s: i32,
    pub updated_at: DateTime<FixedOffset>,
    pub updated_by: Option<String>,
    pub driver_sos_enabled: bool,
    pub driver_reports_enabled: bool,
    pub response_owner: Option<String>,
    pub staffed_hours: Option<serde_json::Value>,
    pub page_out_of_hours: bool,
    pub delayed_sos_page_max_s: i32,
    pub high_ack_after_s: i32,
    pub standard_ack_after_s: i32,
    pub emergency_numbers: serde_json::Value,
    pub numbers_verified_at: Option<DateTime<FixedOffset>>,
    pub numbers_verified_by: Option<String>,
    pub location_retention_days: i32,
    pub case_retention_days: i32,
}

impl SafetyConfigRow {
    pub fn staffed_hours(&self) -> Option<StaffedHours> {
        serde_json::from_value(self.staffed_hours.clone()?).ok()
    }

    /// Whether someone is watching now; `None` when hours are not set.
    pub fn staffed_at(&self, now: DateTime<Utc>) -> Option<bool> {
        self.staffed_hours().map(|h| h.covers(now))
    }

    pub fn emergency_numbers(&self) -> Vec<EmergencyNumber> {
        serde_json::from_value(self.emergency_numbers.clone())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmergencyNumber {
    pub label: String,
    pub number: String,
}

/// The driver half of the settings. Every field left out is left alone.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DriverSettingsUpdate {
    pub driver_sos_enabled: Option<bool>,
    pub driver_reports_enabled: Option<bool>,
    pub response_owner: Option<String>,
    pub staffed_hours: Option<StaffedHours>,
    pub page_out_of_hours: Option<bool>,
    pub delayed_sos_page_max_s: Option<i32>,
    pub high_ack_after_s: Option<i32>,
    pub standard_ack_after_s: Option<i32>,
    pub emergency_numbers: Option<Vec<EmergencyNumber>>,
    /// Someone rang the numbers being saved and they are right.
    pub numbers_verified: Option<bool>,
    pub location_retention_days: Option<i32>,
    pub case_retention_days: Option<i32>,
}

/// An unacknowledged incident as the escalator sees it.
#[derive(Debug, Clone, FromQueryResult)]
pub struct EscalationCandidate {
    pub id: String,
    pub reopen_count: i32,
    pub snapshot: serde_json::Value,
    pub open_for_s: i64,
    /// The rider pressed "I'm safe" before anyone acknowledged. They may
    /// have been made to, so it keeps escalating.
    pub rider_says_safe: bool,
}

/// An acknowledged incident that no agent has touched for `idle_s`.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StalledIncident {
    pub id: String,
    pub reopen_count: i32,
    pub snapshot: serde_json::Value,
    pub assigned_name: Option<String>,
    pub idle_s: i64,
    /// Reminders already sent since an agent last did something.
    pub reminders: i64,
    pub since_last_reminder_s: Option<i64>,
}

/// Whose timeline a page is recorded on. The two have the same shape, so
/// paging, its history and its outcomes are one piece of code for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timeline {
    RiderIncident,
    DriverCase,
}

impl Timeline {
    pub const ALL: [Self; 2] = [Self::RiderIncident, Self::DriverCase];

    fn table(self) -> &'static str {
        match self {
            Self::RiderIncident => "safety_incident_events",
            Self::DriverCase => "safety_case_events",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::RiderIncident => "incident_id",
            Self::DriverCase => "case_id",
        }
    }
}

/// A page whose calls have not been checked for an answer yet.
#[derive(Debug, Clone, FromQueryResult)]
pub struct UncheckedPage {
    pub event_id: i64,
    pub incident_id: String,
    pub data: serde_json::Value,
    pub age_s: i64,
}

/// A test page call that has not been checked for an answer yet.
#[derive(Debug, Clone, FromQueryResult)]
pub struct UncheckedTest {
    pub oncall_id: i32,
    pub call_id: String,
    pub age_s: i64,
}

/// The ride as the rider reports it, plus everything the snapshot needs.
#[derive(Debug, Clone, FromQueryResult)]
pub struct RideForIncident {
    pub ride_id: String,
    pub customer_id: String,
    pub driver_id: String,
    pub ride_status: String,
    pub fare: Option<f64>,
    /// Seconds since the ride row last changed: how long ago it ended, for a
    /// finished ride.
    pub idle_s: i64,
    pub rider_first: String,
    pub driver_first: Option<String>,
    pub driver_last: Option<String>,
    pub plate: Option<String>,
    pub colour: Option<String>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub vehicle_type: Option<String>,
    pub pickup_lat: Option<f64>,
    pub pickup_lng: Option<f64>,
    pub pickup_label: Option<String>,
    pub dropoff_lat: Option<f64>,
    pub dropoff_lng: Option<f64>,
    pub dropoff_label: Option<String>,
}

impl RideForIncident {
    pub fn snapshot(&self) -> IncidentSnapshot {
        let place =
            |lat: Option<f64>, lng: Option<f64>, label: &Option<String>| {
                Some(SnapshotPlace {
                    lat: lat?,
                    lng: lng?,
                    label: label.clone(),
                })
            };
        let driver_name = match (&self.driver_first, &self.driver_last) {
            (Some(f), Some(l)) => Some(format!("{f} {l}").trim().to_string()),
            (Some(f), None) => Some(f.clone()),
            _ => None,
        };
        IncidentSnapshot {
            ride_status: self.ride_status.clone(),
            fare: self.fare,
            rider_name: self.rider_first.clone(),
            driver_name,
            plate: self.plate.clone(),
            vehicle_colour: self.colour.clone(),
            vehicle_make: self.make.clone(),
            vehicle_model: self.model.clone(),
            vehicle_type: self.vehicle_type.clone(),
            pickup: place(self.pickup_lat, self.pickup_lng, &self.pickup_label),
            dropoff: place(
                self.dropoff_lat,
                self.dropoff_lng,
                &self.dropoff_label,
            ),
            route: None,
        }
    }

    /// Whether the rider may still raise an alert on this ride: while it is
    /// under way, and for a while after it ends (trouble at drop-off is real).
    pub fn accepts_alerts(&self, grace_after_end_s: i64) -> bool {
        match self.ride_status.as_str() {
            "Accepted" | "Arrived" | "Inprogress" => true,
            "Completed" | "Canceled" => self.idle_s <= grace_after_end_s,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub struct LocationPing {
    pub lat: f64,
    pub lng: f64,
    pub accuracy_m: Option<f32>,
    pub recorded_at: Option<DateTime<FixedOffset>>,
}

impl LocationPing {
    pub fn is_valid(&self) -> bool {
        (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lng)
            && self.accuracy_m.is_none_or(|a| a.is_finite() && a >= 0.0)
    }

    /// When the fix was taken, if the device said so credibly. A time in the
    /// future is a wrong clock, and tells us nothing about the fix's age.
    pub fn sampled_at(
        &self,
        now: DateTime<Utc>,
    ) -> Option<DateTime<FixedOffset>> {
        self.recorded_at.filter(|at| *at <= now + chrono::Duration::seconds(60))
    }
}

/// The outcome of a rider trigger.
#[derive(Debug, Clone)]
pub struct TriggerResult {
    pub incident: IncidentRow,
    pub effect: TriggerEffect,
}

/// Admin filter for the queue.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueueFilter {
    /// Raised and not closed: what the agent works from.
    #[default]
    Live,
    Resolved,
    Watching,
    All,
}

impl QueueFilter {
    fn sql(self) -> &'static str {
        match self {
            Self::Live => {
                "status IN ('open', 'acknowledged', 'in_progress', 'rider_safe')"
            }
            Self::Resolved => "status = 'resolved'",
            Self::Watching => "status = 'watching'",
            Self::All => "TRUE",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigUpdate {
    pub enabled: Option<bool>,
    pub emergency_number: Option<String>,
    /// `Some("")` clears it.
    pub support_line: Option<String>,
    pub escalate_tier2_after_s: Option<i32>,
    pub escalate_tier3_after_s: Option<i32>,
    #[serde(default)]
    pub repage_every_s: Option<i32>,
    #[serde(default)]
    pub stall_reminder_after_s: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OncallInput {
    pub name: String,
    pub phone: String,
    pub tier: i16,
    #[serde(default = "default_true")]
    pub active: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct OncallPatch {
    pub name: Option<String>,
    pub phone: Option<String>,
    pub tier: Option<i16>,
    pub active: Option<bool>,
}

/// Encrypted contact columns for one profile, decrypted by the caller.
#[derive(Debug, Clone, FromQueryResult)]
pub struct ProfileContactRow {
    pub contact_data: Vec<u8>,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
    pub safety_false_alarm_count: i32,
}

pub(super) fn db_err(err: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(err.to_string())
}

pub(super) fn conflict(err: TransitionError) -> AppError {
    AppError::Conflict(err.0)
}

pub(super) fn stmt(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

/// Runs `f` in a READ COMMITTED transaction: waiters on a `FOR UPDATE` row
/// lock queue and then read the winner's committed row, instead of aborting
/// as they would under SERIALIZABLE (see `queries::promotions`).
pub(super) async fn read_committed<F, Fut, T>(
    db: &Database,
    f: F,
) -> Result<T, AppError>
where
    F: FnOnce(DatabaseTransaction) -> Fut,
    Fut: Future<Output = (DatabaseTransaction, Result<T, AppError>)>,
{
    let tx = db
        .conn()
        .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
        .await
        .map_err(db_err)?;
    let (tx, result) = f(tx).await;
    match result {
        Ok(value) => {
            tx.commit().await.map_err(db_err)?;
            Ok(value)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

async fn lock_incident(
    tx: &DatabaseTransaction,
    id: &str,
) -> Result<Option<IncidentRow>, AppError> {
    IncidentRow::find_by_statement(stmt(
        &format!(
            "SELECT {INCIDENT_COLUMNS} FROM safety_incidents \
             WHERE id = $1 FOR UPDATE"
        ),
        vec![id.into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)
}

async fn insert_event_in(
    conn: &impl ConnectionTrait,
    incident_id: &str,
    actor_type: &str,
    actor_id: Option<&str>,
    kind: &str,
    data: serde_json::Value,
) -> Result<(), AppError> {
    conn.execute(stmt(
        "INSERT INTO safety_incident_events \
         (incident_id, actor_type, actor_id, kind, data) \
         VALUES ($1, $2, $3, $4, $5)",
        vec![
            incident_id.into(),
            actor_type.into(),
            actor_id.map(str::to_owned).into(),
            kind.into(),
            data.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn insert_location_in(
    conn: &impl ConnectionTrait,
    incident_id: &str,
    ping: &LocationPing,
) -> Result<(), AppError> {
    conn.execute(stmt(
        "INSERT INTO safety_incident_locations \
         (incident_id, lat, lng, accuracy_m, recorded_at, sampled_at_known) \
         VALUES ($1, $2, $3, $4, COALESCE($5, NOW()), $5 IS NOT NULL)",
        vec![
            incident_id.into(),
            ping.lat.into(),
            ping.lng.into(),
            ping.accuracy_m.into(),
            ping.sampled_at(Utc::now()).into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Updates the incident and returns the new row.
async fn update_incident(
    tx: &DatabaseTransaction,
    set_sql: &str,
    values: Vec<Value>,
) -> Result<IncidentRow, AppError> {
    IncidentRow::find_by_statement(stmt(
        &format!(
            "UPDATE safety_incidents SET {set_sql}, updated_at = NOW() \
             WHERE id = $1 RETURNING {INCIDENT_COLUMNS}"
        ),
        values,
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| AppError::NotFound("Incident not found".into()))
}

/// Normalises an E.164 number, or explains why it isn't one.
pub fn normalise_phone(raw: &str) -> Result<String, AppError> {
    let digits: String =
        raw.chars().filter(|c| !matches!(c, ' ' | '-' | '(' | ')')).collect();
    let valid = digits.starts_with('+')
        && (9..=16).contains(&digits.len())
        && digits[1..].chars().all(|c| c.is_ascii_digit())
        && !digits[1..].starts_with('0');
    if valid {
        Ok(digits)
    } else {
        Err(AppError::ValidationError(format!(
            "{raw:?} is not an international phone number (e.g. +254712345678)"
        )))
    }
}

pub trait SafetyQueries {
    fn ride_for_incident(
        &self,
        ride_id: &str,
    ) -> impl Future<Output = Result<Option<RideForIncident>, AppError>> + Send;

    /// Applies a rider trigger to the ride's incident, creating it if needed.
    /// `snapshot` is only stored when this call creates the incident.
    fn record_trigger(
        &self,
        ride: &RideForIncident,
        snapshot: IncidentSnapshot,
        source: IncidentSource,
        rider_location: Option<LocationPing>,
    ) -> impl Future<Output = Result<TriggerResult, AppError>> + Send;

    /// The incident, if it belongs to `rider_id`.
    fn rider_incident(
        &self,
        incident_id: &str,
        rider_id: &str,
    ) -> impl Future<Output = Result<Option<IncidentRow>, AppError>> + Send;

    fn add_rider_location(
        &self,
        incident_id: &str,
        ping: &LocationPing,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// "I'm safe". Returns the row and whether its status changed.
    fn mark_rider_safe(
        &self,
        incident_id: &str,
        rider_id: &str,
    ) -> impl Future<Output = Result<Option<(IncidentRow, bool)>, AppError>> + Send;

    fn list_incidents(
        &self,
        filter: QueueFilter,
        include_drills: bool,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<IncidentRow>, AppError>> + Send;

    fn incident(
        &self,
        incident_id: &str,
    ) -> impl Future<Output = Result<Option<IncidentRow>, AppError>> + Send;

    fn incident_events(
        &self,
        incident_id: &str,
    ) -> impl Future<Output = Result<Vec<IncidentEventRow>, AppError>> + Send;

    fn incident_locations(
        &self,
        incident_id: &str,
    ) -> impl Future<Output = Result<Vec<IncidentLocationRow>, AppError>> + Send;

    /// The car's recorded trail for the ride, as `[lng, lat]` pairs.
    fn car_trail(
        &self,
        ride_id: &str,
    ) -> impl Future<Output = Result<Vec<[f64; 2]>, AppError>> + Send;

    fn profile_contact(
        &self,
        profile_id: &str,
    ) -> impl Future<Output = Result<Option<ProfileContactRow>, AppError>> + Send;

    /// Returns `(before, after)`.
    fn ack_incident(
        &self,
        incident_id: &str,
        actor: &str,
        display_name: Option<&str>,
    ) -> impl Future<Output = Result<(IncidentStatus, IncidentRow), AppError>> + Send;

    fn note_incident(
        &self,
        incident_id: &str,
        actor: &str,
        text: &str,
    ) -> impl Future<Output = Result<IncidentRow, AppError>> + Send;

    fn action_incident(
        &self,
        incident_id: &str,
        actor: &str,
        action: AgentAction,
        reference: Option<&str>,
    ) -> impl Future<Output = Result<(IncidentStatus, IncidentRow), AppError>> + Send;

    fn resolve_incident(
        &self,
        incident_id: &str,
        actor: &str,
        outcome: IncidentOutcome,
        summary: &str,
        police_reference: Option<&str>,
    ) -> impl Future<Output = Result<IncidentRow, AppError>> + Send;

    fn insert_event(
        &self,
        incident_id: &str,
        actor_type: &str,
        actor_id: Option<&str>,
        kind: &str,
        data: serde_json::Value,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// An event the system wrote, on either timeline.
    fn insert_system_event(
        &self,
        timeline: Timeline,
        id: &str,
        kind: &str,
        data: serde_json::Value,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    fn escalation_candidates(
        &self,
        incident_id: Option<&str>,
    ) -> impl Future<Output = Result<Vec<EscalationCandidate>, AppError>> + Send;

    /// What each tier has been through in paging round `round`.
    fn tier_history(
        &self,
        timeline: Timeline,
        id: &str,
        round: i32,
    ) -> impl Future<Output = Result<Vec<TierHistory>, AppError>> + Send;

    /// Recent pages whose calls are not yet known to be answered or not.
    fn unchecked_pages(
        &self,
        timeline: Timeline,
        max_age_s: i64,
    ) -> impl Future<Output = Result<Vec<UncheckedPage>, AppError>> + Send;

    /// Records a page's outcome once, however many sweeps find it.
    fn record_page_outcome(
        &self,
        timeline: Timeline,
        page: &UncheckedPage,
        answered: bool,
        data: serde_json::Value,
    ) -> impl Future<Output = Result<bool, AppError>> + Send;

    fn stalled_incidents(
        &self,
        idle_s: i64,
    ) -> impl Future<Output = Result<Vec<StalledIncident>, AppError>> + Send;

    /// A test page went out. With a call it is not a success until the call
    /// is answered.
    fn record_test_sent(
        &self,
        oncall_id: i32,
        call_id: Option<&str>,
        ok: bool,
        result: &str,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    fn unchecked_tests(
        &self,
    ) -> impl Future<Output = Result<Vec<UncheckedTest>, AppError>> + Send;

    /// Settles a test call; ignored if a newer test replaced it.
    fn record_test_outcome(
        &self,
        oncall_id: i32,
        call_id: &str,
        ok: bool,
        result: &str,
    ) -> impl Future<Output = Result<(), AppError>> + Send;

    /// Tiers already paged successfully in paging round `round`.
    fn paged_tiers(
        &self,
        incident_id: &str,
        round: i32,
    ) -> impl Future<Output = Result<Vec<i16>, AppError>> + Send;

    fn oncall(
        &self,
        tier: Option<i16>,
        active_only: bool,
    ) -> impl Future<Output = Result<Vec<OncallRow>, AppError>> + Send;

    fn oncall_by_id(
        &self,
        id: i32,
    ) -> impl Future<Output = Result<Option<OncallRow>, AppError>> + Send;

    fn create_oncall(
        &self,
        input: OncallInput,
    ) -> impl Future<Output = Result<OncallRow, AppError>> + Send;

    fn update_oncall(
        &self,
        id: i32,
        patch: OncallPatch,
    ) -> impl Future<Output = Result<OncallRow, AppError>> + Send;

    fn safety_config(
        &self,
    ) -> impl Future<Output = Result<SafetyConfigRow, AppError>> + Send;

    fn update_driver_settings(
        &self,
        update: DriverSettingsUpdate,
        actor: &str,
    ) -> impl Future<Output = Result<SafetyConfigRow, AppError>> + Send;

    fn update_safety_config(
        &self,
        update: ConfigUpdate,
        actor: &str,
    ) -> impl Future<Output = Result<SafetyConfigRow, AppError>> + Send;
}

const CONFIG_COLUMNS: &str = "region, enabled, emergency_number, \
    support_line, escalate_tier2_after_s, escalate_tier3_after_s, \
    repage_every_s, stall_reminder_after_s, updated_at, updated_by, \
    driver_sos_enabled, driver_reports_enabled, response_owner, \
    staffed_hours, page_out_of_hours, delayed_sos_page_max_s, \
    high_ack_after_s, standard_ack_after_s, emergency_numbers, \
    numbers_verified_at, numbers_verified_by, location_retention_days, \
    case_retention_days";

/// The one region configured today.
const REGION: &str = "default";

impl SafetyQueries for Database {
    async fn ride_for_incident(
        &self,
        ride_id: &str,
    ) -> Result<Option<RideForIncident>, AppError> {
        // The vehicle is the driver's most recently updated one; a driver
        // with several cars has no per-ride vehicle id to go by.
        RideForIncident::find_by_statement(stmt(
            "SELECT rr.id AS ride_id, rr.customer_id, rr.driver_id, \
                rr.request_status::text AS ride_status, \
                rr.fare::float8 AS fare, \
                EXTRACT(EPOCH FROM (NOW() - rr.updated_at))::int8 AS idle_s, \
                rp.first_name AS rider_first, \
                dp.first_name AS driver_first, dp.last_name AS driver_last, \
                v.plate_number AS plate, v.color AS colour, v.make, v.model, \
                v.vehicle_type, \
                fl.lat AS pickup_lat, fl.lon AS pickup_lng, \
                COALESCE(fl.building, fl.street, fl.road, fl.area, fl.city) \
                    AS pickup_label, \
                tl.lat AS dropoff_lat, tl.lon AS dropoff_lng, \
                COALESCE(tl.building, tl.street, tl.road, tl.area, tl.city) \
                    AS dropoff_label \
             FROM ride_requests rr \
             JOIN profile rp ON rp.id = rr.customer_id \
             LEFT JOIN profile dp ON dp.id = NULLIF(rr.driver_id, '') \
             LEFT JOIN LATERAL ( \
                SELECT plate_number, color, make, model, vehicle_type \
                FROM vehicle WHERE driver_id = rr.driver_id \
                ORDER BY updated_at DESC NULLS LAST LIMIT 1 \
             ) v ON TRUE \
             LEFT JOIN location fl ON fl.id = rr.from_location_id \
             LEFT JOIN location tl ON tl.id = rr.to_location_id \
             WHERE rr.id = $1",
            vec![ride_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn record_trigger(
        &self,
        ride: &RideForIncident,
        snapshot: IncidentSnapshot,
        source: IncidentSource,
        rider_location: Option<LocationPing>,
    ) -> Result<TriggerResult, AppError> {
        let ride = ride.clone();
        let snapshot = serde_json::to_value(snapshot)
            .map_err(|e| AppError::InternalError(e.to_string()))?;
        read_committed(self, |tx| async move {
            let result =
                trigger_in_txn(&tx, &ride, snapshot, source, rider_location)
                    .await;
            (tx, result)
        })
        .await
    }

    async fn rider_incident(
        &self,
        incident_id: &str,
        rider_id: &str,
    ) -> Result<Option<IncidentRow>, AppError> {
        IncidentRow::find_by_statement(stmt(
            &format!(
                "SELECT {INCIDENT_COLUMNS} FROM safety_incidents \
                 WHERE id = $1 AND rider_id = $2"
            ),
            vec![incident_id.into(), rider_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn add_rider_location(
        &self,
        incident_id: &str,
        ping: &LocationPing,
    ) -> Result<(), AppError> {
        insert_location_in(self.conn(), incident_id, ping).await
    }

    async fn mark_rider_safe(
        &self,
        incident_id: &str,
        rider_id: &str,
    ) -> Result<Option<(IncidentRow, bool)>, AppError> {
        let (incident_id, rider_id) =
            (incident_id.to_owned(), rider_id.to_owned());
        read_committed(self, |tx| async move {
            let result = async {
                let Some(row) = lock_incident(&tx, &incident_id).await? else {
                    return Ok(None);
                };
                if row.rider_id != rider_id {
                    return Ok(None);
                }
                let from = row.status()?;
                let next = on_rider_safe(from);
                insert_event_in(
                    &tx,
                    &row.id,
                    "rider",
                    Some(&rider_id),
                    "rider_safe",
                    serde_json::json!({ "from": from, "changed": next.is_some() }),
                )
                .await?;
                match next {
                    Some(to) => {
                        let row = update_incident(
                            &tx,
                            "status = $2",
                            vec![row.id.clone().into(), to.as_str().into()],
                        )
                        .await?;
                        Ok(Some((row, true)))
                    }
                    None => Ok(Some((row, false))),
                }
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn list_incidents(
        &self,
        filter: QueueFilter,
        include_drills: bool,
        limit: u64,
    ) -> Result<Vec<IncidentRow>, AppError> {
        // Most urgent first: unacknowledged, then marked safe (needs review),
        // then being handled; within those, the longest-waiting first.
        // Closed ones come after, most recent first.
        IncidentRow::find_by_statement(stmt(
            &format!(
                "SELECT {INCIDENT_COLUMNS} FROM safety_incidents \
                 WHERE {} AND ($1 OR NOT is_drill) \
                 ORDER BY CASE status \
                    WHEN 'open' THEN 0 WHEN 'rider_safe' THEN 1 \
                    WHEN 'acknowledged' THEN 2 WHEN 'in_progress' THEN 3 \
                    WHEN 'watching' THEN 4 ELSE 5 END, \
                 CASE WHEN status IN ('resolved', 'watching') \
                    THEN -EXTRACT(EPOCH FROM updated_at) \
                    ELSE EXTRACT(EPOCH FROM opened_at) END \
                 LIMIT $2",
                filter.sql()
            ),
            vec![include_drills.into(), (limit.clamp(1, 500) as i64).into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn incident(
        &self,
        incident_id: &str,
    ) -> Result<Option<IncidentRow>, AppError> {
        IncidentRow::find_by_statement(stmt(
            &format!(
                "SELECT {INCIDENT_COLUMNS} FROM safety_incidents WHERE id = $1"
            ),
            vec![incident_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn incident_events(
        &self,
        incident_id: &str,
    ) -> Result<Vec<IncidentEventRow>, AppError> {
        IncidentEventRow::find_by_statement(stmt(
            "SELECT id, actor_type, actor_id, kind, data, created_at \
             FROM safety_incident_events WHERE incident_id = $1 ORDER BY id",
            vec![incident_id.into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn incident_locations(
        &self,
        incident_id: &str,
    ) -> Result<Vec<IncidentLocationRow>, AppError> {
        // The latest 500 in time order: plenty for a map trail.
        IncidentLocationRow::find_by_statement(stmt(
            "SELECT lat, lng, accuracy_m, recorded_at, sampled_at_known \
             FROM ( \
                SELECT lat, lng, accuracy_m, recorded_at, sampled_at_known \
                FROM safety_incident_locations WHERE incident_id = $1 \
                ORDER BY recorded_at DESC LIMIT 500 \
             ) t ORDER BY recorded_at",
            vec![incident_id.into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn car_trail(
        &self,
        ride_id: &str,
    ) -> Result<Vec<[f64; 2]>, AppError> {
        #[derive(FromQueryResult)]
        struct Trail {
            geojson: Option<String>,
        }
        let row = Trail::find_by_statement(stmt(
            "SELECT ST_AsGeoJSON(coordinates::geometry) AS geojson \
             FROM ride_history WHERE ride_id = $1",
            vec![ride_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?;
        Ok(row
            .and_then(|r| r.geojson)
            .map(|g| parse_geojson_points(&g))
            .unwrap_or_default())
    }

    async fn profile_contact(
        &self,
        profile_id: &str,
    ) -> Result<Option<ProfileContactRow>, AppError> {
        ProfileContactRow::find_by_statement(stmt(
            "SELECT contact_data, nonce, encrypted_key, safety_false_alarm_count \
             FROM profile WHERE id = $1",
            vec![profile_id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn ack_incident(
        &self,
        incident_id: &str,
        actor: &str,
        display_name: Option<&str>,
    ) -> Result<(IncidentStatus, IncidentRow), AppError> {
        let (id, actor) = (incident_id.to_owned(), actor.to_owned());
        let name = display_name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| n.chars().take(80).collect::<String>());
        read_committed(self, |tx| async move {
            let result = async {
                let row = lock_incident(&tx, &id).await?.ok_or_else(|| {
                    AppError::NotFound("Incident not found".into())
                })?;
                let from = row.status()?;
                let to = on_ack(from).map_err(conflict)?;
                let row = update_incident(
                    &tx,
                    "status = $2, assigned_admin = $3, \
                     assigned_name = COALESCE($4, assigned_name), \
                     acknowledged_at = COALESCE(acknowledged_at, NOW())",
                    vec![
                        id.clone().into(),
                        to.as_str().into(),
                        actor.clone().into(),
                        name.clone().into(),
                    ],
                )
                .await?;
                insert_event_in(
                    &tx,
                    &id,
                    "admin",
                    Some(&actor),
                    "ack",
                    serde_json::json!({ "from": from, "display_name": name }),
                )
                .await?;
                Ok((from, row))
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn note_incident(
        &self,
        incident_id: &str,
        actor: &str,
        text: &str,
    ) -> Result<IncidentRow, AppError> {
        let text = text.trim();
        if text.is_empty() || text.len() > 4000 {
            return Err(AppError::ValidationError(
                "A note must be 1-4000 characters".into(),
            ));
        }
        let (id, actor, text) =
            (incident_id.to_owned(), actor.to_owned(), text.to_owned());
        read_committed(self, |tx| async move {
            let result = async {
                lock_incident(&tx, &id).await?.ok_or_else(|| {
                    AppError::NotFound("Incident not found".into())
                })?;
                insert_event_in(
                    &tx,
                    &id,
                    "admin",
                    Some(&actor),
                    "note",
                    serde_json::json!({ "text": text }),
                )
                .await?;
                update_incident(&tx, "status = status", vec![id.clone().into()])
                    .await
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn action_incident(
        &self,
        incident_id: &str,
        actor: &str,
        action: AgentAction,
        reference: Option<&str>,
    ) -> Result<(IncidentStatus, IncidentRow), AppError> {
        let reference = clean_reference(reference)?;
        let (id, actor) = (incident_id.to_owned(), actor.to_owned());
        read_committed(self, |tx| async move {
            let result = async {
                let row = lock_incident(&tx, &id)
                    .await?
                    .ok_or_else(|| AppError::NotFound("Incident not found".into()))?;
                let from = row.status()?;
                let to = on_action(from).map_err(conflict)?;
                let police_ref = (action == AgentAction::CalledPolice)
                    .then(|| reference.clone())
                    .flatten();
                let row = update_incident(
                    &tx,
                    "status = $2, assigned_admin = COALESCE(assigned_admin, $3), \
                     acknowledged_at = COALESCE(acknowledged_at, NOW()), \
                     police_reference = COALESCE($4, police_reference)",
                    vec![
                        id.clone().into(),
                        to.as_str().into(),
                        actor.clone().into(),
                        police_ref.into(),
                    ],
                )
                .await?;
                insert_event_in(
                    &tx,
                    &id,
                    "admin",
                    Some(&actor),
                    "action",
                    serde_json::json!({
                        "action": action.as_str(),
                        "reference": reference,
                    }),
                )
                .await?;
                Ok((from, row))
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn resolve_incident(
        &self,
        incident_id: &str,
        actor: &str,
        outcome: IncidentOutcome,
        summary: &str,
        police_reference: Option<&str>,
    ) -> Result<IncidentRow, AppError> {
        let summary = summary.trim().to_owned();
        if summary.is_empty() || summary.len() > 4000 {
            return Err(AppError::ValidationError(
                "A resolution summary must be 1-4000 characters".into(),
            ));
        }
        let police_reference = clean_reference(police_reference)?;
        let (id, actor) = (incident_id.to_owned(), actor.to_owned());
        read_committed(self, |tx| async move {
            let result = async {
                let row = lock_incident(&tx, &id).await?.ok_or_else(|| {
                    AppError::NotFound("Incident not found".into())
                })?;
                let from = row.status()?;
                let to = on_resolve(from).map_err(conflict)?;
                let updated = update_incident(
                    &tx,
                    "status = $2, outcome = $3, summary = $4, \
                     resolved_at = NOW(), \
                     assigned_admin = COALESCE(assigned_admin, $5), \
                     police_reference = COALESCE($6, police_reference)",
                    vec![
                        id.clone().into(),
                        to.as_str().into(),
                        outcome.as_str().into(),
                        summary.clone().into(),
                        actor.clone().into(),
                        police_reference.clone().into(),
                    ],
                )
                .await?;
                // Context for the next agent, never a throttle on the button.
                if outcome == IncidentOutcome::FalseAlarm && !row.is_drill {
                    tx.execute(stmt(
                        "UPDATE profile SET safety_false_alarm_count = \
                         safety_false_alarm_count + 1 WHERE id = $1",
                        vec![row.rider_id.clone().into()],
                    ))
                    .await
                    .map_err(db_err)?;
                }
                insert_event_in(
                    &tx,
                    &id,
                    "admin",
                    Some(&actor),
                    "resolved",
                    serde_json::json!({
                        "from": from,
                        "outcome": outcome.as_str(),
                        "summary": summary,
                        "police_reference": police_reference,
                    }),
                )
                .await?;
                Ok(updated)
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn insert_event(
        &self,
        incident_id: &str,
        actor_type: &str,
        actor_id: Option<&str>,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<(), AppError> {
        insert_event_in(
            self.conn(),
            incident_id,
            actor_type,
            actor_id,
            kind,
            data,
        )
        .await
    }

    async fn insert_system_event(
        &self,
        timeline: Timeline,
        id: &str,
        kind: &str,
        data: serde_json::Value,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                &format!(
                    "INSERT INTO {} ({}, actor_type, kind, data) \
                     VALUES ($1, 'system', $2, $3)",
                    timeline.table(),
                    timeline.key(),
                ),
                vec![id.into(), kind.into(), data.into()],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn escalation_candidates(
        &self,
        incident_id: Option<&str>,
    ) -> Result<Vec<EscalationCandidate>, AppError> {
        EscalationCandidate::find_by_statement(stmt(
            "SELECT id, reopen_count, snapshot, \
                EXTRACT(EPOCH FROM (NOW() - opened_at))::int8 AS open_for_s, \
                status = 'rider_safe' AS rider_says_safe \
             FROM safety_incidents \
             WHERE status IN ('open', 'rider_safe') \
               AND acknowledged_at IS NULL AND NOT is_drill \
               AND ($1::varchar IS NULL OR id = $1) \
             ORDER BY opened_at",
            vec![incident_id.map(str::to_owned).into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn tier_history(
        &self,
        timeline: Timeline,
        id: &str,
        round: i32,
    ) -> Result<Vec<TierHistory>, AppError> {
        #[derive(FromQueryResult)]
        struct Row {
            tier: i16,
            since_paged_s: Option<i64>,
            last_kind: String,
        }
        Ok(Row::find_by_statement(stmt(
            &format!(
                "SELECT (data->>'tier')::int2 AS tier, \
                    EXTRACT(EPOCH FROM (NOW() - MAX(created_at) \
                        FILTER (WHERE kind = 'paged')))::int8 \
                        AS since_paged_s, \
                    (ARRAY_AGG(kind ORDER BY id DESC))[1]::text AS last_kind \
                 FROM {} \
                 WHERE {} = $1 AND (data->>'round')::int4 = $2 \
                   AND kind IN ('paged', 'page_failed', 'page_answered', \
                                'page_unanswered') \
                 GROUP BY 1",
                timeline.table(),
                timeline.key(),
            ),
            vec![id.into(), round.into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|r| TierHistory {
            tier: r.tier,
            since_paged_s: r.since_paged_s,
            unreached: matches!(
                r.last_kind.as_str(),
                "page_failed" | "page_unanswered"
            ),
        })
        .collect())
    }

    async fn unchecked_pages(
        &self,
        timeline: Timeline,
        max_age_s: i64,
    ) -> Result<Vec<UncheckedPage>, AppError> {
        UncheckedPage::find_by_statement(stmt(
            &format!(
                "SELECT e.id AS event_id, e.{key} AS incident_id, e.data, \
                    EXTRACT(EPOCH FROM (NOW() - e.created_at))::int8 AS age_s \
                 FROM {table} e \
                 WHERE e.kind = 'paged' AND e.created_at > \
                       NOW() - make_interval(secs => $1::float8) \
                   AND NOT EXISTS ( \
                     SELECT 1 FROM {table} o \
                     WHERE o.{key} = e.{key} \
                       AND o.kind IN ('page_answered', 'page_unanswered') \
                       AND (o.data->>'page_event_id')::int8 = e.id) \
                 ORDER BY e.id",
                key = timeline.key(),
                table = timeline.table(),
            ),
            vec![(max_age_s as f64).into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn record_page_outcome(
        &self,
        timeline: Timeline,
        page: &UncheckedPage,
        answered: bool,
        data: serde_json::Value,
    ) -> Result<bool, AppError> {
        let kind = if answered {
            "page_answered"
        } else {
            "page_unanswered"
        };
        let done = self
            .conn()
            .execute(stmt(
                &format!(
                    "INSERT INTO {table} ({key}, actor_type, kind, data) \
                     SELECT $1, 'system', $2, $3 \
                     WHERE NOT EXISTS ( \
                       SELECT 1 FROM {table} \
                       WHERE {key} = $1 \
                         AND kind IN ('page_answered', 'page_unanswered') \
                         AND (data->>'page_event_id')::int8 = $4)",
                    key = timeline.key(),
                    table = timeline.table(),
                ),
                vec![
                    page.incident_id.clone().into(),
                    kind.into(),
                    data.into(),
                    page.event_id.into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(done.rows_affected() == 1)
    }

    async fn stalled_incidents(
        &self,
        idle_s: i64,
    ) -> Result<Vec<StalledIncident>, AppError> {
        StalledIncident::find_by_statement(stmt(
            "SELECT i.id, i.reopen_count, i.snapshot, i.assigned_name, \
                EXTRACT(EPOCH FROM (NOW() - a.at))::int8 AS idle_s, \
                r.n AS reminders, \
                EXTRACT(EPOCH FROM (NOW() - r.at))::int8 \
                    AS since_last_reminder_s \
             FROM safety_incidents i \
             CROSS JOIN LATERAL ( \
                SELECT COALESCE(MAX(created_at), i.acknowledged_at) AS at \
                FROM safety_incident_events \
                WHERE incident_id = i.id AND actor_type = 'admin' \
             ) a \
             CROSS JOIN LATERAL ( \
                SELECT COUNT(*) AS n, MAX(created_at) AS at \
                FROM safety_incident_events \
                WHERE incident_id = i.id AND kind = 'stall_reminder' \
                  AND created_at > a.at \
             ) r \
             WHERE i.status IN ('acknowledged', 'in_progress', 'rider_safe') \
               AND i.acknowledged_at IS NOT NULL AND NOT i.is_drill \
               AND a.at <= NOW() - make_interval(secs => $1::float8) \
             ORDER BY a.at",
            vec![(idle_s as f64).into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn record_test_sent(
        &self,
        oncall_id: i32,
        call_id: Option<&str>,
        ok: bool,
        result: &str,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                "UPDATE safety_oncall SET last_test_sent_at = NOW(), \
                    last_test_call_id = $2, last_test_result = LEFT($4, 64), \
                    last_test_ok_at = CASE WHEN $3 THEN NOW() \
                        ELSE last_test_ok_at END \
                 WHERE id = $1",
                vec![
                    oncall_id.into(),
                    call_id.map(str::to_owned).into(),
                    ok.into(),
                    result.into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn unchecked_tests(&self) -> Result<Vec<UncheckedTest>, AppError> {
        UncheckedTest::find_by_statement(stmt(
            "SELECT id AS oncall_id, last_test_call_id AS call_id, \
                EXTRACT(EPOCH FROM (NOW() - last_test_sent_at))::int8 AS age_s \
             FROM safety_oncall WHERE last_test_call_id IS NOT NULL",
            vec![],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn record_test_outcome(
        &self,
        oncall_id: i32,
        call_id: &str,
        ok: bool,
        result: &str,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(stmt(
                "UPDATE safety_oncall SET last_test_call_id = NULL, \
                    last_test_result = LEFT($4, 64), \
                    last_test_ok_at = CASE WHEN $3 THEN NOW() \
                        ELSE last_test_ok_at END \
                 WHERE id = $1 AND last_test_call_id = $2",
                vec![
                    oncall_id.into(),
                    call_id.into(),
                    ok.into(),
                    result.into(),
                ],
            ))
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn paged_tiers(
        &self,
        incident_id: &str,
        round: i32,
    ) -> Result<Vec<i16>, AppError> {
        #[derive(FromQueryResult)]
        struct Tier {
            tier: i16,
        }
        Ok(Tier::find_by_statement(stmt(
            "SELECT DISTINCT (data->>'tier')::int2 AS tier \
             FROM safety_incident_events \
             WHERE incident_id = $1 AND kind = 'paged' \
               AND (data->>'round')::int4 = $2",
            vec![incident_id.into(), round.into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|t| t.tier)
        .collect())
    }

    async fn oncall(
        &self,
        tier: Option<i16>,
        active_only: bool,
    ) -> Result<Vec<OncallRow>, AppError> {
        OncallRow::find_by_statement(stmt(
            &format!(
                "SELECT {ONCALL_COLUMNS} FROM safety_oncall \
                 WHERE ($1::int2 IS NULL OR tier = $1) AND (active OR NOT $2) \
                 ORDER BY tier, name"
            ),
            vec![tier.into(), active_only.into()],
        ))
        .all(self.conn())
        .await
        .map_err(db_err)
    }

    async fn oncall_by_id(
        &self,
        id: i32,
    ) -> Result<Option<OncallRow>, AppError> {
        OncallRow::find_by_statement(stmt(
            &format!(
                "SELECT {ONCALL_COLUMNS} FROM safety_oncall WHERE id = $1"
            ),
            vec![id.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)
    }

    async fn create_oncall(
        &self,
        input: OncallInput,
    ) -> Result<OncallRow, AppError> {
        let name = clean_name(&input.name)?;
        let phone = normalise_phone(&input.phone)?;
        check_tier(input.tier)?;
        OncallRow::find_by_statement(stmt(
            &format!(
                "INSERT INTO safety_oncall (name, phone, tier, active) \
                 VALUES ($1, $2, $3, $4) RETURNING {ONCALL_COLUMNS}"
            ),
            vec![
                name.into(),
                phone.into(),
                input.tier.into(),
                input.active.into(),
            ],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::InternalError("insert returned no row".into()))
    }

    async fn update_oncall(
        &self,
        id: i32,
        patch: OncallPatch,
    ) -> Result<OncallRow, AppError> {
        let name = patch.name.as_deref().map(clean_name).transpose()?;
        let phone = patch.phone.as_deref().map(normalise_phone).transpose()?;
        if let Some(tier) = patch.tier {
            check_tier(tier)?;
        }
        OncallRow::find_by_statement(stmt(
            // A new number has not been proved to ring anyone yet.
            &format!(
                "UPDATE safety_oncall SET name = COALESCE($2, name), \
                    phone = COALESCE($3, phone), tier = COALESCE($4, tier), \
                    active = COALESCE($5, active), updated_at = NOW(), \
                    last_test_ok_at = CASE WHEN phone <> COALESCE($3, phone) \
                        THEN NULL ELSE last_test_ok_at END, \
                    last_test_call_id = CASE \
                        WHEN phone <> COALESCE($3, phone) \
                        THEN NULL ELSE last_test_call_id END, \
                    last_test_result = CASE \
                        WHEN phone <> COALESCE($3, phone) \
                        THEN NULL ELSE last_test_result END \
                 WHERE id = $1 RETURNING {ONCALL_COLUMNS}"
            ),
            vec![
                id.into(),
                name.into(),
                phone.into(),
                patch.tier.into(),
                patch.active.into(),
            ],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::NotFound("On-call entry not found".into()))
    }

    async fn safety_config(&self) -> Result<SafetyConfigRow, AppError> {
        SafetyConfigRow::find_by_statement(stmt(
            &format!(
                "SELECT {CONFIG_COLUMNS} FROM safety_config WHERE region = $1"
            ),
            vec![REGION.into()],
        ))
        .one(self.conn())
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            AppError::InternalError("safety_config has no default row".into())
        })
    }

    async fn update_driver_settings(
        &self,
        update: DriverSettingsUpdate,
        actor: &str,
    ) -> Result<SafetyConfigRow, AppError> {
        if let Some(hours) = &update.staffed_hours {
            hours.validate().map_err(AppError::ValidationError)?;
        }
        let numbers =
            update.emergency_numbers.map(clean_numbers).transpose()?;
        let owner = update
            .response_owner
            .map(|o| o.trim().chars().take(80).collect::<String>());
        let json = |v: Option<serde_json::Value>| Value::Json(v.map(Box::new));
        let hours = update
            .staffed_hours
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| AppError::InternalError(e.to_string()))?;
        SafetyConfigRow::find_by_statement(stmt(
            &format!(
                "UPDATE safety_config SET \
                    driver_sos_enabled = COALESCE($2, driver_sos_enabled), \
                    driver_reports_enabled = \
                        COALESCE($3, driver_reports_enabled), \
                    response_owner = COALESCE($4, response_owner), \
                    staffed_hours = COALESCE($5, staffed_hours), \
                    page_out_of_hours = COALESCE($6, page_out_of_hours), \
                    delayed_sos_page_max_s = \
                        COALESCE($7, delayed_sos_page_max_s), \
                    high_ack_after_s = COALESCE($8, high_ack_after_s), \
                    standard_ack_after_s = \
                        COALESCE($9, standard_ack_after_s), \
                    emergency_numbers = COALESCE($10, emergency_numbers), \
                    numbers_verified_at = CASE \
                        WHEN $11 THEN NOW() \
                        WHEN $10 IS DISTINCT FROM NULL \
                             AND $10 <> emergency_numbers THEN NULL \
                        ELSE numbers_verified_at END, \
                    numbers_verified_by = CASE \
                        WHEN $11 THEN $14 \
                        WHEN $10 IS DISTINCT FROM NULL \
                             AND $10 <> emergency_numbers THEN NULL \
                        ELSE numbers_verified_by END, \
                    location_retention_days = \
                        COALESCE($12, location_retention_days), \
                    case_retention_days = \
                        COALESCE($13, case_retention_days), \
                    updated_at = NOW(), updated_by = $14 \
                 WHERE region = $1 RETURNING {CONFIG_COLUMNS}"
            ),
            vec![
                REGION.into(),
                update.driver_sos_enabled.into(),
                update.driver_reports_enabled.into(),
                owner.into(),
                json(hours),
                update.page_out_of_hours.into(),
                update.delayed_sos_page_max_s.into(),
                update.high_ack_after_s.into(),
                update.standard_ack_after_s.into(),
                json(numbers),
                (update.numbers_verified == Some(true)).into(),
                update.location_retention_days.into(),
                update.case_retention_days.into(),
                actor.into(),
            ],
        ))
        .one(self.conn())
        .await
        .map_err(|err| {
            if err.to_string().contains("safety_config_driver_limits_ck") {
                AppError::ValidationError(
                    "Times must be positive, and cases must be kept at least \
                     as long as their locations"
                        .into(),
                )
            } else {
                db_err(err)
            }
        })?
        .ok_or_else(|| {
            AppError::InternalError("safety_config has no default row".into())
        })
    }

    async fn update_safety_config(
        &self,
        update: ConfigUpdate,
        actor: &str,
    ) -> Result<SafetyConfigRow, AppError> {
        let emergency = update
            .emergency_number
            .as_deref()
            .map(clean_short_number)
            .transpose()?;
        // "" clears the support line; anything else must be a phone number.
        let (set_support, support) = match update.support_line.as_deref() {
            None => (false, None),
            Some(s) if s.trim().is_empty() => (true, None),
            Some(s) => (true, Some(normalise_phone(s)?)),
        };
        SafetyConfigRow::find_by_statement(stmt(
            &format!(
                "UPDATE safety_config SET enabled = COALESCE($2, enabled), \
                emergency_number = COALESCE($3, emergency_number), \
                support_line = CASE WHEN $4 THEN $5 ELSE support_line END, \
                escalate_tier2_after_s = COALESCE($6, escalate_tier2_after_s), \
                escalate_tier3_after_s = COALESCE($7, escalate_tier3_after_s), \
                updated_at = NOW(), updated_by = $8, \
                repage_every_s = COALESCE($9, repage_every_s), \
                stall_reminder_after_s = \
                    COALESCE($10, stall_reminder_after_s) \
             WHERE region = $1 \
             RETURNING {CONFIG_COLUMNS}"
            ),
            vec![
                REGION.into(),
                update.enabled.into(),
                emergency.into(),
                set_support.into(),
                support.into(),
                update.escalate_tier2_after_s.into(),
                update.escalate_tier3_after_s.into(),
                actor.into(),
                update.repage_every_s.into(),
                update.stall_reminder_after_s.into(),
            ],
        ))
        .one(self.conn())
        .await
        .map_err(|err| {
            // The CHECK on the timings is the validation.
            if err.to_string().contains("safety_config_escalation_ck") {
                AppError::ValidationError(
                    "Tier 3 must come after tier 2, and both after 0 s".into(),
                )
            } else if err.to_string().contains("safety_config_repage_ck")
                || err.to_string().contains("safety_config_stall_ck")
            {
                AppError::ValidationError(
                    "Repeat pages and reminders need at least 60 s between them"
                        .into(),
                )
            } else {
                db_err(err)
            }
        })?
        .ok_or_else(|| {
            AppError::InternalError("safety_config has no default row".into())
        })
    }
}

/// The trigger transaction body.
async fn trigger_in_txn(
    tx: &DatabaseTransaction,
    ride: &RideForIncident,
    snapshot: serde_json::Value,
    source: IncidentSource,
    rider_location: Option<LocationPing>,
) -> Result<TriggerResult, AppError> {
    // Create-if-missing, then lock whichever row won: two first presses race
    // on the UNIQUE (ride_id) and the loser simply finds the winner's row.
    let inserted = tx
        .execute(stmt(
            "INSERT INTO safety_incidents \
             (id, ride_id, rider_id, driver_id, first_source, last_source, \
              status, snapshot) \
             VALUES ($1, $2, $3, $4, $5, $5, 'watching', $6) \
             ON CONFLICT (ride_id) DO NOTHING",
            vec![
                ulid_string().into(),
                ride.ride_id.clone().into(),
                ride.customer_id.clone().into(),
                Some(ride.driver_id.clone()).filter(|d| !d.is_empty()).into(),
                source.as_str().into(),
                snapshot.into(),
            ],
        ))
        .await
        .map_err(db_err)?
        .rows_affected()
        == 1;

    let row = IncidentRow::find_by_statement(stmt(
        &format!(
            "SELECT {INCIDENT_COLUMNS} FROM safety_incidents \
             WHERE ride_id = $1 FOR UPDATE"
        ),
        vec![ride.ride_id.clone().into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| AppError::InternalError("incident vanished".into()))?;

    let current = if inserted { None } else { Some(row.status()?) };
    let effect = on_trigger(current, source);

    let row = match effect {
        TriggerEffect::Opened { reopened } => {
            // A (re-)open starts a fresh paging round with nobody assigned:
            // until someone acknowledges again, escalation must run.
            let row = update_incident(
                tx,
                "status = 'open', last_source = $2, opened_at = NOW(), \
                 acknowledged_at = NULL, assigned_admin = NULL, \
                 assigned_name = NULL, outcome = NULL, summary = NULL, \
                 resolved_at = NULL, \
                 reopen_count = reopen_count + CASE WHEN $3 THEN 1 ELSE 0 END",
                vec![
                    row.id.clone().into(),
                    source.as_str().into(),
                    reopened.into(),
                ],
            )
            .await?;
            // Finally put the long-unused ride column to work. A ride that
            // hasn't started has no `ride` row yet; that is fine.
            tx.execute(stmt(
                "UPDATE ride SET safety_alert_triggered = TRUE WHERE id = $1",
                vec![ride.ride_id.clone().into()],
            ))
            .await
            .map_err(db_err)?;
            row
        }
        TriggerEffect::Recorded => {
            update_incident(
                tx,
                "last_source = $2",
                vec![row.id.clone().into(), source.as_str().into()],
            )
            .await?
        }
    };

    let effect_name = match effect {
        TriggerEffect::Recorded => "recorded",
        TriggerEffect::Opened { reopened: false } => "opened",
        TriggerEffect::Opened { reopened: true } => "reopened",
    };
    insert_event_in(
        tx,
        &row.id,
        "rider",
        Some(&ride.customer_id),
        "trigger",
        serde_json::json!({
            "source": source.as_str(),
            "effect": effect_name,
            "round": row.reopen_count,
            "rider_location": rider_location,
        }),
    )
    .await?;
    if let Some(ping) = rider_location.filter(LocationPing::is_valid) {
        insert_location_in(tx, &row.id, &ping).await?;
    }

    Ok(TriggerResult {
        incident: row,
        effect,
    })
}

fn clean_reference(
    reference: Option<&str>,
) -> Result<Option<String>, AppError> {
    match reference.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) if r.len() > 64 => Err(AppError::ValidationError(
            "A reference must be at most 64 characters".into(),
        )),
        other => Ok(other.map(str::to_owned)),
    }
}

fn clean_name(name: &str) -> Result<String, AppError> {
    let name = name.trim();
    if name.is_empty() || name.len() > 80 {
        return Err(AppError::ValidationError(
            "A name must be 1-80 characters".into(),
        ));
    }
    Ok(name.to_owned())
}

fn check_tier(tier: i16) -> Result<(), AppError> {
    if (1..=3).contains(&tier) {
        Ok(())
    } else {
        Err(AppError::ValidationError("Tier must be 1, 2 or 3".into()))
    }
}

fn clean_numbers(
    numbers: Vec<EmergencyNumber>,
) -> Result<serde_json::Value, AppError> {
    if !(1..=6).contains(&numbers.len()) {
        return Err(AppError::ValidationError(
            "Between 1 and 6 emergency numbers are needed".into(),
        ));
    }
    let cleaned = numbers
        .into_iter()
        .map(|n| {
            Ok(EmergencyNumber {
                label: clean_name(&n.label)?,
                number: clean_short_number(&n.number)?,
            })
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    serde_json::to_value(cleaned)
        .map_err(|e| AppError::InternalError(e.to_string()))
}

/// Short codes like 999 and 112, or a full number.
fn clean_short_number(raw: &str) -> Result<String, AppError> {
    let n = raw.trim();
    let ok = (3..=16).contains(&n.len())
        && n.trim_start_matches('+').chars().all(|c| c.is_ascii_digit());
    if ok {
        Ok(n.to_owned())
    } else {
        Err(AppError::ValidationError(format!(
            "{raw:?} is not a phone number"
        )))
    }
}

/// `[lng, lat]` points from a GeoJSON Point / LineString / MultiLineString.
/// Anything else yields nothing rather than an error: a missing trail must not
/// break the incident page.
pub fn parse_geojson_points(geojson: &str) -> Vec<[f64; 2]> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(geojson) else {
        return Vec::new();
    };
    let coords = &value["coordinates"];
    let point = |p: &serde_json::Value| -> Option<[f64; 2]> {
        Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?])
    };
    match value["type"].as_str() {
        Some("Point") => point(coords).into_iter().collect(),
        Some("LineString") => coords
            .as_array()
            .map(|pts| pts.iter().filter_map(point).collect())
            .unwrap_or_default(),
        Some("MultiLineString") => coords
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|l| l.as_array())
                    .flatten()
                    .filter_map(point)
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_normalise_to_e164() {
        assert_eq!(
            normalise_phone("+254 712-345 678").unwrap(),
            "+254712345678"
        );
        for bad in ["0712345678", "+0712345678", "+2547abc", "+12", ""] {
            assert!(normalise_phone(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn short_numbers_allow_999() {
        assert_eq!(clean_short_number("999").unwrap(), "999");
        assert_eq!(clean_short_number(" 112 ").unwrap(), "112");
        assert!(clean_short_number("99").is_err());
        assert!(clean_short_number("call me").is_err());
    }

    #[test]
    fn geojson_trails_parse() {
        assert_eq!(
            parse_geojson_points(
                r#"{"type":"LineString","coordinates":[[36.8,-1.2],[36.9,-1.3]]}"#
            ),
            vec![[36.8, -1.2], [36.9, -1.3]]
        );
        assert_eq!(
            parse_geojson_points(
                r#"{"type":"Point","coordinates":[36.8,-1.2]}"#
            ),
            vec![[36.8, -1.2]]
        );
        assert!(parse_geojson_points("not json").is_empty());
        assert!(parse_geojson_points(r#"{"type":"Polygon"}"#).is_empty());
    }

    fn ride(status: &str, idle_s: i64) -> RideForIncident {
        RideForIncident {
            ride_id: "r".into(),
            customer_id: "c".into(),
            driver_id: "d".into(),
            ride_status: status.into(),
            fare: None,
            idle_s,
            rider_first: "A".into(),
            driver_first: None,
            driver_last: None,
            plate: None,
            colour: None,
            make: None,
            model: None,
            vehicle_type: None,
            pickup_lat: Some(-1.0),
            pickup_lng: None,
            pickup_label: None,
            dropoff_lat: None,
            dropoff_lng: None,
            dropoff_label: None,
        }
    }

    #[test]
    fn alerts_accepted_during_and_shortly_after_a_ride() {
        for s in ["Accepted", "Arrived", "Inprogress"] {
            assert!(ride(s, 999_999).accepts_alerts(7200));
        }
        assert!(ride("Completed", 600).accepts_alerts(7200));
        assert!(!ride("Completed", 7201).accepts_alerts(7200));
        assert!(!ride("New", 0).accepts_alerts(7200));
    }

    #[test]
    fn snapshot_drops_half_known_places() {
        // A pickup with a latitude but no longitude is not a place.
        assert_eq!(ride("Accepted", 0).snapshot().pickup, None);
    }
}
