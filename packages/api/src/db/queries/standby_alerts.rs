//! Storage for Standby alerts (`crate::standby::alerts`).

use chrono::{DateTime, Utc};
use db_store::Database;
use notif_api::Platform;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DatabaseTransaction, FromQueryResult};

use super::safety::{db_err, read_committed, stmt};
use crate::online_time::{local_date, local_midnight};
use crate::standby::Slot;
use crate::standby::alerts::{
    AlertMode, Candidate, Check, Limits, SendResult, Shortage, Target,
};
use crate::types::VehicleCategory;

/// An alert that went out, or may have.
const USED_UP: &str = "COALESCE(result, '') NOT IN ('failed', 'withdrawn')";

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

    let mut limits = limits.clone();
    if limits.mode == AlertMode::Live && alerts_paused(tx).await? {
        limits.mode = AlertMode::DryRun;
    }
    let limits = &limits;
    let area = nearest_area(tx, shortage).await?;
    let check = match area {
        None => Check::nobody(limits.mode, "outside_areas", None),
        area if shortage.time_left < limits.min_time_left => {
            Check::nobody(limits.mode, "too_late", area)
        }
        area if is_repeat(tx, shortage, limits, now).await? => {
            Check::nobody(limits.mode, "repeat", area)
        }
        Some(area) => {
            let candidates = candidates(
                tx,
                &Seek {
                    lat: shortage.lat,
                    lon: shortage.lon,
                    categories: &shortage.categories,
                    request_id: &shortage.request_id,
                    only_driver: None,
                    mode: limits.mode,
                },
                now,
            )
            .await?;
            Check::choose(area, &candidates, shortage, limits, now)
        }
    };
    record(tx, shortage, &check, now).await?;
    Ok(check)
}

/// Whether an admin has stopped alerts.
pub async fn alerts_paused(
    conn: &impl ConnectionTrait,
) -> Result<bool, AppError> {
    conn.query_one(stmt("SELECT alerts_paused FROM standby_control", vec![]))
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DatabaseError("no standby_control".into()))?
        .try_get("", "alerts_paused")
        .map_err(db_err)
}

pub async fn pause_alerts(db: &Database, paused: bool) -> Result<(), AppError> {
    db.conn()
        .execute(stmt(
            "UPDATE standby_control \
             SET alerts_paused = $1, updated_at = NOW()",
            vec![paused.into()],
        ))
        .await
        .map(|_| ())
        .map_err(db_err)
}

/// Active areas, with `covers` true for those the pickup at `$1` lat, `$2` lon
/// falls in: inside the shape when the area has one, else within the circle.
/// `metres` is the distance to the area's point, to prefer the nearest.
const AREAS_HERE: &str = "SELECT id, name, metres, \
        CASE WHEN shape IS NULL THEN metres <= radius_m \
             ELSE ST_Covers(shape, ST_SetSRID(ST_MakePoint($2, $1), 4326)) \
        END AS covers \
     FROM ( \
         SELECT id, name, radius_m, shape, ST_Distance(\
             ST_SetSRID(ST_MakePoint(lon, lat), 4326)::geography, \
             ST_SetSRID(ST_MakePoint($2, $1), 4326)::geography) AS metres \
         FROM standby_areas WHERE active \
     ) d";

async fn nearest_area(
    tx: &DatabaseTransaction,
    shortage: &Shortage,
) -> Result<Option<String>, AppError> {
    tx.query_one(stmt(
        &format!(
            "SELECT id FROM ({AREAS_HERE}) a WHERE covers \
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
            limits.mode.as_str().into(),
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
    area_name: String,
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

/// The pickup to find Standby drivers for.
struct Seek<'a> {
    lat: f64,
    lon: f64,
    /// Empty means any.
    categories: &'a [VehicleCategory],
    request_id: &'a str,
    only_driver: Option<&'a str>,
    /// Whose earlier alerts count.
    mode: AlertMode,
}

/// Whether the driver's app accepts mapping `m`'s category. Dispatch only offers
/// a driver what their app reports, so neither may Standby alert for more.
const ACCEPTED: &str = "COALESCE(( \
        SELECT m.category::text = ANY(s2.accepted_categories) \
        FROM driver_standby s2 \
        WHERE s2.driver_id = m.driver_id \
          AND s2.accepted_categories IS NOT NULL), TRUE)";

/// Everyone on Standby for an area holding the pickup: longest since an alert
/// first, and in random order among equals. `may_work` mirrors
/// `work_eligibility::driver_work_block`; the trip statuses must match
/// `ride_requests_on_trip_driver_idx`.
///
/// An alert that never went out counts only against a second one for the same
/// request.
async fn candidates(
    conn: &impl ConnectionTrait,
    seek: &Seek<'_>,
    now: DateTime<Utc>,
) -> Result<Vec<Candidate>, AppError> {
    let categories: Vec<String> =
        seek.categories.iter().map(ToString::to_string).collect();
    let rows = Row::find_by_statement(stmt(
        &format!(
            "WITH here AS ( \
                 SELECT DISTINCT ON (c.driver_id) c.driver_id, c.area_id, \
                     a.name AS area_name \
                 FROM ({AREAS_HERE}) a \
                 JOIN driver_standby_areas c ON c.area_id = a.id \
                 JOIN driver_standby s \
                     ON s.driver_id = c.driver_id AND s.enabled \
                 WHERE a.covers \
                   AND ($8::text IS NULL OR c.driver_id = $8) \
                 ORDER BY c.driver_id, a.metres, a.id \
             ), queue AS ( \
                 SELECT here.*, ( \
                     SELECT MAX(created_at) FROM standby_alerts \
                     WHERE driver_id = here.driver_id AND mode = $3 \
                       AND {USED_UP} \
                 ) AS last_alert_at \
                 FROM here \
                 ORDER BY last_alert_at NULLS FIRST, random() LIMIT $4 \
             ) \
             SELECT q.driver_id, q.area_id, q.area_name, q.last_alert_at, \
                 COALESCE(d.activated, FALSE) AND COALESCE(( \
                     SELECT bool_and(is_plan_active) FROM subscriptions \
                     WHERE driver_id = d.id), TRUE) AS may_work, \
                 EXISTS (SELECT 1 FROM vehicle_category_mappings m \
                     WHERE m.driver_id = d.id AND m.is_active \
                       AND ($5::jsonb = '[]' \
                            OR $5::jsonb @> to_jsonb(m.category::text)) \
                       AND {ACCEPTED} \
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
                    AND created_at >= $7 AND {USED_UP}) AS alerts_today \
             FROM queue q \
             JOIN driver d ON d.id = q.driver_id \
             JOIN profile p ON p.id = q.driver_id \
             ORDER BY q.last_alert_at NULLS FIRST, random()"
        ),
        vec![
            seek.lat.into(),
            seek.lon.into(),
            seek.mode.as_str().into(),
            MAX_CANDIDATES.into(),
            serde_json::json!(categories).into(),
            seek.request_id.into(),
            local_midnight(local_date(now)).into(),
            seek.only_driver.into(),
        ],
    ))
    .all(conn)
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
                area_name: r.area_name,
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
                 on_standby, eligible, held_back, after_declines) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING id",
            vec![
                shortage.request_id.as_str().into(),
                shortage.batch.into(),
                check.mode.as_str().into(),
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
                (!shortage.declined.is_empty()).into(),
            ],
        ))
        .await
        .map_err(db_err)?
        .ok_or_else(|| AppError::DatabaseError("no check id".into()))?
        .try_get("", "id")
        .map_err(db_err)?;
    for chosen in &check.chosen {
        tx.execute(stmt(
            "INSERT INTO standby_alerts (id, check_id, request_id, driver_id, \
                 area_id, mode, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            vec![
                chosen.alert_id.as_str().into(),
                check_id.into(),
                shortage.request_id.as_str().into(),
                chosen.driver_id.as_str().into(),
                chosen.area_id.as_str().into(),
                check.mode.as_str().into(),
                now.into(),
            ],
        ))
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// Looks at a chosen driver again right before sending: where to send it, or
/// why not to.
pub async fn recheck(
    db: &Database,
    shortage: &Shortage,
    driver_id: &str,
    now: DateTime<Utc>,
) -> Result<Result<Target, &'static str>, AppError> {
    let conn = db.conn();
    if alerts_paused(conn).await? {
        return Ok(Err("paused"));
    }
    let seek = Seek {
        lat: shortage.lat,
        lon: shortage.lon,
        categories: &shortage.categories,
        request_id: &shortage.request_id,
        only_driver: Some(driver_id),
        mode: AlertMode::Live,
    };
    // Gone from the list: they turned Standby off, or left the area.
    let Some(driver) = candidates(conn, &seek, now).await?.pop() else {
        return Ok(Err("opted_out"));
    };
    if let Some(reason) = driver.unavailable(now) {
        return Ok(Err(reason));
    }
    // Read last: signing in on a phone takes its token from other accounts.
    let row = conn
        .query_one(stmt(
            "SELECT device_token, client_device_type FROM profile \
             WHERE id = $1 AND COALESCE(btrim(device_token), '') <> ''",
            vec![driver_id.into()],
        ))
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(Err("unreachable"));
    };
    let device: Option<String> =
        row.try_get("", "client_device_type").map_err(db_err)?;
    Ok(Ok(Target {
        token: row.try_get("", "device_token").map_err(db_err)?,
        platform: match device {
            Some(d) if d.to_lowercase().contains("ios") => Platform::Ios,
            _ => Platform::Android,
        },
    }))
}

pub async fn begin_send(
    db: &Database,
    alert_id: &str,
    expires_at: DateTime<Utc>,
) -> Result<(), AppError> {
    run(
        db,
        "UPDATE standby_alerts SET sent_at = NOW(), expires_at = $2 \
         WHERE id = $1",
        vec![alert_id.into(), expires_at.into()],
    )
    .await
}

pub async fn finish_send(
    db: &Database,
    alert_id: &str,
    result: SendResult,
) -> Result<(), AppError> {
    let (outcome, detail) = result.parts();
    run(
        db,
        "UPDATE standby_alerts SET result = $2, detail = $3 WHERE id = $1",
        vec![alert_id.into(), outcome.into(), detail.into()],
    )
    .await
}

pub async fn note_offer(
    db: &Database,
    request_id: &str,
    driver_id: &str,
) -> Result<(), AppError> {
    run(
        db,
        "UPDATE standby_alerts SET offered_at = NOW() \
         WHERE request_id = $1 AND driver_id = $2 AND offered_at IS NULL",
        vec![request_id.into(), driver_id.into()],
    )
    .await
}

async fn run(
    db: &Database,
    sql: &str,
    values: Vec<sea_orm::Value>,
) -> Result<(), AppError> {
    db.conn().execute(stmt(sql, values)).await.map(|_| ()).map_err(db_err)
}

/// An alert as its driver may see it.
#[derive(Debug, FromQueryResult)]
pub struct SentAlert {
    pub request_id: String,
    pub expires_at: DateTime<Utc>,
    pub area_name: String,
    /// What was asked for, comma separated.
    pub vehicle_categories: String,
    /// The request was accepted, by whom doesn't matter.
    pub taken: bool,
    /// The driver has a shift open.
    pub online: bool,
    pub standby: bool,
}

/// An alert sent to this driver; `None` for anyone else's. `opened` notes that
/// they opened it.
pub async fn sent_alert(
    db: &Database,
    alert_id: &str,
    driver_id: &str,
    opened: bool,
) -> Result<Option<SentAlert>, AppError> {
    if opened {
        run(
            db,
            "UPDATE standby_alerts SET opened_at = NOW() \
             WHERE id = $1 AND driver_id = $2 AND sent_at IS NOT NULL \
               AND opened_at IS NULL",
            vec![alert_id.into(), driver_id.into()],
        )
        .await?;
    }
    SentAlert::find_by_statement(stmt(
        "SELECT l.request_id, l.expires_at, a.name AS area_name, \
             c.vehicle_categories, \
             COALESCE(( \
                 SELECT b.accepted_at IS NOT NULL FROM ride_booking_attempts b \
                 WHERE b.ride_id = l.request_id \
                 ORDER BY b.requested_at DESC, b.id DESC LIMIT 1 \
             ), FALSE) AS taken, \
             EXISTS (SELECT 1 FROM driver_online_sessions \
                 WHERE driver_id = l.driver_id AND ended_at IS NULL) \
                 AS online, \
             COALESCE((SELECT enabled FROM driver_standby \
                 WHERE driver_id = l.driver_id), FALSE) AS standby \
         FROM standby_alerts l \
         JOIN standby_checks c ON c.id = l.check_id \
         JOIN standby_areas a ON a.id = l.area_id \
         WHERE l.id = $1 AND l.driver_id = $2 AND l.sent_at IS NOT NULL",
        vec![alert_id.into(), driver_id.into()],
    ))
    .one(db.conn())
    .await
    .map_err(db_err)
}

/// The categories that drivers on Standby here could be alerted for now. Empty
/// unless alerts are really going out.
pub async fn alertable_categories(
    db: &Database,
    lat: f64,
    lon: f64,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<Vec<VehicleCategory>, AppError> {
    let conn = db.conn();
    if limits.mode != AlertMode::Live || alerts_paused(conn).await? {
        return Ok(Vec::new());
    }
    let seek = Seek {
        lat,
        lon,
        categories: &[],
        request_id: "",
        only_driver: None,
        mode: AlertMode::Live,
    };
    let drivers: Vec<String> = candidates(conn, &seek, now)
        .await?
        .into_iter()
        .filter(|c| c.held_back(&[], limits, now).is_none())
        .map(|c| c.driver_id)
        .collect();
    if drivers.is_empty() {
        return Ok(Vec::new());
    }
    let rows = conn
        .query_all(stmt(
            &format!(
                "SELECT DISTINCT m.category::text AS category \
                 FROM vehicle_category_mappings m \
                 WHERE m.is_active \
                   AND $1::jsonb @> to_jsonb(m.driver_id::text) \
                   AND {ACCEPTED} \
                 ORDER BY 1"
            ),
            vec![serde_json::json!(drivers).into()],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|row| {
            let name: String = row.try_get("", "category").map_err(db_err)?;
            name.parse().map_err(|_| {
                AppError::DatabaseError(format!("unknown category {name}"))
            })
        })
        .collect()
}

/// Of `drivers`, those sent a live alert for `request_id`.
pub async fn alerted_for(
    db: &Database,
    request_id: &str,
    drivers: &[String],
) -> Result<std::collections::HashSet<String>, AppError> {
    let rows = db
        .conn()
        .query_all(stmt(
            "SELECT DISTINCT driver_id FROM standby_alerts \
             WHERE request_id = $1 AND mode = 'live' \
               AND $2::jsonb @> to_jsonb(driver_id::text)",
            vec![request_id.into(), serde_json::json!(drivers).into()],
        ))
        .await
        .map_err(db_err)?;
    rows.iter()
        .map(|row| row.try_get("", "driver_id").map_err(db_err))
        .collect()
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
