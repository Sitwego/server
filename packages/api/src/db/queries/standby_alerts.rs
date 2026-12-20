//! Storage for Standby alerts (`crate::standby::alerts`).

use chrono::{DateTime, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DatabaseTransaction, FromQueryResult};
use utils::gen_strings::ulid_string;

use super::safety::{db_err, read_committed, stmt};
use crate::online_time::{local_date, local_midnight};
use crate::standby::Slot;
use crate::standby::alerts::{Candidate, Check, Limits, Shortage};

/// Every alert recorded today is from a dry run.
const MODE: &str = "dry_run";

/// More drivers than this on Standby for one pickup, and only those alerted
/// longest ago are looked at.
const MAX_CANDIDATES: i64 = 500;

/// Chooses drivers for `shortage` and records them, and why the rest were not
/// chosen. One check runs at a time, so two requests can't both take a
/// driver's last alert of the day.
pub async fn check(
    db: &Database,
    shortage: &Shortage,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<Check, AppError> {
    read_committed(db, async move |tx| {
        let check = check_in(&tx, shortage, limits, now).await;
        (tx, check)
    })
    .await
}

async fn check_in(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<Check, AppError> {
    tx.execute(stmt(
        "SELECT pg_advisory_xact_lock(hashtextextended('standby_checks', 0))",
        vec![],
    ))
    .await
    .map_err(db_err)?;

    let area = nearest_area(tx, shortage).await?;
    let check = match area {
        None => Check::nobody("outside_areas", None),
        area if shortage.time_left < limits.min_time_left => {
            Check::nobody("too_late", area)
        }
        area if is_repeat(tx, shortage, limits, now).await? => {
            Check::nobody("repeat", area)
        }
        Some(area) => {
            let candidates = candidates(tx, shortage, now).await?;
            Check::choose(area, &candidates, shortage, limits, now)
        }
    };
    record(tx, shortage, &check, now).await?;
    Ok(check)
}

/// `$1` lat, `$2` lon.
const AREAS_HERE: &str = "SELECT id, ST_Distance(\
            ST_SetSRID(ST_MakePoint(lon, lat), 4326)::geography, \
            ST_SetSRID(ST_MakePoint($2, $1), 4326)::geography) AS metres, \
        radius_m \
     FROM standby_areas WHERE active";

async fn nearest_area(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
) -> Result<Option<String>, AppError> {
    tx.query_one(stmt(
        &format!(
            "SELECT id FROM ({AREAS_HERE}) a WHERE metres <= radius_m \
             ORDER BY metres, id LIMIT 1"
        ),
        vec![shortage.lat.into(), shortage.lon.into()],
    ))
    .await
    .map_err(db_err)?
    .map(|row| row.try_get("", "id").map_err(db_err))
    .transpose()
}

/// Whether an earlier search by this rider alerted drivers just now. Batches
/// of the same search don't count.
async fn is_repeat(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<bool, AppError> {
    tx.query_one(stmt(
        "SELECT 1 AS one FROM standby_checks c \
         JOIN ride_booking_attempts b ON b.ride_id = c.request_id \
         WHERE c.checked_at > $1 AND c.checked_at < $2 \
           AND c.outcome = 'alerted' AND c.mode = $3 AND b.rider_id = $4 \
         LIMIT 1",
        vec![
            (now - limits.repeat_window).into(),
            shortage.began_at.into(),
            MODE.into(),
            shortage.rider_id.as_str().into(),
        ],
    ))
    .await
    .map(|row| row.is_some())
    .map_err(db_err)
}

#[derive(FromQueryResult)]
struct Row {
    driver_id: String,
    area_id: String,
    may_work: bool,
    serves_category: bool,
    online: bool,
    on_trip: bool,
    reachable: bool,
    slots: serde_json::Value,
    already_alerted: bool,
    last_alert_at: Option<DateTime<Utc>>,
    alerts_today: i64,
}

/// Everyone on Standby for an area holding the pickup: longest since an alert
/// first, and in random order among equals. `may_work` mirrors
/// `work_eligibility::driver_work_block`; the trip statuses must match
/// `ride_requests_on_trip_driver_idx`.
async fn candidates(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
    now: DateTime<Utc>,
) -> Result<Vec<Candidate>, AppError> {
    let categories: Vec<String> =
        shortage.categories.iter().map(ToString::to_string).collect();
    let rows = Row::find_by_statement(stmt(
        &format!(
            "WITH here AS ( \
                 SELECT DISTINCT ON (c.driver_id) c.driver_id, c.area_id \
                 FROM ({AREAS_HERE}) a \
                 JOIN driver_standby_areas c ON c.area_id = a.id \
                 JOIN driver_standby s \
                     ON s.driver_id = c.driver_id AND s.enabled \
                 WHERE a.metres <= a.radius_m \
                 ORDER BY c.driver_id, a.metres, a.id \
             ), queue AS ( \
                 SELECT here.*, ( \
                     SELECT MAX(created_at) FROM standby_alerts \
                     WHERE driver_id = here.driver_id AND mode = $3 \
                 ) AS last_alert_at \
                 FROM here \
                 ORDER BY last_alert_at NULLS FIRST, random() LIMIT $4 \
             ) \
             SELECT q.driver_id, q.area_id, q.last_alert_at, \
                 COALESCE(d.activated, FALSE) AND COALESCE(( \
                     SELECT bool_and(is_plan_active) FROM subscriptions \
                     WHERE driver_id = d.id), TRUE) AS may_work, \
                 EXISTS (SELECT 1 FROM vehicle_category_mappings \
                     WHERE driver_id = d.id AND is_active \
                       AND ($5::jsonb = '[]' \
                            OR $5::jsonb @> to_jsonb(category::text)) \
                 ) AS serves_category, \
                 EXISTS (SELECT 1 FROM driver_online_sessions \
                     WHERE driver_id = d.id AND ended_at IS NULL) AS online, \
                 EXISTS (SELECT 1 FROM ride_requests \
                     WHERE driver_id = d.id \
                       AND request_status IN ('Accepted', 'Arrived', \
                           'Waitingforrider', 'Inprogress')) AS on_trip, \
                 COALESCE(btrim(p.device_token), '') <> '' \
                     AND COALESCE(p.push_permission, FALSE) AS reachable, \
                 (SELECT COALESCE(jsonb_agg(jsonb_build_array( \
                      days, start_min, end_min)), '[]') \
                  FROM driver_standby_slots \
                  WHERE driver_id = d.id) AS slots, \
                 EXISTS (SELECT 1 FROM standby_alerts \
                     WHERE request_id = $6 AND driver_id = d.id \
                       AND mode = $3) AS already_alerted, \
                 (SELECT COUNT(*) FROM standby_alerts \
                  WHERE driver_id = d.id AND mode = $3 \
                    AND created_at >= $7) AS alerts_today \
             FROM queue q \
             JOIN driver d ON d.id = q.driver_id \
             JOIN profile p ON p.id = q.driver_id \
             ORDER BY q.last_alert_at NULLS FIRST, random()"
        ),
        vec![
            shortage.lat.into(),
            shortage.lon.into(),
            MODE.into(),
            MAX_CANDIDATES.into(),
            serde_json::json!(categories).into(),
            shortage.request_id.as_str().into(),
            local_midnight(local_date(now)).into(),
        ],
    ))
    .all(tx)
    .await
    .map_err(db_err)?;
    rows.into_iter()
        .map(|r| {
            let slots: Vec<(i16, i16, i16)> =
                serde_json::from_value(r.slots)
                    .map_err(|e| AppError::DatabaseError(e.to_string()))?;
            Ok(Candidate {
                driver_id: r.driver_id,
                area_id: r.area_id,
                may_work: r.may_work,
                serves_category: r.serves_category,
                online: r.online,
                on_trip: r.on_trip,
                reachable: r.reachable,
                slots: slots
                    .into_iter()
                    .map(|(days, start_min, end_min)| Slot {
                        days,
                        start_min,
                        end_min,
                    })
                    .collect(),
                already_alerted: r.already_alerted,
                last_alert_at: r.last_alert_at,
                alerts_today: r.alerts_today,
            })
        })
        .collect()
}

async fn record(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
    check: &Check,
    now: DateTime<Utc>,
) -> Result<(), AppError> {
    let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
    let categories: Vec<String> =
        shortage.categories.iter().map(ToString::to_string).collect();
    let check_id: i64 = tx
        .query_one(stmt(
            "INSERT INTO standby_checks (request_id, batch, mode, checked_at, \
                 seconds_left, vehicle_categories, area_id, outcome, \
                 on_standby, eligible, held_back) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
             RETURNING id",
            vec![
                shortage.request_id.as_str().into(),
                shortage.batch.into(),
                MODE.into(),
                now.into(),
                i32::try_from(shortage.time_left.as_secs())
                    .unwrap_or(i32::MAX)
                    .into(),
                categories.join(",").into(),
                check.area_id.clone().into(),
                check.outcome.into(),
                count(check.on_standby).into(),
                count(check.eligible).into(),
                serde_json::json!(check.held_back).into(),
            ],
        ))
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DatabaseError("no check id".into()))?
        .try_get("", "id")
        .map_err(db_err)?;
    for (driver_id, area_id) in &check.chosen {
        tx.execute(stmt(
            "INSERT INTO standby_alerts (id, check_id, request_id, driver_id, \
                 area_id, mode, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            vec![
                ulid_string().into(),
                check_id.into(),
                shortage.request_id.as_str().into(),
                driver_id.as_str().into(),
                area_id.as_str().into(),
                MODE.into(),
                now.into(),
            ],
        ))
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// Deletes checks made before `cutoff`, and their alerts.
pub async fn delete_before(
    db: &Database,
    cutoff: DateTime<Utc>,
) -> Result<u64, AppError> {
    db.conn()
        .execute(stmt(
            "DELETE FROM standby_checks WHERE checked_at < $1",
            vec![cutoff.into()],
        ))
        .await
        .map(|r| r.rows_affected())
        .map_err(db_err)
}
