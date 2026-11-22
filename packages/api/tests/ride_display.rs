//! `ride_display_state`: the revision every snapshot of a ride is numbered
//! from, the tombstone that stops a finished ride being shown again, and the
//! delivery ledger the reaper retries from. These are database guarantees
//! (one statement assigns the revision and reads the status; the terminal
//! guard is a WHERE on the row), so they are tested against real Postgres.

mod common;

use api::ride_display::store;
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

async fn set_status(db: &Database, ride_id: &str, status: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_requests \
             SET request_status = $1::ride_request_status WHERE id = $2",
            vec![status.into(), ride_id.into()],
        ))
        .await
        .expect("set ride status");
}

async fn make_due(db: &Database, ride_id: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_display_state \
             SET next_attempt_at = NOW() - INTERVAL '1 second' \
             WHERE ride_id = $1",
            vec![ride_id.into()],
        ))
        .await
        .expect("make retry due");
}

async fn accepted_ride(db: &Database) -> (String, String, String) {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    let ride = seed_ride_request(db, &rider, &driver, 500, "Accepted").await;
    (ride, rider, driver)
}

async fn needs_repair(db: &Database, ride_id: &str) -> bool {
    store::needing_repair(db, 5, 10_000)
        .await
        .expect("scan")
        .iter()
        .any(|id| id == ride_id)
}

#[tokio::test]
async fn revisions_start_at_one_and_only_go_up() {
    let db = connect().await;
    let (ride, rider, _) = accepted_ride(&db).await;

    let first = store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(first.rider_id, rider);
    assert_eq!(first.seen_status, "Accepted");
    assert!(!first.terminal);

    let second = store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    assert_eq!(second.revision, 2);
}

#[tokio::test]
async fn a_ride_that_does_not_exist_has_no_display() {
    let db = connect().await;
    assert!(
        store::claim(&db, "01NOSUCHRIDE00000000000000", None, true)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn concurrent_claims_never_share_a_revision() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;

    let claims = futures::future::join_all((0..32).map(|i| {
        let db = db.clone();
        let ride = ride.clone();
        async move {
            store::claim(&db, &ride, None, i % 2 == 0)
                .await
                .unwrap()
                .unwrap()
                .revision
        }
    }))
    .await;

    let mut revisions = claims.clone();
    revisions.sort_unstable();
    assert_eq!(revisions, (1..=32).collect::<Vec<i64>>());
}

#[tokio::test]
async fn each_revision_sees_the_status_committed_before_it() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;

    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    set_status(&db, &ride, "Inprogress").await;
    let started = store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    assert_eq!(started.seen_status, "Inprogress");
    assert_eq!(started.revision, 2);
}

#[tokio::test]
async fn the_first_arrival_is_kept() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;

    let arrived_at = chrono::Utc::now() - chrono::Duration::minutes(2);
    let arrived = store::claim(&db, &ride, Some(arrived_at), true)
        .await
        .unwrap()
        .unwrap();
    assert!(arrived.driver_arrived_at.is_some());

    let again = store::claim(&db, &ride, Some(chrono::Utc::now()), true)
        .await
        .unwrap()
        .unwrap();
    let kept = again.driver_arrived_at.unwrap();
    assert!((kept - arrived_at).num_milliseconds().abs() < 5);

    let routine = store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    assert!(routine.driver_arrived_at.is_some());
}

#[tokio::test]
async fn nothing_follows_a_terminal_revision() {
    let db = connect().await;
    for end in ["Completed", "Canceled", "Expired", "Failed"] {
        let (ride, _, _) = accepted_ride(&db).await;
        store::claim(&db, &ride, None, true).await.unwrap().unwrap();

        set_status(&db, &ride, end).await;
        let last = store::claim(&db, &ride, None, true).await.unwrap().unwrap();
        assert!(last.terminal, "{end} should be terminal");
        assert_eq!(last.revision, 2);

        // A late tracking tick, a retry, a read: none gets a revision.
        assert!(store::claim(&db, &ride, None, false).await.unwrap().is_none());
        assert!(store::claim(&db, &ride, None, true).await.unwrap().is_none());

        // Not even if the status were somehow moved back.
        set_status(&db, &ride, "Accepted").await;
        assert!(store::claim(&db, &ride, None, true).await.unwrap().is_none());
        let row = store::load(&db, &ride).await.unwrap().unwrap();
        assert!(row.terminal);
        assert_eq!(row.revision, 2);
    }
}

#[tokio::test]
async fn a_terminal_revision_is_owed_even_from_a_routine_claim() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    store::mark_dispatched(&db, &ride, 1).await.unwrap();

    // The end-of-ride hook never ran; a tracking tick is the first to notice.
    set_status(&db, &ride, "Completed").await;
    let last = store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    assert!(last.terminal);

    let row = store::load(&db, &ride).await.unwrap().unwrap();
    assert_eq!(row.must_deliver_revision, last.revision);
    assert!(row.dispatched_revision < row.must_deliver_revision);
}

#[tokio::test]
async fn a_status_the_display_missed_is_found_for_repair() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    store::mark_dispatched(&db, &ride, 1).await.unwrap();
    assert!(!needs_repair(&db, &ride).await);

    // The process died between the cancel committing and its hook running.
    set_status(&db, &ride, "Canceled").await;
    assert!(needs_repair(&db, &ride).await);

    let repaired = store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    assert!(repaired.terminal);
    store::mark_dispatched(&db, &ride, repaired.revision).await.unwrap();
    assert!(!needs_repair(&db, &ride).await);
}

#[tokio::test]
async fn a_routine_snapshot_is_never_owed() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    store::mark_dispatched(&db, &ride, 1).await.unwrap();

    store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    assert_eq!(store::mark_failed(&db, &ride, 5).await.unwrap(), None);
    assert!(!needs_repair(&db, &ride).await);
}

#[tokio::test]
async fn an_owed_snapshot_is_retried_with_backoff_and_then_given_up_on() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();

    for attempt in 1..=5 {
        assert_eq!(
            store::mark_failed(&db, &ride, 5).await.unwrap(),
            Some(attempt)
        );
        // Backing off: not due again straight away.
        assert!(!needs_repair(&db, &ride).await, "attempt {attempt}");
        make_due(&db, &ride).await;
        assert_eq!(needs_repair(&db, &ride).await, attempt < 5);
    }
}

#[tokio::test]
async fn a_new_lifecycle_change_reopens_an_abandoned_delivery() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    for _ in 0..5 {
        store::mark_failed(&db, &ride, 5).await.unwrap();
    }
    make_due(&db, &ride).await;
    assert!(!needs_repair(&db, &ride).await);

    set_status(&db, &ride, "Inprogress").await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    assert_eq!(store::mark_failed(&db, &ride, 5).await.unwrap(), Some(1));
}

#[tokio::test]
async fn a_later_delivery_settles_every_earlier_one() {
    let db = connect().await;
    let (ride, _, _) = accepted_ride(&db).await;
    store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    store::mark_failed(&db, &ride, 5).await.unwrap();

    // Snapshots are self-contained, so a newer one that got through carries
    // everything the failed one did.
    let later = store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    store::mark_dispatched(&db, &ride, later.revision).await.unwrap();
    make_due(&db, &ride).await;
    assert!(!needs_repair(&db, &ride).await);

    // And an old delivery reported late never moves the ledger backwards.
    store::mark_dispatched(&db, &ride, 1).await.unwrap();
    let row = store::load(&db, &ride).await.unwrap().unwrap();
    assert_eq!(row.dispatched_revision, later.revision);
}

#[tokio::test]
async fn the_cached_driver_is_returned_with_the_next_claim() {
    let db = connect().await;
    let (ride, _, driver) = accepted_ride(&db).await;
    let first = store::claim(&db, &ride, None, true).await.unwrap().unwrap();
    assert_eq!(first.assignment_id, None);
    assert_eq!(first.driver_display, None);

    let display = store::driver_display(&db, &driver)
        .await
        .unwrap()
        .expect("the driver has a profile");
    assert_eq!(display.name, "Test R.");
    store::set_assignment(&db, &ride, &driver, &display).await.unwrap();

    let next = store::claim(&db, &ride, None, false).await.unwrap().unwrap();
    assert_eq!(next.assignment_id.as_deref(), Some(driver.as_str()));
    assert_eq!(next.driver_display, Some(display));
}
