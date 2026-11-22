//! The activated-driver count behind the admin overview card.
//!
//! The figure is counted over the WHOLE `driver` table, which puts this file at
//! odds with the harness rule that a test may only assert about rows it created
//! (see `common/mod.rs`) — the suite shares one database that also persists
//! between runs, so the absolute number here is nobody's to predict. So each
//! test reads the count, makes its own writes, reads again, and asserts only
//! the DIFFERENCE.
//!
//! A delta is only exact if nothing else moves the number in between, which
//! costs this file two concessions:
//!
//! - the tests below take [`ONE_AT_A_TIME`], because cargo runs the tests in a
//!   binary on parallel threads and they would otherwise land inside each
//!   other's before/after reads;
//! - nothing else in the suite may touch `driver.activated`, and today nothing
//!   does. If a test elsewhere starts flipping it, these deltas go flaky, and
//!   the repair is to make that test undo its own writes — not to loosen the
//!   assertions here into something that would pass whatever the query
//!   returned.

mod common;

use api::queries::admin::docs::AdminDocuments;
use api::queries::admin::drivers::AdminDrivers;
use common::{connect, seed_driver};

/// Serialises the tests in this binary so each one's before/after reads bracket
/// only its own writes.
///
/// An async mutex rather than `std::sync::Mutex`: the guard is held across
/// every `await` in a test, which is precisely what clippy's
/// `await_holding_lock` warns about for the blocking kind. It also has no
/// poisoning, so a panic in one test stays that test's failure instead of
/// turning the rest into `PoisonError` noise that hides the real assertion.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn an_activated_driver_joins_the_headcount() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let db = connect().await;
    let before = db.activated_driver_count().await.expect("count");

    let switched_on = seed_driver(&db).await;
    db.activate_driver(&switched_on, true).await.unwrap();

    // Registered and never activated: the count is of the working fleet, not
    // of everyone who ever signed up. Nothing is done to this row on purpose.
    let _still_signing_up = seed_driver(&db).await;

    let after = db.activated_driver_count().await.expect("count");

    assert_eq!(
        after - before,
        1,
        "only the driver an admin switched on should join the count"
    );
}

#[tokio::test]
async fn deactivating_a_driver_removes_them_again() {
    let _guard = ONE_AT_A_TIME.lock().await;
    let db = connect().await;

    let driver = seed_driver(&db).await;
    db.activate_driver(&driver, true).await.unwrap();
    let while_active = db.activated_driver_count().await.expect("count");

    db.activate_driver(&driver, false).await.unwrap();
    let after = db.activated_driver_count().await.expect("count");

    assert_eq!(
        while_active - after,
        1,
        "a driver switched back off leaves the count"
    );
}
