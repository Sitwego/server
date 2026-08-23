//! Whether a driver is currently allowed to work.
//!
//! Until this existed, nothing on the driver-facing API looked at driver state
//! at all: a valid JWT was sufficient to go online and take rides. `activated`
//! was only ever echoed back in the profile response, and `is_plan_active`
//! gated billing accrual and nothing else — so "suspend" stopped charging a
//! driver without stopping them working, and revoking an activation took effect
//! whenever their 90-day token happened to expire.
//!
//! That also quietly undercut the DEVICE_IDENTITY work: Stage 1 collects
//! evidence about drivers re-registering to evade a ban, while a banned driver
//! had nothing to evade.
//!
//! Deliberately NOT enforced on read-only endpoints. A blocked driver has to be
//! able to open the app and see their documents, their subscription and their
//! earnings — that is how they find out what is wrong and fix it. Blocking the
//! screens that explain the block just turns it into a support ticket.

use db_store::Database;
use sea_orm::{DbBackend, FromQueryResult, Statement, Value};
use utils::Result;

/// Why a driver may not work right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkBlock {
    /// Never activated, or an admin revoked it.
    NotActivated,
    /// An admin suspended their billing.
    PlanSuspended,
}

impl WorkBlock {
    /// What the driver is told. Generic on purpose — it names the state, not
    /// the rule, and points at the one place that can resolve it.
    pub fn message(self) -> &'static str {
        match self {
            Self::NotActivated => {
                "Your account is not active yet. Check your documents in the \
                 app, or contact support."
            }
            Self::PlanSuspended => {
                "Your subscription is suspended. Settle your balance or \
                 contact support to go back online."
            }
        }
    }
}

#[derive(Debug, FromQueryResult)]
struct EligibilityRow {
    activated: bool,
    plan_active: bool,
}

/// Returns `None` when the driver may work, or the reason they may not.
///
/// One statement on the request path, by primary key. `set_plan_active` writes
/// every subscription row a driver has, so `bool_and` is the faithful reading
/// of "is any of them suspended"; a driver with no subscription row at all is
/// not *suspended* — absence is not an admin decision — so that case coalesces
/// to active and leaves `activated` as the only gate.
///
/// An unknown driver id is blocked rather than allowed. It should be
/// unreachable (the id comes from a signed token), and failing closed on a row
/// that does not exist is the safer of the two ways to be surprised.
pub async fn driver_work_block(
    db: &Database,
    driver_id: &str,
) -> Result<Option<WorkBlock>> {
    let row =
        EligibilityRow::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
        SELECT COALESCE(d.activated, FALSE) AS activated,
               COALESCE(
                   (SELECT bool_and(s.is_plan_active)
                      FROM subscriptions s
                     WHERE s.driver_id = d.id),
                   TRUE
               ) AS plan_active
          FROM driver d
         WHERE d.id = $1
        "#,
            vec![Value::String(Some(Box::new(driver_id.to_string())))],
        ))
        .one(db.conn())
        .await?;

    let Some(row) = row else {
        return Ok(Some(WorkBlock::NotActivated));
    };

    if !row.activated {
        return Ok(Some(WorkBlock::NotActivated));
    }
    if !row.plan_active {
        return Ok(Some(WorkBlock::PlanSuspended));
    }
    Ok(None)
}

/// The enforcement decision for one request, honouring the shadow switch.
///
/// Returns `Some(block)` only when `DRIVER_ELIGIBILITY_ENFORCED` is on. With it
/// off — the default — an ineligible driver is logged and allowed through.
///
/// This ships dark for a specific, checkable reason. `is_plan_active` was added
/// by `202508151412399_sub_plans.sql` as `BOOLEAN DEFAULT FALSE`, and in
/// Postgres that backfills every row that already existed. So every
/// subscription predating that migration reads as suspended today, and has been
/// working perfectly well ever since because nothing enforced it. Switching
/// this on without looking would stop those drivers earning, all at once, with
/// no warning. Run the census in `docs/driver-eligibility.md` first.
pub async fn work_block_for(
    db: &Database,
    driver_id: &str,
    enforced: bool,
    endpoint: &str,
) -> Result<Option<WorkBlock>> {
    let Some(block) = driver_work_block(db, driver_id).await? else {
        return Ok(None);
    };

    if enforced {
        tracing::info!(
            "tag=work_blocked endpoint={endpoint} driver_id={driver_id} \
             reason={block:?}"
        );
        Ok(Some(block))
    } else {
        // The number to read before flipping the switch: how many real drivers
        // this would have stopped, and for which reason.
        tracing::info!(
            "tag=work_would_block endpoint={endpoint} driver_id={driver_id} \
             reason={block:?}"
        );
        Ok(None)
    }
}
