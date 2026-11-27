//! Driver safety cases: storage, and the transitions of `safety::cases`
//! applied under a row lock.
//!
//! Every change to a case locks it inside a READ COMMITTED transaction and
//! appends a timeline event in the same one, as `queries::safety` does for
//! riders. Submissions are serialised per driver by an advisory lock, so a
//! double tap, a retry and a replay after a restart all find the first one's
//! row and return the same receipt.
//!
//! Free text reaches this module already encrypted ([`Sealed`]).

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DatabaseTransaction, FromQueryResult, Value};
use serde::Serialize;
use utils::gen_strings::ulid_string;
use uuid::Uuid;

use super::safety::{conflict, db_err, read_committed, stmt};
use crate::safety::AgentAction;
use crate::safety::cases::{
    CaseKind, CaseOutcome, CaseSnapshot, CaseStatus, DELAYED_AFTER_S,
    ReportCategory, Severity, TriggerTime, on_ack, on_investigate, on_reopen,
    on_resolve, reference_of,
};

/// Presses after this many on one SOS still get their receipt, but add
/// nothing to the case: they say nothing the first hundred did not.
const MAX_SUBMISSIONS_PER_CASE: i64 = 100;

/// An on-trip ride untouched for longer than this is a stuck row, not a trip.
const ACTIVE_RIDE_MAX_IDLE_HOURS: i32 = 12;

/// How long the case's least delayed press or report sat on the phone.
///
/// Not the first one's wait: a driver whose old SOS came in hours late and who
/// presses again now is in danger now.
const WAITED_S: &str = "GREATEST(0, COALESCE( \
    (SELECT MIN(EXTRACT(EPOCH FROM (s.received_at - s.triggered_at))) \
     FROM safety_submissions s \
     WHERE s.case_id = safety_cases.id AND s.kind <> 'details'), \
    EXTRACT(EPOCH FROM (received_at - triggered_at))))::int8";

const CASE_COLUMNS: &str = "id, reference, kind, category, severity, status, \
    reporter_id, ride_id, snapshot, triggered_at, received_at, delayed, \
    driver_safe_at, is_drill, assigned_admin, assigned_name, \
    acknowledged_at, escalation_level, escalated_at, escalation_reason, \
    outcome, police_reference, resolved_at, reopen_count, opened_at, \
    legal_hold, created_at, updated_at";

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct CaseRow {
    pub id: String,
    pub reference: String,
    pub kind: String,
    pub category: String,
    pub severity: String,
    pub status: String,
    pub reporter_id: String,
    pub ride_id: Option<String>,
    pub snapshot: serde_json::Value,
    pub triggered_at: DateTime<FixedOffset>,
    pub received_at: DateTime<FixedOffset>,
    pub delayed: bool,
    pub driver_safe_at: Option<DateTime<FixedOffset>>,
    pub is_drill: bool,
    pub assigned_admin: Option<String>,
    pub assigned_name: Option<String>,
    pub acknowledged_at: Option<DateTime<FixedOffset>>,
    pub escalation_level: i16,
    pub escalated_at: Option<DateTime<FixedOffset>>,
    pub escalation_reason: Option<String>,
    pub outcome: Option<String>,
    pub police_reference: Option<String>,
    pub resolved_at: Option<DateTime<FixedOffset>>,
    pub reopen_count: i32,
    pub opened_at: DateTime<FixedOffset>,
    pub legal_hold: bool,
    pub created_at: DateTime<FixedOffset>,
    pub updated_at: DateTime<FixedOffset>,
}

impl CaseRow {
    /// The CHECK constraints make an unknown word impossible, so failing to
    /// parse is a corrupted row.
    pub fn status(&self) -> Result<CaseStatus, AppError> {
        self.status.parse().map_err(AppError::InternalError)
    }

    pub fn is_critical(&self) -> bool {
        self.severity == Severity::Critical.as_str()
    }

    /// Seconds it waited on the phone before reaching us.
    pub fn waited_s(&self) -> i64 {
        (self.received_at - self.triggered_at).num_seconds().max(0)
    }
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct CaseEventRow {
    pub id: i64,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub kind: String,
    pub data: Option<serde_json::Value>,
    pub created_at: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct CaseLocationRow {
    pub lat: f64,
    pub lng: f64,
    pub accuracy_m: Option<f32>,
    /// `None`: the phone did not say when it took the fix.
    pub sampled_at: Option<DateTime<FixedOffset>>,
    pub received_at: DateTime<FixedOffset>,
}

/// Text encrypted under KMS, as stored.
#[derive(Debug, Clone)]
pub struct Sealed {
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct StatementRow {
    pub id: i64,
    pub author_type: String,
    pub author_id: String,
    pub purpose: String,
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
    pub created_at: DateTime<FixedOffset>,
}

/// A position from the phone, its sample time already corrected for the
/// phone's clock (see `api::driver_safety`).
#[derive(Debug, Clone, Copy)]
pub struct Fix {
    pub lat: f64,
    pub lng: f64,
    pub accuracy_m: Option<f32>,
    pub sampled_at: Option<DateTime<FixedOffset>>,
}

/// One press or form, sent once or many times.
#[derive(Debug, Clone)]
pub struct Submission<'a> {
    pub reporter_id: &'a str,
    pub submission_id: Uuid,
    pub trigger: TriggerTime,
    pub location: Option<Fix>,
    /// How many times the app tried, for the delivery metrics.
    pub attempts: i32,
}

#[derive(Debug, Clone)]
pub struct Receipt {
    pub case: CaseRow,
    /// Nothing was written: this submission had already arrived.
    pub duplicate: bool,
    /// A new paging round begins with this one.
    pub opened: bool,
}

/// A trip the driver was on, and what the snapshot needs from it.
#[derive(Debug, Clone, FromQueryResult)]
pub struct DriverRide {
    pub ride_id: String,
    pub ride_status: String,
    pub rider_first: Option<String>,
    pub pickup: Option<String>,
    pub dropoff: Option<String>,
}

/// A trip the driver can report on.
#[derive(Debug, Clone, FromQueryResult, Serialize)]
pub struct DriverTrip {
    pub ride_id: String,
    pub status: String,
    pub pickup: Option<String>,
    pub dropoff: Option<String>,
    pub updated_at: DateTime<FixedOffset>,
}

#[derive(Debug, FromQueryResult)]
struct DriverDetails {
    first_name: String,
    last_name: Option<String>,
    plate: Option<String>,
    colour: Option<String>,
    make: Option<String>,
    model: Option<String>,
    vehicle_type: Option<String>,
}

/// `None` when the caller is not a driver. Tokens carry no role, so this is
/// what keeps a rider's token out.
pub async fn driver_snapshot(
    db: &Database,
    driver_id: &str,
    ride: Option<&DriverRide>,
) -> Result<Option<CaseSnapshot>, AppError> {
    let row = DriverDetails::find_by_statement(stmt(
        "SELECT p.first_name, p.last_name, v.plate_number AS plate, \
            v.color AS colour, v.make, v.model, v.vehicle_type \
         FROM driver d JOIN profile p ON p.id = d.id \
         LEFT JOIN LATERAL ( \
            SELECT plate_number, color, make, model, vehicle_type \
            FROM vehicle WHERE driver_id = d.id \
            ORDER BY updated_at DESC NULLS LAST LIMIT 1 \
         ) v ON TRUE \
         WHERE d.id = $1",
        vec![driver_id.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)?;
    Ok(row.map(|d| {
        let vehicle = [d.colour, d.make, d.model]
            .into_iter()
            .flatten()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        CaseSnapshot {
            driver_name: format!(
                "{} {}",
                d.first_name,
                d.last_name.unwrap_or_default()
            )
            .trim()
            .to_string(),
            plate: d.plate,
            vehicle: Some(vehicle).filter(|v| !v.is_empty()),
            vehicle_type: d.vehicle_type,
            ride_status: ride.map(|r| r.ride_status.clone()),
            rider_name: ride.and_then(|r| r.rider_first.clone()),
            pickup: ride.and_then(|r| r.pickup.clone()),
            dropoff: ride.and_then(|r| r.dropoff.clone()),
        }
    }))
}

const RIDE_SELECT: &str = "SELECT rr.id AS ride_id, \
        rr.request_status::text AS ride_status, rp.first_name AS rider_first, \
        COALESCE(fl.building, fl.street, fl.road, fl.area, fl.city) AS pickup, \
        COALESCE(tl.building, tl.street, tl.road, tl.area, tl.city) AS dropoff \
     FROM ride_requests rr \
     LEFT JOIN profile rp ON rp.id = rr.customer_id \
     LEFT JOIN location fl ON fl.id = rr.from_location_id \
     LEFT JOIN location tl ON tl.id = rr.to_location_id";

/// The ride, only if this driver was assigned to it.
pub async fn driver_ride(
    db: &Database,
    driver_id: &str,
    ride_id: &str,
) -> Result<Option<DriverRide>, AppError> {
    DriverRide::find_by_statement(stmt(
        &format!("{RIDE_SELECT} WHERE rr.id = $1 AND rr.driver_id = $2"),
        vec![ride_id.into(), driver_id.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)
}

/// The trip the driver is on right now, if any.
pub async fn current_ride(
    db: &Database,
    driver_id: &str,
) -> Result<Option<DriverRide>, AppError> {
    DriverRide::find_by_statement(stmt(
        &format!(
            "{RIDE_SELECT} WHERE rr.driver_id = $1 \
               AND rr.request_status IN ('Accepted', 'Arrived', 'Inprogress') \
               AND rr.updated_at > NOW() - make_interval(hours => $2) \
             ORDER BY rr.updated_at DESC LIMIT 1"
        ),
        vec![driver_id.into(), ACTIVE_RIDE_MAX_IDLE_HOURS.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)
}

/// Trips from the last `days` days, cancelled ones included: those never
/// reach the earnings history, and are where a threat is most likely.
pub async fn recent_trips(
    db: &Database,
    driver_id: &str,
    days: i32,
) -> Result<Vec<DriverTrip>, AppError> {
    DriverTrip::find_by_statement(stmt(
        "SELECT rr.id AS ride_id, rr.request_status::text AS status, \
            COALESCE(fl.building, fl.street, fl.road, fl.area, fl.city) AS pickup, \
            COALESCE(tl.building, tl.street, tl.road, tl.area, tl.city) AS dropoff, \
            rr.updated_at \
         FROM ride_requests rr \
         LEFT JOIN location fl ON fl.id = rr.from_location_id \
         LEFT JOIN location tl ON tl.id = rr.to_location_id \
         WHERE rr.driver_id = $1 \
           AND rr.request_status IN \
               ('Accepted', 'Arrived', 'Inprogress', 'Completed', 'Canceled') \
           AND rr.updated_at > NOW() - make_interval(days => $2) \
         ORDER BY rr.updated_at DESC LIMIT 50",
        vec![driver_id.into(), days.into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

// ── Inside a transaction ────────────────────────────────────────────────────

async fn lock_reporter(
    tx: &DatabaseTransaction,
    reporter_id: &str,
) -> Result<(), AppError> {
    tx.execute(stmt(
        "SELECT pg_advisory_xact_lock(hashtextextended('safety:' || $1, 0))",
        vec![reporter_id.into()],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn one_case(
    conn: &impl ConnectionTrait,
    tail: &str,
    values: Vec<Value>,
) -> Result<Option<CaseRow>, AppError> {
    CaseRow::find_by_statement(stmt(
        &format!("SELECT {CASE_COLUMNS} FROM safety_cases {tail}"),
        values,
    ))
    .one(conn)
    .await
    .map_err(db_err)
}

async fn earlier(
    tx: &DatabaseTransaction,
    sub: &Submission<'_>,
) -> Result<Option<CaseRow>, AppError> {
    one_case(
        tx,
        "WHERE id = (SELECT case_id FROM safety_submissions \
                     WHERE reporter_id = $1 AND submission_id = $2)",
        vec![sub.reporter_id.into(), sub.submission_id.into()],
    )
    .await
}

async fn insert_submission(
    tx: &DatabaseTransaction,
    sub: &Submission<'_>,
    case_id: &str,
    kind: &str,
) -> Result<(), AppError> {
    tx.execute(stmt(
        "INSERT INTO safety_submissions \
         (reporter_id, submission_id, case_id, kind, triggered_at) \
         VALUES ($1, $2, $3, $4, $5)",
        vec![
            sub.reporter_id.into(),
            sub.submission_id.into(),
            case_id.into(),
            kind.into(),
            sub.trigger.at.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn event(
    conn: &impl ConnectionTrait,
    case_id: &str,
    actor_type: &str,
    actor_id: &str,
    kind: &str,
    data: serde_json::Value,
) -> Result<(), AppError> {
    conn.execute(stmt(
        "INSERT INTO safety_case_events \
         (case_id, actor_type, actor_id, kind, data) \
         VALUES ($1, $2, $3, $4, $5)",
        vec![
            case_id.into(),
            actor_type.into(),
            Some(actor_id).filter(|a| !a.is_empty()).map(str::to_owned).into(),
            kind.into(),
            data.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn insert_fix(
    conn: &impl ConnectionTrait,
    case_id: &str,
    fix: &Fix,
) -> Result<(), AppError> {
    conn.execute(stmt(
        "INSERT INTO safety_case_locations \
         (case_id, lat, lng, accuracy_m, sampled_at) \
         VALUES ($1, $2, $3, $4, $5)",
        vec![
            case_id.into(),
            fix.lat.into(),
            fix.lng.into(),
            fix.accuracy_m.into(),
            fix.sampled_at.into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn insert_statement(
    conn: &impl ConnectionTrait,
    case_id: &str,
    author: (&str, &str),
    purpose: &str,
    text: &Sealed,
) -> Result<(), AppError> {
    conn.execute(stmt(
        "INSERT INTO safety_case_statements \
         (case_id, author_type, author_id, purpose, ciphertext, nonce, \
          encrypted_key) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        vec![
            case_id.into(),
            author.0.into(),
            author.1.into(),
            purpose.into(),
            text.ciphertext.clone().into(),
            text.nonce.clone().into(),
            text.encrypted_key.clone().into(),
        ],
    ))
    .await
    .map_err(db_err)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_case(
    tx: &DatabaseTransaction,
    sub: &Submission<'_>,
    kind: CaseKind,
    category: &str,
    severity: Severity,
    ride_id: Option<&str>,
    snapshot: &CaseSnapshot,
) -> Result<CaseRow, AppError> {
    let id = ulid_string();
    let snapshot = serde_json::to_value(snapshot)
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    CaseRow::find_by_statement(stmt(
        &format!(
            "INSERT INTO safety_cases \
             (id, reference, kind, category, severity, reporter_id, ride_id, \
              snapshot, triggered_at, delayed) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             RETURNING {CASE_COLUMNS}"
        ),
        vec![
            id.clone().into(),
            reference_of(&id).into(),
            kind.as_str().into(),
            category.into(),
            severity.as_str().into(),
            sub.reporter_id.into(),
            ride_id.map(str::to_owned).into(),
            snapshot.into(),
            sub.trigger.at.into(),
            sub.trigger.delayed.into(),
        ],
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| AppError::InternalError("insert returned no case".into()))
}

/// Updates a case ($1 is its id) and returns the new row.
async fn update_case(
    tx: &DatabaseTransaction,
    set_sql: &str,
    values: Vec<Value>,
) -> Result<CaseRow, AppError> {
    CaseRow::find_by_statement(stmt(
        &format!(
            "UPDATE safety_cases SET {set_sql}, updated_at = NOW() \
             WHERE id = $1 RETURNING {CASE_COLUMNS}"
        ),
        values,
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .ok_or_else(|| AppError::NotFound("Case not found".into()))
}

fn submitted(
    sub: &Submission<'_>,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut data = serde_json::json!({
        "triggered_at": sub.trigger.at,
        "delayed": sub.trigger.delayed,
        "attempts": sub.attempts,
        "has_location": sub.location.is_some(),
    });
    if let (Some(d), serde_json::Value::Object(extra)) =
        (data.as_object_mut(), extra)
    {
        d.extend(extra);
    }
    data
}

// ── What a driver does ──────────────────────────────────────────────────────

/// `ride_claim_refused`: the app named a trip this driver was not on. An SOS
/// is never refused for it; the trip is left off and the mismatch recorded.
pub async fn submit_sos(
    db: &Database,
    sub: Submission<'_>,
    ride_id: Option<&str>,
    ride_claim_refused: bool,
    snapshot: &CaseSnapshot,
) -> Result<Receipt, AppError> {
    let (sub, ride_id, snapshot) =
        (sub.clone(), ride_id.map(str::to_owned), snapshot.clone());
    read_committed(db, |tx| async move {
        let result = async {
            lock_reporter(&tx, sub.reporter_id).await?;
            if let Some(case) = earlier(&tx, &sub).await? {
                return Ok(Receipt {
                    case,
                    duplicate: true,
                    opened: false,
                });
            }
            let open = one_case(
                &tx,
                "WHERE reporter_id = $1 AND kind = 'sos' \
                   AND status <> 'resolved' FOR UPDATE",
                vec![sub.reporter_id.into()],
            )
            .await?;
            let Some(open) = open else {
                let case = insert_case(
                    &tx,
                    &sub,
                    CaseKind::Sos,
                    "sos",
                    Severity::Critical,
                    ride_id.as_deref(),
                    &snapshot,
                )
                .await?;
                insert_submission(&tx, &sub, &case.id, "sos").await?;
                event(
                    &tx,
                    &case.id,
                    "driver",
                    sub.reporter_id,
                    "sos",
                    submitted(
                        &sub,
                        serde_json::json!({
                            "effect": "opened",
                            "ride_claim_refused": ride_claim_refused,
                        }),
                    ),
                )
                .await?;
                if let Some(fix) = &sub.location {
                    insert_fix(&tx, &case.id, fix).await?;
                }
                return Ok(Receipt {
                    case,
                    duplicate: false,
                    opened: true,
                });
            };

            let fresher = fresher_press(&tx, &open, &sub).await?;
            if fresher.is_none()
                && submissions_of(&tx, &open.id).await?
                    >= MAX_SUBMISSIONS_PER_CASE
            {
                return Ok(Receipt {
                    case: open,
                    duplicate: true,
                    opened: false,
                });
            }
            // They had said they were safe, and now need help again: start
            // over, unassigned, and page everyone.
            let again = open.driver_safe_at.is_some();
            // Only ever late until now, and nobody rung: the clock that
            // brings in the next tiers starts with this press.
            let restart = again || fresher == Some(Fresher::NeverPaged);
            let case = update_case(
                &tx,
                "ride_id = COALESCE(ride_id, $2), \
                 status = CASE WHEN $3 THEN 'new' ELSE status END, \
                 acknowledged_at = CASE WHEN $3 THEN NULL ELSE acknowledged_at END, \
                 assigned_admin = CASE WHEN $3 THEN NULL ELSE assigned_admin END, \
                 assigned_name = CASE WHEN $3 THEN NULL ELSE assigned_name END, \
                 opened_at = CASE WHEN $4 THEN NOW() ELSE opened_at END, \
                 reopen_count = reopen_count + CASE WHEN $3 THEN 1 ELSE 0 END, \
                 driver_safe_at = NULL",
                vec![
                    open.id.clone().into(),
                    ride_id.clone().into(),
                    again.into(),
                    restart.into(),
                ],
            )
            .await?;
            insert_submission(&tx, &sub, &case.id, "sos").await?;
            event(
                &tx,
                &case.id,
                "driver",
                sub.reporter_id,
                "sos",
                submitted(
                    &sub,
                    serde_json::json!({
                        "effect": if again { "reopened" } else { "recorded" },
                        "ride_claim_refused": ride_claim_refused,
                    }),
                ),
            )
            .await?;
            if let Some(fix) = &sub.location {
                insert_fix(&tx, &case.id, fix).await?;
            }
            Ok(Receipt {
                case,
                duplicate: false,
                opened: again || fresher.is_some(),
            })
        }
        .await;
        (tx, result)
    })
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fresher {
    NeverPaged,
    AlreadyPaged,
}

/// Whether this press is more recent news than anything an unacknowledged
/// late case holds, which may make it one that pages.
async fn fresher_press(
    tx: &DatabaseTransaction,
    open: &CaseRow,
    sub: &Submission<'_>,
) -> Result<Option<Fresher>, AppError> {
    #[derive(FromQueryResult)]
    struct Row {
        waited_s: i64,
        paged: bool,
    }
    if open.acknowledged_at.is_some() {
        return Ok(None);
    }
    let Some(row) = Row::find_by_statement(stmt(
        &format!(
            "SELECT {WAITED_S} AS waited_s, EXISTS ( \
                SELECT 1 FROM safety_case_events e \
                WHERE e.case_id = safety_cases.id \
                  AND e.kind IN ('paged', 'page_failed') \
                  AND (e.data->>'round')::int4 = reopen_count) AS paged \
             FROM safety_cases WHERE id = $1"
        ),
        vec![open.id.clone().into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    else {
        return Ok(None);
    };
    let waited_s = (Utc::now() - sub.trigger.at.to_utc()).num_seconds().max(0);
    let was_late = row.waited_s > DELAYED_AFTER_S;
    Ok(
        (was_late && waited_s < row.waited_s).then_some(if row.paged {
            Fresher::AlreadyPaged
        } else {
            Fresher::NeverPaged
        }),
    )
}

async fn submissions_of(
    tx: &DatabaseTransaction,
    case_id: &str,
) -> Result<i64, AppError> {
    #[derive(FromQueryResult)]
    struct Count {
        n: i64,
    }
    Ok(Count::find_by_statement(stmt(
        "SELECT COUNT(*) AS n FROM safety_submissions WHERE case_id = $1",
        vec![case_id.into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .map_or(0, |c| c.n))
}

pub async fn submit_report(
    db: &Database,
    sub: Submission<'_>,
    category: ReportCategory,
    severity: Severity,
    ride_id: Option<&str>,
    snapshot: &CaseSnapshot,
    text: Option<Sealed>,
) -> Result<Receipt, AppError> {
    let (ride_id, snapshot) = (ride_id.map(str::to_owned), snapshot.clone());
    read_committed(db, |tx| async move {
        let result = async {
            lock_reporter(&tx, sub.reporter_id).await?;
            if let Some(case) = earlier(&tx, &sub).await? {
                return Ok(Receipt {
                    case,
                    duplicate: true,
                    opened: false,
                });
            }
            let case = insert_case(
                &tx,
                &sub,
                CaseKind::Report,
                category.as_str(),
                severity,
                ride_id.as_deref(),
                &snapshot,
            )
            .await?;
            insert_submission(&tx, &sub, &case.id, "report").await?;
            if let Some(text) = &text {
                insert_statement(
                    &tx,
                    &case.id,
                    ("driver", sub.reporter_id),
                    "report",
                    text,
                )
                .await?;
            }
            if let Some(fix) = &sub.location {
                insert_fix(&tx, &case.id, fix).await?;
            }
            event(
                &tx,
                &case.id,
                "driver",
                sub.reporter_id,
                "report",
                submitted(
                    &sub,
                    serde_json::json!({ "has_text": text.is_some() }),
                ),
            )
            .await?;
            Ok(Receipt {
                case,
                duplicate: false,
                opened: severity == Severity::Critical,
            })
        }
        .await;
        (tx, result)
    })
    .await
}

/// `None` when the case is not this driver's. A closed case still takes
/// details, and shows up for review again (`has_new_details`).
pub async fn add_details(
    db: &Database,
    sub: Submission<'_>,
    case_id: &str,
    text: Sealed,
) -> Result<Option<Receipt>, AppError> {
    let case_id = case_id.to_owned();
    read_committed(db, |tx| async move {
        let result = async {
            lock_reporter(&tx, sub.reporter_id).await?;
            let Some(case) = one_case(
                &tx,
                "WHERE id = $1 AND reporter_id = $2 FOR UPDATE",
                vec![case_id.clone().into(), sub.reporter_id.into()],
            )
            .await?
            else {
                return Ok(None);
            };
            if earlier(&tx, &sub).await?.is_some()
                || submissions_of(&tx, &case.id).await?
                    >= MAX_SUBMISSIONS_PER_CASE
            {
                return Ok(Some(Receipt {
                    case,
                    duplicate: true,
                    opened: false,
                }));
            }
            insert_submission(&tx, &sub, &case.id, "details").await?;
            insert_statement(
                &tx,
                &case.id,
                ("driver", sub.reporter_id),
                "details",
                &text,
            )
            .await?;
            event(
                &tx,
                &case.id,
                "driver",
                sub.reporter_id,
                "details",
                submitted(&sub, serde_json::json!({})),
            )
            .await?;
            let case =
                update_case(&tx, "id = id", vec![case.id.into()]).await?;
            Ok(Some(Receipt {
                case,
                duplicate: false,
                opened: false,
            }))
        }
        .await;
        (tx, result)
    })
    .await
}

/// A position while an SOS is open. `false` when there is no such case.
pub async fn add_location(
    db: &Database,
    reporter_id: &str,
    case_id: &str,
    fix: &Fix,
) -> Result<bool, AppError> {
    let Some(case) = my_case(db, reporter_id, case_id).await? else {
        return Ok(false);
    };
    if case.kind == CaseKind::Sos.as_str()
        && case.status()? != CaseStatus::Resolved
    {
        insert_fix(db.conn(), case_id, fix).await?;
    }
    Ok(true)
}

/// Whether the driver pressed SOS after the press `sos`.
///
/// Both later by the corrected press time AND received later: an old press
/// can arrive after a newer one, and press times carry network jitter. An id
/// that is not on the case says nothing, as if none had been sent.
async fn pressed_since(
    tx: &DatabaseTransaction,
    reporter_id: &str,
    case_id: &str,
    sos: Uuid,
) -> Result<bool, AppError> {
    #[derive(FromQueryResult)]
    struct Row {
        newer: bool,
    }
    Ok(Row::find_by_statement(stmt(
        "SELECT EXISTS ( \
            SELECT 1 FROM safety_submissions a \
            JOIN safety_submissions n ON n.case_id = a.case_id \
            WHERE a.reporter_id = $1 AND a.case_id = $2 \
              AND a.submission_id = $3 AND a.kind = 'sos' \
              AND n.kind = 'sos' AND n.triggered_at > a.triggered_at \
              AND n.received_at > a.received_at) AS newer",
        vec![reporter_id.into(), case_id.into(), sos.into()],
    ))
    .one(tx)
    .await
    .map_err(db_err)?
    .is_some_and(|r| r.newer))
}

/// "I'm safe". Recorded, shown to the agent, and never closes the case or
/// stops an unacknowledged one from paging.
///
/// `answers` is the SOS it was said in answer to. If the driver has pressed
/// again since, it is an old "safe" arriving late, and changes nothing.
pub async fn mark_safe(
    db: &Database,
    reporter_id: &str,
    case_id: &str,
    answers: Option<Uuid>,
) -> Result<Option<CaseRow>, AppError> {
    let (reporter_id, case_id) = (reporter_id.to_owned(), case_id.to_owned());
    read_committed(db, |tx| async move {
        let result = async {
            let Some(case) = one_case(
                &tx,
                "WHERE id = $1 AND reporter_id = $2 FOR UPDATE",
                vec![case_id.clone().into(), reporter_id.clone().into()],
            )
            .await?
            else {
                return Ok(None);
            };
            if case.status()? == CaseStatus::Resolved
                || case.driver_safe_at.is_some()
            {
                return Ok(Some(case));
            }
            if let Some(sos) = answers
                && pressed_since(&tx, &reporter_id, &case_id, sos).await?
            {
                return Ok(Some(case));
            }
            let case = update_case(
                &tx,
                "driver_safe_at = NOW()",
                vec![case_id.clone().into()],
            )
            .await?;
            event(
                &tx,
                &case_id,
                "driver",
                &reporter_id,
                "driver_safe",
                serde_json::json!({}),
            )
            .await?;
            Ok(Some(case))
        }
        .await;
        (tx, result)
    })
    .await
}

pub async fn my_case(
    db: &Database,
    reporter_id: &str,
    case_id: &str,
) -> Result<Option<CaseRow>, AppError> {
    one_case(
        db.conn(),
        "WHERE id = $1 AND reporter_id = $2",
        vec![case_id.into(), reporter_id.into()],
    )
    .await
}

pub async fn my_cases(
    db: &Database,
    reporter_id: &str,
) -> Result<Vec<CaseRow>, AppError> {
    CaseRow::find_by_statement(stmt(
        &format!(
            "SELECT {CASE_COLUMNS} FROM safety_cases WHERE reporter_id = $1 \
             ORDER BY received_at DESC LIMIT 50"
        ),
        vec![reporter_id.into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

// ── What an agent does ──────────────────────────────────────────────────────

/// A case in the queue.
#[derive(Debug, Clone, Serialize)]
pub struct QueuedCase {
    #[serde(flatten)]
    pub case: CaseRow,
    /// The driver added something after it was resolved.
    pub has_new_details: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CaseFilter {
    /// Open cases, plus closed ones with something new on them.
    pub live: bool,
    pub status: Option<CaseStatus>,
    pub kind: Option<CaseKind>,
    pub severity: Option<Severity>,
    pub include_drills: bool,
    pub limit: u64,
}

const NEW_DETAILS: &str = "(status = 'resolved' AND EXISTS ( \
    SELECT 1 FROM safety_case_events e \
    WHERE e.case_id = safety_cases.id AND e.kind = 'details' \
      AND e.created_at > safety_cases.resolved_at))";

pub async fn list(
    db: &Database,
    f: &CaseFilter,
) -> Result<Vec<QueuedCase>, AppError> {
    #[derive(FromQueryResult)]
    struct Flag {
        has_new_details: bool,
    }
    let rows = db
        .conn()
        .query_all(stmt(
            &format!(
                "SELECT {CASE_COLUMNS}, {NEW_DETAILS} AS has_new_details \
                 FROM safety_cases \
                 WHERE (NOT $1 OR status <> 'resolved' OR {NEW_DETAILS}) \
                   AND ($2::text IS NULL OR status = $2) \
                   AND ($3::text IS NULL OR kind = $3) \
                   AND ($4::text IS NULL OR severity = $4) \
                   AND ($5 OR NOT is_drill) \
                 ORDER BY (status = 'resolved'), (status <> 'new'), \
                   CASE severity WHEN 'critical' THEN 0 WHEN 'high' THEN 1 \
                        ELSE 2 END, \
                   opened_at DESC \
                 LIMIT $6"
            ),
            vec![
                f.live.into(),
                f.status.map(|s| s.as_str().to_owned()).into(),
                f.kind.map(|s| s.as_str().to_owned()).into(),
                f.severity.map(|s| s.as_str().to_owned()).into(),
                f.include_drills.into(),
                (f.limit.clamp(1, 500) as i64).into(),
            ],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|r| {
            Ok(QueuedCase {
                case: CaseRow::from_query_result(r, "").map_err(db_err)?,
                has_new_details: Flag::from_query_result(r, "")
                    .map_err(db_err)?
                    .has_new_details,
            })
        })
        .collect()
}

pub async fn get(db: &Database, id: &str) -> Result<Option<CaseRow>, AppError> {
    one_case(db.conn(), "WHERE id = $1", vec![id.into()]).await
}

pub async fn events(
    db: &Database,
    id: &str,
) -> Result<Vec<CaseEventRow>, AppError> {
    CaseEventRow::find_by_statement(stmt(
        "SELECT id, actor_type, actor_id, kind, data, created_at \
         FROM safety_case_events WHERE case_id = $1 ORDER BY id",
        vec![id.into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

pub async fn statements(
    db: &Database,
    id: &str,
) -> Result<Vec<StatementRow>, AppError> {
    StatementRow::find_by_statement(stmt(
        "SELECT id, author_type, author_id, purpose, ciphertext, nonce, \
            encrypted_key, created_at \
         FROM safety_case_statements WHERE case_id = $1 ORDER BY id",
        vec![id.into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

/// The latest fixes, newest first.
pub async fn locations(
    db: &Database,
    id: &str,
    limit: u64,
) -> Result<Vec<CaseLocationRow>, AppError> {
    CaseLocationRow::find_by_statement(stmt(
        "SELECT lat, lng, accuracy_m, sampled_at, received_at \
         FROM safety_case_locations WHERE case_id = $1 \
         ORDER BY COALESCE(sampled_at, received_at) DESC, id DESC LIMIT $2",
        vec![id.into(), (limit as i64).into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

/// One agent action: lock, decide, write, record.
async fn change<D>(
    db: &Database,
    id: &str,
    actor: &str,
    kind: &'static str,
    decide: D,
) -> Result<(CaseStatus, CaseRow), AppError>
where
    D: FnOnce(
            &CaseRow,
        ) -> Result<
            (&'static str, Vec<Value>, serde_json::Value),
            AppError,
        > + Send,
{
    let (id, actor) = (id.to_owned(), actor.to_owned());
    read_committed(db, |tx| async move {
        let result = async {
            let row = one_case(
                &tx,
                "WHERE id = $1 FOR UPDATE",
                vec![id.clone().into()],
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Case not found".into()))?;
            let from = row.status()?;
            let (set_sql, mut values, data) = decide(&row)?;
            values.insert(0, id.clone().into());
            let row = update_case(&tx, set_sql, values).await?;
            event(&tx, &id, "admin", &actor, kind, data).await?;
            Ok((from, row))
        }
        .await;
        (tx, result)
    })
    .await
}

pub async fn ack(
    db: &Database,
    id: &str,
    actor: &str,
    name: Option<&str>,
) -> Result<(CaseStatus, CaseRow), AppError> {
    let name = clean(name, 80);
    let owner = actor.to_owned();
    change(db, id, actor, "ack", move |row| {
        let from = row.status()?;
        let to = on_ack(from).map_err(conflict)?;
        Ok((
            "status = $2, assigned_admin = $3, \
             assigned_name = $4, \
             acknowledged_at = COALESCE(acknowledged_at, NOW())",
            vec![to.as_str().into(), owner.into(), name.clone().into()],
            serde_json::json!({ "from": from, "display_name": name }),
        ))
    })
    .await
}

/// Hands the case to someone. It is not acknowledged until they take it, so
/// an unacknowledged one keeps escalating.
pub async fn assign(
    db: &Database,
    id: &str,
    actor: &str,
    to_admin: &str,
    to_name: Option<&str>,
) -> Result<CaseRow, AppError> {
    let (to_admin, to_name) = (to_admin.to_owned(), clean(to_name, 80));
    change(db, id, actor, "assigned", move |row| {
        if row.status()? == CaseStatus::Resolved {
            return Err(AppError::Conflict(
                "cannot assign a case that is resolved".into(),
            ));
        }
        Ok((
            "assigned_admin = $2, assigned_name = $3",
            vec![to_admin.clone().into(), to_name.clone().into()],
            serde_json::json!({
                "from": row.assigned_admin, "to": to_admin, "name": to_name,
            }),
        ))
    })
    .await
    .map(|(_, row)| row)
}

pub async fn investigate(
    db: &Database,
    id: &str,
    actor: &str,
) -> Result<(CaseStatus, CaseRow), AppError> {
    let owner = actor.to_owned();
    change(db, id, actor, "investigating", move |row| {
        let from = row.status()?;
        let to = on_investigate(from).map_err(conflict)?;
        Ok((
            "status = $2, assigned_admin = COALESCE(assigned_admin, $3), \
             acknowledged_at = COALESCE(acknowledged_at, NOW())",
            vec![to.as_str().into(), owner.into()],
            serde_json::json!({ "from": from }),
        ))
    })
    .await
}

/// Something an agent did (called the driver, the police...). Implies they
/// are investigating.
pub async fn action(
    db: &Database,
    id: &str,
    actor: &str,
    what: AgentAction,
    reference: Option<&str>,
) -> Result<(CaseStatus, CaseRow), AppError> {
    let reference = reference_text(reference)?;
    let owner = actor.to_owned();
    change(db, id, actor, "action", move |row| {
        let to = on_investigate(row.status()?).map_err(conflict)?;
        let police = (what == AgentAction::CalledPolice)
            .then(|| reference.clone())
            .flatten();
        Ok((
            "status = $2, assigned_admin = COALESCE(assigned_admin, $3), \
             acknowledged_at = COALESCE(acknowledged_at, NOW()), \
             police_reference = COALESCE($4, police_reference)",
            vec![to.as_str().into(), owner.into(), police.into()],
            serde_json::json!({
                "action": what.as_str(), "reference": reference,
            }),
        ))
    })
    .await
}

pub async fn note(
    db: &Database,
    id: &str,
    actor: &str,
    text: Sealed,
) -> Result<CaseRow, AppError> {
    let (case_id, author) = (id.to_owned(), actor.to_owned());
    read_committed(db, |tx| async move {
        let result = async {
            // Touching the row locks it, and is a 404 if it is not there.
            let row = update_case(&tx, "id = id", vec![case_id.clone().into()])
                .await?;
            insert_statement(&tx, &case_id, ("admin", &author), "note", &text)
                .await?;
            event(
                &tx,
                &case_id,
                "admin",
                &author,
                "note",
                serde_json::json!({}),
            )
            .await?;
            Ok(row)
        }
        .await;
        (tx, result)
    })
    .await
}

/// Escalation sits beside the status and never moves it. Returns the new
/// level, which is also the tier to tell (1 to 3).
pub async fn escalate(
    db: &Database,
    id: &str,
    actor: &str,
    reason: &str,
) -> Result<CaseRow, AppError> {
    let reason = reason.trim().to_owned();
    if reason.is_empty() || reason.chars().count() > 200 {
        return Err(AppError::ValidationError(
            "An escalation reason must be 1-200 characters".into(),
        ));
    }
    change(db, id, actor, "escalated", move |row| {
        if row.status()? == CaseStatus::Resolved {
            return Err(AppError::Conflict(
                "cannot escalate a case that is resolved".into(),
            ));
        }
        let level = (row.escalation_level + 1).min(3);
        Ok((
            "escalation_level = $2, escalated_at = NOW(), \
             escalation_reason = $3",
            vec![level.into(), reason.clone().into()],
            // The reason is staff text: it stays on the row, where the
            // retention job can clear it, and off the timeline.
            serde_json::json!({ "level": level }),
        ))
    })
    .await
    .map(|(_, row)| row)
}

/// Escalation by the clock. `true` when it moved the level.
pub async fn escalate_to(
    db: &Database,
    id: &str,
    level: i16,
    reason: &str,
) -> Result<bool, AppError> {
    let done = db
        .conn()
        .execute(stmt(
            "WITH up AS ( \
                UPDATE safety_cases SET escalation_level = $2, \
                    escalated_at = NOW(), escalation_reason = $3, \
                    updated_at = NOW() \
                WHERE id = $1 AND status <> 'resolved' \
                  AND escalation_level < $2 RETURNING id) \
             INSERT INTO safety_case_events \
                (case_id, actor_type, kind, data) \
             SELECT id, 'system', 'escalated', \
                jsonb_build_object('level', $2::int, 'auto', TRUE) FROM up",
            vec![id.into(), level.into(), reason.into()],
        ))
        .await
        .map_err(db_err)?;
    Ok(done.rows_affected() == 1)
}

pub async fn resolve(
    db: &Database,
    id: &str,
    actor: &str,
    outcome: CaseOutcome,
    summary: Sealed,
    police_reference: Option<&str>,
) -> Result<CaseRow, AppError> {
    let police = reference_text(police_reference)?;
    let (case_id, author) = (id.to_owned(), actor.to_owned());
    read_committed(db, |tx| async move {
        let result = async {
            let row = one_case(
                &tx,
                "WHERE id = $1 FOR UPDATE",
                vec![case_id.clone().into()],
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Case not found".into()))?;
            let from = row.status()?;
            on_resolve(from).map_err(conflict)?;
            let row = update_case(
                &tx,
                "status = 'resolved', outcome = $2, resolved_at = NOW(), \
                 assigned_admin = COALESCE(assigned_admin, $3), \
                 acknowledged_at = COALESCE(acknowledged_at, NOW()), \
                 police_reference = COALESCE($4, police_reference)",
                vec![
                    case_id.clone().into(),
                    outcome.as_str().into(),
                    author.clone().into(),
                    police.clone().into(),
                ],
            )
            .await?;
            insert_statement(
                &tx,
                &case_id,
                ("admin", &author),
                "resolution",
                &summary,
            )
            .await?;
            event(
                &tx,
                &case_id,
                "admin",
                &author,
                "resolved",
                serde_json::json!({ "from": from, "outcome": outcome }),
            )
            .await?;
            Ok(row)
        }
        .await;
        (tx, result)
    })
    .await
}

/// Back to the start of the queue, with a fresh paging round.
pub async fn reopen(
    db: &Database,
    id: &str,
    actor: &str,
) -> Result<CaseRow, AppError> {
    let (case_id, actor) = (id.to_owned(), actor.to_owned());
    read_committed(db, |tx| async move {
        let result = async {
            let row = one_case(
                &tx,
                "WHERE id = $1 FOR UPDATE",
                vec![case_id.clone().into()],
            )
            .await?
            .ok_or_else(|| AppError::NotFound("Case not found".into()))?;
            on_reopen(row.status()?).map_err(conflict)?;
            if row.kind == CaseKind::Sos.as_str() {
                // Two open SOS for one driver would break the index; the
                // newer one is where they are being helped.
                lock_reporter(&tx, &row.reporter_id).await?;
                let other = one_case(
                    &tx,
                    "WHERE reporter_id = $1 AND kind = 'sos' \
                       AND status <> 'resolved'",
                    vec![row.reporter_id.clone().into()],
                )
                .await?;
                if let Some(other) = other {
                    return Err(AppError::Conflict(format!(
                        "this driver already has an open SOS, {}",
                        other.reference
                    )));
                }
            }
            let row = update_case(
                &tx,
                "status = 'new', outcome = NULL, resolved_at = NULL, \
                 acknowledged_at = NULL, assigned_admin = NULL, \
                 assigned_name = NULL, driver_safe_at = NULL, \
                 escalation_level = 0, escalated_at = NULL, \
                 escalation_reason = NULL, \
                 reopen_count = reopen_count + 1, opened_at = NOW()",
                vec![case_id.clone().into()],
            )
            .await?;
            event(
                &tx,
                &case_id,
                "admin",
                &actor,
                "reopened",
                serde_json::json!({ "round": row.reopen_count }),
            )
            .await?;
            Ok(row)
        }
        .await;
        (tx, result)
    })
    .await
}

pub async fn set_hold(
    db: &Database,
    id: &str,
    actor: &str,
    on: bool,
) -> Result<CaseRow, AppError> {
    change(db, id, actor, "legal_hold", move |_| {
        Ok((
            "legal_hold = $2",
            vec![on.into()],
            serde_json::json!({ "on": on }),
        ))
    })
    .await
    .map(|(_, row)| row)
}

/// Records that an agent looked at something sensitive, and why.
pub async fn record_reveal(
    db: &Database,
    id: &str,
    actor: &str,
    what: &str,
) -> Result<(), AppError> {
    event(
        db.conn(),
        id,
        "admin",
        actor,
        "revealed",
        serde_json::json!({ "what": what }),
    )
    .await
}

fn clean(text: Option<&str>, max: usize) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.chars().take(max).collect())
}

fn reference_text(text: Option<&str>) -> Result<Option<String>, AppError> {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) if t.chars().count() > 64 => Err(AppError::ValidationError(
            "A reference must be at most 64 characters".into(),
        )),
        other => Ok(other.map(str::to_owned)),
    }
}

// ── What the sweep does ─────────────────────────────────────────────────────

/// An unacknowledged urgent case, with what its page says.
#[derive(Debug, Clone, FromQueryResult)]
pub struct UrgentCase {
    pub id: String,
    pub reference: String,
    pub kind: String,
    pub reopen_count: i32,
    pub open_for_s: i64,
    pub waited_s: i64,
    pub driver_says_safe: bool,
    pub escalation_level: i16,
}

pub async fn urgent_unacknowledged(
    db: &Database,
    case_id: Option<&str>,
) -> Result<Vec<UrgentCase>, AppError> {
    UrgentCase::find_by_statement(stmt(
        &format!(
            "SELECT id, reference, kind, reopen_count, escalation_level, \
                EXTRACT(EPOCH FROM (NOW() - opened_at))::int8 AS open_for_s, \
                {WAITED_S} AS waited_s, \
                driver_safe_at IS NOT NULL AS driver_says_safe \
             FROM safety_cases \
             WHERE severity = 'critical' AND status = 'new' \
               AND acknowledged_at IS NULL AND NOT is_drill \
               AND ($1::varchar IS NULL OR id = $1) \
             ORDER BY opened_at"
        ),
        vec![case_id.map(str::to_owned).into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

/// A non-urgent case nobody acknowledged in time, not yet escalated.
#[derive(Debug, Clone, FromQueryResult)]
pub struct OverdueCase {
    pub id: String,
    pub reference: String,
}

pub async fn overdue(
    db: &Database,
    high_after_s: i64,
    standard_after_s: i64,
) -> Result<Vec<OverdueCase>, AppError> {
    OverdueCase::find_by_statement(stmt(
        "SELECT id, reference FROM safety_cases \
         WHERE status = 'new' AND NOT is_drill AND escalation_level = 0 \
           AND severity IN ('high', 'standard') \
           AND opened_at <= NOW() - make_interval(secs => \
               CASE severity WHEN 'high' THEN $1::float8 ELSE $2::float8 END) \
         ORDER BY opened_at",
        vec![
            (high_after_s as f64).into(),
            (standard_after_s as f64).into(),
        ],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

/// An urgent case acknowledged and then left.
#[derive(Debug, Clone, FromQueryResult)]
pub struct StalledCase {
    pub id: String,
    pub reference: String,
    pub reopen_count: i32,
    pub idle_s: i64,
    pub reminders: i64,
    pub since_last_reminder_s: Option<i64>,
}

pub async fn stalled(
    db: &Database,
    idle_s: i64,
) -> Result<Vec<StalledCase>, AppError> {
    StalledCase::find_by_statement(stmt(
        "SELECT c.id, c.reference, c.reopen_count, \
            EXTRACT(EPOCH FROM (NOW() - a.at))::int8 AS idle_s, \
            r.n AS reminders, \
            EXTRACT(EPOCH FROM (NOW() - r.at))::int8 AS since_last_reminder_s \
         FROM safety_cases c \
         CROSS JOIN LATERAL ( \
            SELECT COALESCE(MAX(created_at), c.acknowledged_at) AS at \
            FROM safety_case_events \
            WHERE case_id = c.id AND actor_type = 'admin' \
         ) a \
         CROSS JOIN LATERAL ( \
            SELECT COUNT(*) AS n, MAX(created_at) AS at \
            FROM safety_case_events \
            WHERE case_id = c.id AND kind = 'stall_reminder' \
              AND created_at > a.at \
         ) r \
         WHERE c.severity = 'critical' \
           AND c.status IN ('acknowledged', 'investigating') \
           AND NOT c.is_drill \
           AND a.at <= NOW() - make_interval(secs => $1::float8) \
         ORDER BY a.at",
        vec![(idle_s as f64).into()],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}
