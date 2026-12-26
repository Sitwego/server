//! Storage for driver Standby (`crate::standby`): the areas, and each
//! driver's choice, areas and hours.
//!
//! Every change to a driver's choice runs under `lock_driver`, so an edit,
//! going online and going offline take effect one after another.

use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, FromQueryResult, SqlErr, Value,
};
use serde::Serialize;
use utils::gen_strings::ulid_string;

use super::safety::{db_err, read_committed, stmt};
use crate::standby::{OffReason, Slot};

#[derive(Debug, Clone, PartialEq, Serialize, FromQueryResult)]
pub struct AreaRow {
    pub id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub radius_m: i32,
    pub active: bool,
    /// Drawn from a shape (a ward or joined constituencies), which decides
    /// what it covers. Its lat, lon and radius then only summarise the shape,
    /// and saving the area leaves them as they are.
    pub shaped: bool,
    /// Drivers who chose it and have Standby on.
    pub drivers_on: i64,
}

#[derive(Debug, Clone)]
pub struct AreaInput {
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub radius_m: i32,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveArea {
    Saved(String),
    NameTaken,
    NotFound,
}

/// The areas and hours a driver chose, sorted so that two equal choices
/// compare equal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choice {
    pub enabled: bool,
    pub area_ids: Vec<String>,
    pub slots: Vec<Slot>,
}

impl Choice {
    pub fn new(
        enabled: bool,
        mut area_ids: Vec<String>,
        mut slots: Vec<Slot>,
    ) -> Self {
        area_ids.sort_unstable();
        area_ids.dedup();
        slots.sort_unstable();
        slots.dedup();
        Self {
            enabled,
            area_ids,
            slots,
        }
    }

    /// Whether there is anything to send alerts for.
    pub fn is_set_up(&self) -> bool {
        !self.area_ids.is_empty() && !self.slots.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Standby {
    pub choice: Choice,
    pub version: i32,
    /// Has turned it on at least once, or dismissed the introduction.
    pub answered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// Already exactly this; nothing was written.
    Unchanged,
    /// Someone changed it since the caller read it.
    Stale,
    /// An area that doesn't exist, or was retired before this driver chose it.
    UnknownArea,
    /// Can't be turned on during a shift.
    Online,
}

/// What is known about reaching this account's phone.
#[derive(Debug, Clone, PartialEq, Eq, FromQueryResult)]
pub struct PushState {
    pub registered: bool,
    pub permission: Option<bool>,
}

// ── Areas ────────────────────────────────────────────────────────────────

pub async fn areas(db: &Database) -> Result<Vec<AreaRow>, AppError> {
    AreaRow::find_by_statement(stmt(
        "SELECT a.id, a.name, a.lat, a.lon, a.radius_m, a.active, \
                a.shape IS NOT NULL AS shaped, \
                COUNT(d.driver_id) AS drivers_on \
         FROM standby_areas a \
         LEFT JOIN driver_standby_areas c ON c.area_id = a.id \
         LEFT JOIN driver_standby d \
             ON d.driver_id = c.driver_id AND d.enabled \
         GROUP BY a.id ORDER BY lower(a.name)",
        vec![],
    ))
    .all(db.conn())
    .await
    .map_err(db_err)
}

/// Adds an area, or changes the one with `id`.
pub async fn save_area(
    db: &Database,
    id: Option<&str>,
    area: &AreaInput,
) -> Result<SaveArea, AppError> {
    let new_id = ulid_string();
    let sql = match id {
        None => {
            "INSERT INTO standby_areas (id, name, lat, lon, radius_m, active) \
             VALUES ($1, $2, $3, $4, $5, $6)"
        }
        Some(_) => {
            // A shaped area's circle only summarises its shape.
            "UPDATE standby_areas SET name = $2, \
                 lat = CASE WHEN shape IS NULL THEN $3 ELSE lat END, \
                 lon = CASE WHEN shape IS NULL THEN $4 ELSE lon END, \
                 radius_m = CASE WHEN shape IS NULL THEN $5 ELSE radius_m END, \
                 active = $6, updated_at = NOW() \
             WHERE id = $1"
        }
    };
    let id = id.unwrap_or(&new_id);
    let result = db
        .conn()
        .execute(stmt(
            sql,
            vec![
                id.into(),
                area.name.as_str().into(),
                area.lat.into(),
                area.lon.into(),
                area.radius_m.into(),
                area.active.into(),
            ],
        ))
        .await;
    match result {
        Ok(r) if r.rows_affected() == 1 => Ok(SaveArea::Saved(id.to_owned())),
        Ok(_) => Ok(SaveArea::NotFound),
        Err(e)
            if matches!(
                e.sql_err(),
                Some(SqlErr::UniqueConstraintViolation(_))
            ) =>
        {
            Ok(SaveArea::NameTaken)
        }
        Err(e) => Err(db_err(e)),
    }
}

// ── A driver's choice ────────────────────────────────────────────────────

#[derive(FromQueryResult)]
struct Head {
    enabled: bool,
    version: i32,
    answered: bool,
}

/// Makes this transaction wait for any other change to the driver's choice.
///
/// Not a row lock: the row may not exist yet, and an `UPDATE … WHERE enabled`
/// does not wait for a concurrent change that is only now setting `enabled`.
async fn lock_driver(
    tx: &DatabaseTransaction,
    driver_id: &str,
) -> Result<(), AppError> {
    tx.execute(stmt(
        "SELECT pg_advisory_xact_lock(hashtextextended('standby:' || $1, 0))",
        vec![driver_id.into()],
    ))
    .await
    .map(|_| ())
    .map_err(db_err)
}

const HEAD: &str = "SELECT enabled, version, \
        (first_enabled_at IS NOT NULL OR declined_at IS NOT NULL) AS answered \
     FROM driver_standby WHERE driver_id = $1";

async fn read<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
) -> Result<Option<Standby>, AppError> {
    let Some(head) =
        Head::find_by_statement(stmt(HEAD, vec![driver_id.into()]))
            .one(conn)
            .await
            .map_err(db_err)?
    else {
        return Ok(None);
    };
    let area_ids = conn
        .query_all(stmt(
            "SELECT area_id FROM driver_standby_areas WHERE driver_id = $1",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?
        .iter()
        .map(|r| r.try_get("", "area_id").map_err(db_err))
        .collect::<Result<_, _>>()?;
    let slots = conn
        .query_all(stmt(
            "SELECT days, start_min, end_min FROM driver_standby_slots \
             WHERE driver_id = $1",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?
        .iter()
        .map(|r| {
            Ok(Slot {
                days: r.try_get("", "days").map_err(db_err)?,
                start_min: r.try_get("", "start_min").map_err(db_err)?,
                end_min: r.try_get("", "end_min").map_err(db_err)?,
            })
        })
        .collect::<Result<_, AppError>>()?;
    Ok(Some(Standby {
        choice: Choice::new(head.enabled, area_ids, slots),
        version: head.version,
        answered: head.answered,
    }))
}

/// The driver's choice; off and empty when they never made one.
pub async fn get(db: &Database, driver_id: &str) -> Result<Standby, AppError> {
    Ok(read(db.conn(), driver_id).await?.unwrap_or_default())
}

/// Replaces the driver's choice, if it is still at `version`. Sending the same
/// choice again is not a change, whatever version it names, so a retry whose
/// first answer was lost succeeds.
pub async fn save(
    db: &Database,
    driver_id: &str,
    version: i32,
    choice: &Choice,
) -> Result<SaveOutcome, AppError> {
    read_committed(db, async move |tx| {
        let outcome = save_in(&tx, driver_id, version, choice).await;
        (tx, outcome)
    })
    .await
}

async fn save_in(
    tx: &DatabaseTransaction,
    driver_id: &str,
    version: i32,
    choice: &Choice,
) -> Result<SaveOutcome, AppError> {
    lock_driver(tx, driver_id).await?;
    tx.execute(stmt(
        "INSERT INTO driver_standby (driver_id) VALUES ($1) \
         ON CONFLICT (driver_id) DO NOTHING",
        vec![driver_id.into()],
    ))
    .await
    .map_err(db_err)?;
    let stored = read(tx, driver_id).await?.unwrap_or_default();
    if stored.choice == *choice {
        return Ok(SaveOutcome::Unchanged);
    }
    if stored.version != version {
        return Ok(SaveOutcome::Stale);
    }
    // Going online opens the session before it turns Standby off, and that
    // waits for the lock held here, so one of the two always sees the other.
    if choice.enabled
        && !stored.choice.enabled
        && on_shift(tx, driver_id).await?
    {
        return Ok(SaveOutcome::Online);
    }
    let added: Vec<String> = choice
        .area_ids
        .iter()
        .filter(|id| !stored.choice.area_ids.contains(id))
        .cloned()
        .collect();
    if !all_active(tx, &added).await? {
        return Ok(SaveOutcome::UnknownArea);
    }

    for table in ["driver_standby_areas", "driver_standby_slots"] {
        tx.execute(stmt(
            &format!("DELETE FROM {table} WHERE driver_id = $1"),
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?;
    }
    for area_id in &choice.area_ids {
        tx.execute(stmt(
            "INSERT INTO driver_standby_areas (driver_id, area_id) \
             VALUES ($1, $2)",
            vec![driver_id.into(), area_id.as_str().into()],
        ))
        .await
        .map_err(db_err)?;
    }
    for s in &choice.slots {
        tx.execute(stmt(
            "INSERT INTO driver_standby_slots \
                 (driver_id, days, start_min, end_min) \
             VALUES ($1, $2, $3, $4)",
            vec![
                driver_id.into(),
                s.days.into(),
                s.start_min.into(),
                s.end_min.into(),
            ],
        ))
        .await
        .map_err(db_err)?;
    }
    if choice.enabled && !stored.choice.enabled {
        turn_on(tx, driver_id).await?;
    } else if !choice.enabled && stored.choice.enabled {
        turn_off(tx, driver_id, OffReason::Driver).await?;
    } else {
        tx.execute(stmt(
            "UPDATE driver_standby \
             SET version = version + 1, updated_at = NOW() \
             WHERE driver_id = $1",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?;
    }
    Ok(SaveOutcome::Saved)
}

async fn on_shift(
    tx: &DatabaseTransaction,
    driver_id: &str,
) -> Result<bool, AppError> {
    tx.query_one(stmt(
        "SELECT 1 AS one FROM driver_online_sessions \
         WHERE driver_id = $1 AND ended_at IS NULL \
           AND offline_requested_at IS NULL",
        vec![driver_id.into()],
    ))
    .await
    .map(|row| row.is_some())
    .map_err(db_err)
}

async fn all_active(
    tx: &DatabaseTransaction,
    area_ids: &[String],
) -> Result<bool, AppError> {
    for id in area_ids {
        let found = tx
            .query_one(stmt(
                "SELECT 1 AS one FROM standby_areas WHERE id = $1 AND active",
                vec![id.as_str().into()],
            ))
            .await
            .map_err(db_err)?;
        if found.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Turns Standby on for a driver who has areas and hours saved. `false` when
/// they don't.
async fn turn_on(
    tx: &DatabaseTransaction,
    driver_id: &str,
) -> Result<bool, AppError> {
    tx.execute(stmt(
        "UPDATE driver_standby \
         SET enabled = TRUE, enabled_at = NOW(), off_reason = NULL, \
             first_enabled_at = COALESCE(first_enabled_at, NOW()), \
             version = version + CASE WHEN enabled THEN 0 ELSE 1 END, \
             updated_at = NOW() \
         WHERE driver_id = $1 \
           AND EXISTS (SELECT 1 FROM driver_standby_areas \
                       WHERE driver_id = $1) \
           AND EXISTS (SELECT 1 FROM driver_standby_slots \
                       WHERE driver_id = $1)",
        vec![driver_id.into()],
    ))
    .await
    .map(|r| r.rows_affected() == 1)
    .map_err(db_err)
}

/// Turns Standby off, keeping the areas and hours. Returns whether it was on.
async fn turn_off(
    tx: &DatabaseTransaction,
    driver_id: &str,
    reason: OffReason,
) -> Result<bool, AppError> {
    tx.execute(stmt(
        "UPDATE driver_standby \
         SET enabled = FALSE, off_reason = $2, version = version + 1, \
             updated_at = NOW() \
         WHERE driver_id = $1 AND enabled",
        vec![driver_id.into(), reason.as_str().into()],
    ))
    .await
    .map(|r| r.rows_affected() == 1)
    .map_err(db_err)
}

/// The driver started a shift, or ended one without choosing Standby.
pub async fn turn_off_for_shift(
    db: &Database,
    driver_id: &str,
    reason: OffReason,
) -> Result<bool, AppError> {
    read_committed(db, async move |tx| {
        let off = async {
            lock_driver(&tx, driver_id).await?;
            turn_off(&tx, driver_id, reason).await
        }
        .await;
        (tx, off)
    })
    .await
}

/// Records the categories the driver's app accepts, out of their assigned ones.
/// `None` forgets them, so every assigned category counts. A driver who has
/// never opened Standby has no row and needs none.
pub async fn set_accepted_categories(
    db: &Database,
    driver_id: &str,
    categories: Option<&[String]>,
) -> Result<(), AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE driver_standby SET accepted_categories = $2 \
             WHERE driver_id = $1 \
               AND accepted_categories IS DISTINCT FROM $2",
            vec![driver_id.into(), categories.map(<[String]>::to_vec).into()],
        ))
        .await
        .map_err(db_err)?;
    Ok(())
}

/// What `set_accepted_categories` last recorded.
pub async fn accepted_categories(
    db: &Database,
    driver_id: &str,
) -> Result<Option<Vec<String>>, AppError> {
    let row = db
        .conn()
        .query_one(stmt(
            "SELECT accepted_categories FROM driver_standby \
             WHERE driver_id = $1",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?;
    match row {
        Some(row) => row
            .try_get::<Option<Vec<String>>>("", "accepted_categories")
            .map_err(db_err),
        None => Ok(None),
    }
}

/// The driver ended a shift by choosing Standby. `false` when they have no
/// areas or hours saved, which leaves them offline.
pub async fn turn_on_after_shift(
    db: &Database,
    driver_id: &str,
) -> Result<bool, AppError> {
    read_committed(db, async move |tx| {
        let on = async {
            lock_driver(&tx, driver_id).await?;
            turn_on(&tx, driver_id).await
        }
        .await;
        (tx, on)
    })
    .await
}

/// The driver dismissed the introduction. Not a choice to turn anything off.
pub async fn decline(db: &Database, driver_id: &str) -> Result<(), AppError> {
    db.conn()
        .execute(stmt(
            "INSERT INTO driver_standby (driver_id, declined_at) \
             VALUES ($1, NOW()) \
             ON CONFLICT (driver_id) DO UPDATE SET declined_at = \
                 COALESCE(driver_standby.declined_at, EXCLUDED.declined_at)",
            vec![driver_id.into()],
        ))
        .await
        .map(|_| ())
        .map_err(db_err)
}

// ── Push registration ────────────────────────────────────────────────────

pub async fn push_state(
    db: &Database,
    profile_id: &str,
) -> Result<PushState, AppError> {
    PushState::find_by_statement(stmt(
        "SELECT COALESCE(btrim(device_token), '') <> '' AS registered, \
                push_permission AS permission \
         FROM profile WHERE id = $1",
        vec![profile_id.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)?
    .ok_or_else(|| AppError::NotFound("Profile not found".into()))
}

/// Takes a phone's push token away from any other account that still has it:
/// whoever signed in on it last is the one it belongs to.
pub async fn release_push_token(
    db: &Database,
    token: &str,
    new_owner: &str,
) -> Result<u64, AppError> {
    clear_token(
        db,
        "device_token = $1 AND id <> $2",
        vec![token.into(), new_owner.into()],
    )
    .await
}

/// Forgets the push token of an account that signed out.
pub async fn forget_push_token(
    db: &Database,
    profile_id: &str,
) -> Result<u64, AppError> {
    clear_token(db, "id = $1", vec![profile_id.into()]).await
}

/// Forgets a push token the provider says no longer exists, unless the phone
/// has registered a new one since.
pub async fn retire_push_token(
    db: &Database,
    token: &str,
) -> Result<u64, AppError> {
    clear_token(db, "device_token = $1", vec![token.into()]).await
}

async fn clear_token(
    db: &Database,
    condition: &str,
    values: Vec<Value>,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            &format!(
                "UPDATE profile \
                 SET device_token = NULL, push_permission = NULL \
                 WHERE {condition}"
            ),
            values,
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}
