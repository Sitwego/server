//! Who is allowed to work.
//!
//! Needs a REAL PostgreSQL. The database is shared between concurrently running
//! tests, so every assertion is scoped to a driver the test created.
//!
//! Before this existed, none of these states stopped anybody: a valid JWT was
//! the only thing the driver API checked, so "deactivated" and "suspended" both
//! meant "still working, just differently recorded".

mod common;

use api::queries::work_eligibility::{
    WorkBlock, driver_work_block, work_block_for,
};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use utils::gen_strings::ulid_string;

use common::{connect, seed_driver};

async fn set_activated(db: &Database, driver_id: &str, activated: bool) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE driver SET activated = $2 WHERE id = $1",
            vec![driver_id.into(), activated.into()],
        ))
        .await
        .expect("set activated");
}

/// `is_plan_active` is nullable, so the fixture takes an Option to cover the
/// state a pre-column subscription row can still be in.
async fn seed_subscription(
    db: &Database,
    driver_id: &str,
    is_plan_active: Option<bool>,
) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO subscriptions (id, driver_id, is_plan_active) \
             VALUES ($1, $2, $3)",
            vec![
                ulid_string().into(),
                driver_id.into(),
                is_plan_active.into(),
            ],
        ))
        .await
        .expect("seed subscription");
}

/// The ordinary case: an activated driver on a live plan.
#[tokio::test]
async fn an_activated_driver_on_a_live_plan_may_work() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, Some(true)).await;

    assert_eq!(driver_work_block(&db, &driver).await.unwrap(), None);
}

/// A driver who has never been activated must not be able to start working
/// just because they hold a token.
#[tokio::test]
async fn an_unactivated_driver_is_blocked() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_subscription(&db, &driver, Some(true)).await;

    assert_eq!(
        driver_work_block(&db, &driver).await.unwrap(),
        Some(WorkBlock::NotActivated)
    );
}

/// Revoking an activation must take effect, rather than waiting out a 90-day
/// token.
#[tokio::test]
async fn a_revoked_activation_blocks() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, Some(true)).await;
    assert_eq!(driver_work_block(&db, &driver).await.unwrap(), None);

    set_activated(&db, &driver, false).await;

    assert_eq!(
        driver_work_block(&db, &driver).await.unwrap(),
        Some(WorkBlock::NotActivated)
    );
}

/// Admin suspend flips `is_plan_active`. Until now that stopped the billing
/// accrual and nothing else.
#[tokio::test]
async fn a_suspended_plan_blocks() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, Some(false)).await;

    assert_eq!(
        driver_work_block(&db, &driver).await.unwrap(),
        Some(WorkBlock::PlanSuspended)
    );
}

/// Not being activated outranks the plan: it is the more fundamental state, and
/// the message that sends the driver to their documents rather than to billing.
#[tokio::test]
async fn deactivation_is_reported_ahead_of_suspension() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_subscription(&db, &driver, Some(false)).await;

    assert_eq!(
        driver_work_block(&db, &driver).await.unwrap(),
        Some(WorkBlock::NotActivated)
    );
}

/// Having no subscription row is not an admin decision to suspend anyone, so it
/// must not read as one. `activated` remains the only gate.
#[tokio::test]
async fn no_subscription_row_is_not_a_suspension() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;

    assert_eq!(driver_work_block(&db, &driver).await.unwrap(), None);
}

/// `is_plan_active` is nullable. A NULL is unknown, not suspended — reading it
/// as suspended would lock out any row that predates the column.
#[tokio::test]
async fn a_null_plan_flag_is_not_a_suspension() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, None).await;

    assert_eq!(driver_work_block(&db, &driver).await.unwrap(), None);
}

/// Should be unreachable — the id comes from a signed token — but failing
/// closed is the safer way to be surprised.
#[tokio::test]
async fn an_unknown_driver_is_blocked() {
    let db = connect().await;

    assert_eq!(
        driver_work_block(&db, &ulid_string()).await.unwrap(),
        Some(WorkBlock::NotActivated)
    );
}

// ------------------------------------------------------------- shadow ----

/// The default. Shipping this enforcing would have stopped every driver whose
/// subscription predates `202508151412399_sub_plans.sql` — that migration added
/// `is_plan_active BOOLEAN DEFAULT FALSE`, and Postgres backfills existing rows
/// with the default, so they all read as suspended while working fine.
#[tokio::test]
async fn shadow_mode_reports_without_blocking() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_subscription(&db, &driver, Some(false)).await;

    // The underlying judgement is unchanged...
    assert_eq!(
        driver_work_block(&db, &driver).await.unwrap(),
        Some(WorkBlock::NotActivated)
    );
    // ...but with the switch off, nobody is stopped.
    assert_eq!(
        work_block_for(&db, &driver, false, "go_online").await.unwrap(),
        None
    );
}

/// And with it on, the same driver is stopped.
#[tokio::test]
async fn enforcing_mode_blocks() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, Some(false)).await;

    assert_eq!(
        work_block_for(&db, &driver, true, "accept_ride").await.unwrap(),
        Some(WorkBlock::PlanSuspended)
    );
}

/// An eligible driver is unaffected either way — the switch must not be able to
/// block someone who is fine.
#[tokio::test]
async fn an_eligible_driver_passes_in_both_modes() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_activated(&db, &driver, true).await;
    seed_subscription(&db, &driver, Some(true)).await;

    for enforced in [false, true] {
        assert_eq!(
            work_block_for(&db, &driver, enforced, "go_online").await.unwrap(),
            None,
            "enforced={enforced}"
        );
    }
}
