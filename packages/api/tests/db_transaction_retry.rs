//! `Database::transaction` retries a transaction Postgres aborted for a
//! conflict (SQLSTATE 40001), also when the body wrapped the error with
//! anyhow's `.context`, as `cancel_ride_request` does. Postgres raises the
//! codes here on request, so nothing depends on winning a race.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;
use common::connect;
use sea_orm::ConnectionTrait;

/// A real Postgres error with this SQLSTATE.
const RAISE: &str =
    "DO $$ BEGIN RAISE EXCEPTION 'test' USING ERRCODE = '{code}'; END $$";

/// Runs a transaction whose body fails with `code`, wrapped in `.context`,
/// on its first `failures` attempts. Returns the result and the attempts.
async fn run(code: &'static str, failures: usize) -> (bool, usize) {
    let db = connect().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let result = db
        .transaction(|tx| {
            let attempts = attempts.clone();
            async move {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                if attempt < failures {
                    tx.execute_unprepared(&RAISE.replace("{code}", code))
                        .await
                        .context("Ride does not exist")?;
                }
                Ok(())
            }
        })
        .await;
    (result.is_ok(), attempts.load(Ordering::SeqCst))
}

#[tokio::test]
async fn a_wrapped_conflict_is_retried() {
    assert_eq!(run("40001", 1).await, (true, 2));
}

#[tokio::test]
async fn a_wrapped_deadlock_is_retried() {
    assert_eq!(run("40P01", 2).await, (true, 3));
}

#[tokio::test]
async fn a_conflict_that_never_clears_gives_up() {
    // The first attempt plus six retries.
    assert_eq!(run("40001", usize::MAX).await, (false, 7));
}

#[tokio::test]
async fn a_wrapped_error_that_is_not_a_conflict_is_not_retried() {
    // unique_violation
    assert_eq!(run("23505", usize::MAX).await, (false, 1));
}
