//! Daily deletion of safety data past its time (Kenya's Data Protection Act).
//!
//! Positions go first (`location_retention_days` after a case is resolved),
//! then the whole case (`case_retention_days`). A case on legal hold keeps
//! everything. An unresolved case is never touched.
//!
//! Route deviations follow the same two periods, counted from when they
//! ended, and are kept while their trip has a case or incident still held.
//!
//! Rider incidents have no hold flag, so one that involved the police keeps
//! its positions. Their rows are not deleted here: only the positions are.

use std::sync::Arc;

use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use tracing::{error, info};

use crate::APIContext;
use crate::queries::safety::SafetyQueries;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sweep {
    pub case_locations: u64,
    pub cases: u64,
    pub rider_locations: u64,
    pub rider_event_locations: u64,
    pub deviation_locations: u64,
    pub deviations: u64,
}

async fn delete(db: &Database, sql: &str, days: i32) -> Result<u64, AppError> {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            vec![days.into()],
        ))
        .await
        .map(|done| done.rows_affected())
        .map_err(|e| AppError::DatabaseError(e.to_string()))
}

pub async fn run_once(
    db: &Database,
    location_days: i32,
    case_days: i32,
) -> Result<Sweep, AppError> {
    // A rider incident that was never raised has no resolution; its age is
    // counted from when it was last touched.
    const OLD_RIDER_INCIDENTS: &str = "SELECT id FROM safety_incidents \
        WHERE status IN ('resolved', 'watching') \
          AND outcome IS DISTINCT FROM 'police_involved' \
          AND COALESCE(resolved_at, updated_at) \
              < NOW() - make_interval(days => $1)";
    Ok(Sweep {
        case_locations: delete(
            db,
            "DELETE FROM safety_case_locations l USING safety_cases c \
             WHERE c.id = l.case_id AND c.status = 'resolved' \
               AND NOT c.legal_hold \
               AND c.resolved_at < NOW() - make_interval(days => $1)",
            location_days,
        )
        .await?,
        cases: delete(
            db,
            "DELETE FROM safety_cases WHERE status = 'resolved' \
               AND NOT legal_hold \
               AND resolved_at < NOW() - make_interval(days => $1)",
            case_days,
        )
        .await?,
        rider_locations: delete(
            db,
            &format!(
                "DELETE FROM safety_incident_locations \
                 WHERE incident_id IN ({OLD_RIDER_INCIDENTS})"
            ),
            location_days,
        )
        .await?,
        rider_event_locations: delete(
            db,
            &format!(
                "UPDATE safety_incident_events \
                 SET data = data - 'rider_location' \
                 WHERE kind = 'trigger' AND data ? 'rider_location' \
                   AND incident_id IN ({OLD_RIDER_INCIDENTS})"
            ),
            location_days,
        )
        .await?,
        deviation_locations: delete(
            db,
            &format!(
                "UPDATE ride_route_deviations d \
                 SET start_lat = NULL, start_lng = NULL, \
                     max_lat = NULL, max_lng = NULL \
                 WHERE d.ended_at < NOW() - make_interval(days => $1) \
                   AND (d.start_lat IS NOT NULL OR d.max_lat IS NOT NULL) \
                   AND {DEVIATION_UNHELD}"
            ),
            location_days,
        )
        .await?,
        deviations: delete(
            db,
            &format!(
                "DELETE FROM ride_route_deviations d \
                 WHERE d.ended_at < NOW() - make_interval(days => $1) \
                   AND {DEVIATION_UNHELD}"
            ),
            case_days,
        )
        .await?,
    })
}

/// A route deviation is kept while its trip has an open or held driver case,
/// or a rider incident that is open or involved the police.
const DEVIATION_UNHELD: &str = "NOT EXISTS ( \
        SELECT 1 FROM safety_cases c WHERE c.ride_id = d.ride_id \
          AND (c.status <> 'resolved' OR c.legal_hold)) \
    AND NOT EXISTS ( \
        SELECT 1 FROM safety_incidents i WHERE i.ride_id = d.ride_id \
          AND (i.status NOT IN ('resolved', 'watching') \
               OR i.outcome IS NOT DISTINCT FROM 'police_involved'))";

pub async fn schedule(
    scheduler: &tokio_cron_scheduler::JobScheduler,
    ctx: Arc<APIContext>,
) -> Result<(), tokio_cron_scheduler::JobSchedulerError> {
    if !ctx.config.safety_retention_enabled {
        info!(
            tag = "safety_retention",
            "SAFETY_RETENTION_ENABLED is off; safety data is kept"
        );
        return Ok(());
    }
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("0 30 3 * * *")
        .map_err(|_| tokio_cron_scheduler::JobSchedulerError::ParseSchedule)?
        .with_run_async(Box::new(move |_uuid, _l| {
            let ctx = ctx.clone();
            Box::pin(async move {
                // Without the configured periods nothing is deleted.
                let swept = match ctx.db.safety_config().await {
                    Ok(c) => {
                        run_once(
                            &ctx.db,
                            c.location_retention_days,
                            c.case_retention_days,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                };
                match swept {
                    Ok(s) if s != Sweep::default() => info!(
                        tag = "safety_retention",
                        case_locations = s.case_locations,
                        cases = s.cases,
                        rider_locations = s.rider_locations,
                        rider_event_locations = s.rider_event_locations,
                        deviation_locations = s.deviation_locations,
                        deviations = s.deviations,
                        "Deleted safety data past retention"
                    ),
                    Ok(_) => {}
                    Err(err) => error!(
                        tag = "safety_retention",
                        error = ?err,
                        "Failed to delete expired safety data; will retry tomorrow"
                    ),
                }
            })
        }))
        .build()?;
    scheduler.add(job).await?;
    Ok(())
}
