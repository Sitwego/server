//! `ride_display_state`: the per-ride revision, the terminal tombstone and
//! the delivery ledger.

use chrono::{DateTime, Utc};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, DbErr, QueryResult, Statement};

use super::DriverDisplay;

/// One freshly assigned revision and what it saw.
#[derive(Debug, Clone)]
pub struct Claim {
    pub revision: i64,
    pub rider_id: String,
    /// `ride_requests.request_status`, read in the statement that assigned
    /// the revision.
    pub seen_status: String,
    pub terminal: bool,
    pub driver_arrived_at: Option<DateTime<Utc>>,
    pub assignment_id: Option<String>,
    pub driver_display: Option<DriverDisplay>,
}

/// A row as it stands, without assigning anything.
#[derive(Debug, Clone)]
pub struct Row {
    pub revision: i64,
    pub rider_id: String,
    pub seen_status: Option<String>,
    pub terminal: bool,
    pub must_deliver_revision: i64,
    pub dispatched_revision: i64,
}

fn stmt(sql: &str, values: Vec<sea_orm::Value>) -> Statement {
    Statement::from_sql_and_values(DbBackend::Postgres, sql, values)
}

fn driver_display_of(
    row: &QueryResult,
) -> Result<Option<DriverDisplay>, DbErr> {
    Ok(row
        .try_get::<Option<serde_json::Value>>("", "driver_display")?
        .and_then(|v| serde_json::from_value(v).ok()))
}

/// Assigns the ride's next revision and reads its status in the same
/// statement, so a higher revision never describes an older status.
///
/// `None` when the ride does not exist or its display is already terminal:
/// once a terminal revision is stored nothing can follow it.
///
/// `arrived_at` records the driver's arrival (first one wins). `must_deliver`
/// marks the revision as one the device has to receive.
pub async fn claim(
    db: &Database,
    ride_id: &str,
    arrived_at: Option<DateTime<Utc>>,
    must_deliver: bool,
) -> Result<Option<Claim>, DbErr> {
    let row = db
        .conn()
        .query_one(stmt(
            r#"
            INSERT INTO ride_display_state AS s
                (ride_id, rider_id, revision, seen_status, terminal,
                 driver_arrived_at, must_deliver_revision, next_attempt_at)
            SELECT r.id, r.customer_id, 1, r.request_status::text,
                   r.request_status IN ('Completed', 'Canceled', 'Expired', 'Failed'),
                   $2,
                   CASE WHEN $3 OR r.request_status IN ('Completed', 'Canceled', 'Expired', 'Failed') THEN 1 ELSE 0 END,
                   CASE WHEN $3 OR r.request_status IN ('Completed', 'Canceled', 'Expired', 'Failed') THEN NOW() END
              FROM ride_requests r
             WHERE r.id = $1
            ON CONFLICT (ride_id) DO UPDATE SET
                revision = s.revision + 1,
                seen_status = EXCLUDED.seen_status,
                terminal = EXCLUDED.terminal,
                driver_arrived_at =
                    COALESCE(s.driver_arrived_at, EXCLUDED.driver_arrived_at),
                must_deliver_revision = CASE
                    WHEN $3 OR EXCLUDED.terminal THEN s.revision + 1
                    ELSE s.must_deliver_revision END,
                dispatch_attempts = CASE
                    WHEN $3 OR EXCLUDED.terminal THEN 0
                    ELSE s.dispatch_attempts END,
                next_attempt_at = CASE
                    WHEN $3 OR EXCLUDED.terminal THEN NOW()
                    ELSE s.next_attempt_at END,
                updated_at = NOW()
             WHERE NOT s.terminal
            RETURNING s.revision, s.rider_id, s.seen_status, s.terminal,
                      s.driver_arrived_at, s.assignment_id, s.driver_display
            "#,
            vec![ride_id.into(), arrived_at.into(), must_deliver.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(Claim {
        revision: row.try_get("", "revision")?,
        rider_id: row.try_get("", "rider_id")?,
        seen_status: row.try_get("", "seen_status")?,
        terminal: row.try_get("", "terminal")?,
        driver_arrived_at: row.try_get("", "driver_arrived_at")?,
        assignment_id: row.try_get("", "assignment_id")?,
        driver_display: driver_display_of(&row)?,
    }))
}

pub async fn load(db: &Database, ride_id: &str) -> Result<Option<Row>, DbErr> {
    let row = db
        .conn()
        .query_one(stmt(
            r#"
            SELECT revision, rider_id, seen_status, terminal,
                   must_deliver_revision, dispatched_revision
              FROM ride_display_state WHERE ride_id = $1
            "#,
            vec![ride_id.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(Row {
        revision: row.try_get("", "revision")?,
        rider_id: row.try_get("", "rider_id")?,
        seen_status: row.try_get("", "seen_status")?,
        terminal: row.try_get("", "terminal")?,
        must_deliver_revision: row.try_get("", "must_deliver_revision")?,
        dispatched_revision: row.try_get("", "dispatched_revision")?,
    }))
}

/// Whether the driver has said they are at the pickup. Read only.
pub async fn driver_arrived(
    db: &Database,
    ride_id: &str,
) -> Result<bool, DbErr> {
    let row = db
        .conn()
        .query_one(stmt(
            "SELECT driver_arrived_at IS NOT NULL AS arrived \
             FROM ride_display_state WHERE ride_id = $1",
            vec![ride_id.into()],
        ))
        .await?;
    match row {
        Some(row) => row.try_get("", "arrived"),
        None => Ok(false),
    }
}

/// Remembers who the ride's driver is and how to show them, so routine
/// snapshots need no profile lookup.
pub async fn set_assignment(
    db: &Database,
    ride_id: &str,
    driver_id: &str,
    display: &DriverDisplay,
) -> Result<(), DbErr> {
    db.conn()
        .execute(stmt(
            r#"
            UPDATE ride_display_state
               SET assignment_id = $2, driver_display = $3
             WHERE ride_id = $1
            "#,
            vec![
                ride_id.into(),
                driver_id.into(),
                serde_json::to_value(display).unwrap_or_default().into(),
            ],
        ))
        .await?;
    Ok(())
}

/// `revision` reached the push gateway, or there was nobody to send it to.
pub async fn mark_dispatched(
    db: &Database,
    ride_id: &str,
    revision: i64,
) -> Result<(), DbErr> {
    db.conn()
        .execute(stmt(
            r#"
            UPDATE ride_display_state
               SET dispatched_revision = GREATEST(dispatched_revision, $2),
                   dispatch_attempts = 0,
                   next_attempt_at = NULL
             WHERE ride_id = $1
            "#,
            vec![ride_id.into(), revision.into()],
        ))
        .await?;
    Ok(())
}

/// A dispatch failed. Returns the attempts so far when a must-deliver
/// revision is still owed, `None` when nothing is. The next attempt waits
/// `base_secs`, doubling with each failure up to about five minutes.
pub async fn mark_failed(
    db: &Database,
    ride_id: &str,
    base_secs: i64,
) -> Result<Option<i32>, DbErr> {
    let row = db
        .conn()
        .query_one(stmt(
            r#"
            UPDATE ride_display_state
               SET dispatch_attempts = dispatch_attempts + 1,
                   next_attempt_at = NOW() + make_interval(
                       secs => $2 * power(2, LEAST(dispatch_attempts, 6)))
             WHERE ride_id = $1
               AND dispatched_revision < must_deliver_revision
            RETURNING dispatch_attempts
            "#,
            vec![ride_id.into(), (base_secs as f64).into()],
        ))
        .await?;
    row.map(|r| r.try_get("", "dispatch_attempts")).transpose()
}

/// Rides the reaper has to look at: a status the display never caught up
/// with (a hook that did not run), or a must-deliver revision still owed
/// whose retry is due and not exhausted.
pub async fn needing_repair(
    db: &Database,
    max_attempts: i32,
    limit: i64,
) -> Result<Vec<String>, DbErr> {
    let rows = db
        .conn()
        .query_all(stmt(
            r#"
            SELECT s.ride_id
              FROM ride_display_state s
              JOIN ride_requests r ON r.id = s.ride_id
             WHERE (NOT s.terminal
                    AND s.seen_status IS DISTINCT FROM r.request_status::text)
                OR (s.dispatched_revision < s.must_deliver_revision
                    AND s.dispatch_attempts < $1
                    AND (s.next_attempt_at IS NULL OR s.next_attempt_at <= NOW()))
             ORDER BY s.updated_at
             LIMIT $2
            "#,
            vec![max_attempts.into(), limit.into()],
        ))
        .await?;
    rows.iter().map(|r| r.try_get("", "ride_id")).collect()
}

/// Drops tombstones nobody can still be holding a delayed message for.
pub async fn delete_terminal_older_than(
    db: &Database,
    days: i32,
) -> Result<u64, DbErr> {
    let res = db
        .conn()
        .execute(stmt(
            r#"
            DELETE FROM ride_display_state
             WHERE terminal AND updated_at < NOW() - make_interval(days => $1)
            "#,
            vec![days.into()],
        ))
        .await?;
    Ok(res.rows_affected())
}

/// The driver as the rider may see them: first name and last initial, and the
/// vehicle. No contact details.
pub async fn driver_display(
    db: &Database,
    driver_id: &str,
) -> Result<Option<DriverDisplay>, DbErr> {
    let row = db
        .conn()
        .query_one(stmt(
            r#"
            SELECT p.first_name, p.last_name,
                   v.color, v.make, v.model, v.plate_number
              FROM profile p
              LEFT JOIN vehicle v ON v.driver_id = p.id
             WHERE p.id = $1
             LIMIT 1
            "#,
            vec![driver_id.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    let first: String = row.try_get("", "first_name")?;
    let last: String = row.try_get("", "last_name")?;
    let text = |column: &str| -> Result<Option<String>, DbErr> {
        Ok(row
            .try_get::<Option<String>>("", column)?
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()))
    };
    let vehicle = [text("color")?, text("make")?, text("model")?]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Some(DriverDisplay {
        name: display_name(&first, &last),
        vehicle: (!vehicle.is_empty()).then_some(vehicle),
        plate: text("plate_number")?,
    }))
}

pub fn display_name(first: &str, last: &str) -> String {
    let first = first.trim();
    match last.trim().chars().next() {
        Some(initial) if !first.is_empty() => format!("{first} {initial}."),
        _ if !first.is_empty() => first.to_string(),
        _ => "Your driver".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::display_name;

    #[test]
    fn the_driver_is_named_by_first_name_and_last_initial() {
        assert_eq!(display_name("David", "Kamau"), "David K.");
        assert_eq!(display_name(" David ", ""), "David");
        assert_eq!(display_name("", "Kamau"), "Your driver");
    }
}
