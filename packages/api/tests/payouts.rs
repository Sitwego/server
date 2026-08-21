//! Withdrawing wallet money to M-Pesa.
//!
//! These tests are about one guarantee: **a driver's balance can be spent at
//! most once, and money that does not arrive comes back.** Everything below is
//! a way of trying to break that.
//!
//! The database is doing most of the work — a `FOR UPDATE` on the wallet row, a
//! partial unique index on in-flight payouts, and `UNIQUE(reference,
//! reference_id)` on the ledger — which is exactly why these run against a real
//! PostgreSQL rather than a mock. A mock would agree with whatever the code
//! believes, and the code believing the wrong thing is the failure mode.
//!
//! Nothing here talks to Safaricom. The B2C request itself is covered by the
//! serialization tests in `packages/payment`; what matters here is the money
//! moving correctly around it.

mod common;

use api::queries::payouts::{
    PayoutLimits, PayoutOutcome, PayoutQueries, PayoutRejection,
};
use api::queries::wallet::{WalletQueries, credit_wallet};
use api::schemas::driver_payouts::PayoutState;
use common::{connect, seed_driver};
use db_store::Database;
use rust_decimal::Decimal;

const LIMITS: PayoutLimits = PayoutLimits {
    minimum: 100,
    daily_cap: 20_000,
};

/// A driver with `amount` already in their wallet.
async fn funded_driver(db: &Database, amount: i64) -> String {
    let driver = seed_driver(db).await;
    credit_wallet(
        db.conn(),
        &driver,
        Decimal::from(amount),
        "test_seed",
        Some(&utils::gen_strings::ulid_string()),
        chrono::Utc::now().fixed_offset(),
    )
    .await
    .expect("seed wallet");
    driver
}

async fn balance(db: &Database, driver: &str) -> i64 {
    use num_traits::ToPrimitive;
    db.get_wallet_balance(driver)
        .await
        .expect("balance")
        .trunc()
        .to_i64()
        .expect("balance fits")
}

#[tokio::test]
async fn the_wallet_is_debited_before_anything_is_sent() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("should be accepted");

    // No network call has happened at this point, and the money has already
    // left the balance. That ordering is the whole safety property: a payout
    // that is sent but not yet debited is a payout that can be sent twice.
    assert_eq!(balance(&db, &driver).await, 200);
    assert_eq!(payout.state, PayoutState::Requested);
    assert_eq!(payout.amount.trunc().to_string(), "300");
    assert_eq!(payout.msisdn, "254712345678");
    // Our own correlation id, which is what a result callback will carry back.
    assert_eq!(payout.originator_conversation_id, payout.id);
}

#[tokio::test]
async fn a_second_withdrawal_cannot_spend_the_same_balance() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    db.request_payout(&driver, Decimal::from(400), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("first should be accepted");

    // The balance is now 100, and the first payout is still in flight. Both
    // facts independently forbid a second withdrawal; either rejection is
    // correct, but going through is not.
    let second = db
        .request_payout(&driver, Decimal::from(400), "254712345678", LIMITS)
        .await
        .expect("request");

    assert!(
        second.is_err(),
        "a second withdrawal drained a balance that was already spent"
    );
    assert_eq!(balance(&db, &driver).await, 100);
}

#[tokio::test]
async fn only_one_payout_may_be_in_flight_at_a_time() {
    let db = connect().await;
    // Plenty of balance, so the refusal can only come from the in-flight guard.
    let driver = funded_driver(&db, 5_000).await;

    db.request_payout(&driver, Decimal::from(100), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("first should be accepted");

    let second = db
        .request_payout(&driver, Decimal::from(100), "254712345678", LIMITS)
        .await
        .expect("request");

    assert_eq!(second.unwrap_err(), PayoutRejection::AlreadyInFlight);
    assert_eq!(balance(&db, &driver).await, 4_900);
}

#[tokio::test]
async fn a_failed_payout_gives_the_money_back_exactly_once() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");
    assert_eq!(balance(&db, &driver).await, 200);

    let applied = db
        .resolve_payout(
            &payout.originator_conversation_id,
            PayoutOutcome::failed(Some(2001), Some("Wrong PIN".into())),
        )
        .await
        .expect("resolve");
    assert!(applied);
    assert_eq!(balance(&db, &driver).await, 500, "the money must come back");

    // Safaricom retries callbacks. A replay must be a no-op — crediting again
    // would hand the driver money they never lost.
    let replay = db
        .resolve_payout(
            &payout.originator_conversation_id,
            PayoutOutcome::failed(Some(2001), Some("Wrong PIN".into())),
        )
        .await
        .expect("resolve replay");
    assert!(!replay, "a replayed callback should change nothing");
    assert_eq!(balance(&db, &driver).await, 500);
}

#[tokio::test]
async fn a_successful_payout_keeps_the_money_spent() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");

    db.mark_payout_acked(&payout.id, "AG_20260805_0000abc").await.expect("ack");

    db.resolve_payout(
        &payout.originator_conversation_id,
        PayoutOutcome::paid(Some("QKA81LK5CY".into()), Some("Success".into())),
    )
    .await
    .expect("resolve");

    // Paid means the driver has the cash; the balance must NOT be restored.
    assert_eq!(balance(&db, &driver).await, 200);

    let history = db.payout_history(&driver, 10, 0).await.expect("history");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, PayoutState::Paid);
    assert_eq!(
        history[0].mpesa_receipt_number.as_deref(),
        Some("QKA81LK5CY")
    );
    assert!(history[0].completed_at.is_some());
}

#[tokio::test]
async fn a_queue_timeout_returns_the_money() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(250), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");

    db.resolve_payout(
        &payout.originator_conversation_id,
        PayoutOutcome::timed_out(Some("queue timeout".into())),
    )
    .await
    .expect("resolve");

    assert_eq!(balance(&db, &driver).await, 500);
    let history = db.payout_history(&driver, 10, 0).await.expect("history");
    assert_eq!(history[0].state, PayoutState::TimedOut);
}

#[tokio::test]
async fn a_withdrawal_below_the_minimum_is_refused() {
    let db = connect().await;
    let driver = funded_driver(&db, 5_000).await;

    let result = db
        .request_payout(&driver, Decimal::from(50), "254712345678", LIMITS)
        .await
        .expect("request");

    assert_eq!(
        result.unwrap_err(),
        PayoutRejection::BelowMinimum { minimum: 100 }
    );
    assert_eq!(balance(&db, &driver).await, 5_000);
}

#[tokio::test]
async fn a_withdrawal_above_the_balance_is_refused() {
    let db = connect().await;
    let driver = funded_driver(&db, 200).await;

    let result = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request");

    assert!(matches!(
        result.unwrap_err(),
        PayoutRejection::InsufficientBalance { .. }
    ));
    assert_eq!(balance(&db, &driver).await, 200);
}

#[tokio::test]
async fn the_daily_cap_bounds_what_can_leave_an_account() {
    let db = connect().await;
    let driver = funded_driver(&db, 5_000).await;
    let limits = PayoutLimits {
        minimum: 100,
        daily_cap: 500,
    };

    let first = db
        .request_payout(&driver, Decimal::from(400), "254712345678", limits)
        .await
        .expect("request")
        .expect("accepted");
    // Resolve it so the in-flight guard is not what refuses the second one.
    db.resolve_payout(
        &first.originator_conversation_id,
        PayoutOutcome::paid(Some("QKA81LK5CY".into()), None),
    )
    .await
    .expect("resolve");

    let second = db
        .request_payout(&driver, Decimal::from(400), "254712345678", limits)
        .await
        .expect("request");

    assert!(matches!(
        second.unwrap_err(),
        PayoutRejection::DailyCapReached { cap: 500, .. }
    ));
    assert_eq!(balance(&db, &driver).await, 4_600);
}

#[tokio::test]
async fn a_reversed_payout_does_not_count_against_the_daily_cap() {
    let db = connect().await;
    let driver = funded_driver(&db, 5_000).await;
    let limits = PayoutLimits {
        minimum: 100,
        daily_cap: 500,
    };

    let first = db
        .request_payout(&driver, Decimal::from(400), "254712345678", limits)
        .await
        .expect("request")
        .expect("accepted");
    db.resolve_payout(
        &first.originator_conversation_id,
        PayoutOutcome::failed(Some(2001), None),
    )
    .await
    .expect("resolve");

    // Money that never left should not consume the driver's allowance —
    // otherwise a Safaricom failure would lock them out for the rest of the day.
    let second = db
        .request_payout(&driver, Decimal::from(400), "254712345678", limits)
        .await
        .expect("request");

    assert!(second.is_ok(), "a failed payout ate the daily cap");
    assert_eq!(balance(&db, &driver).await, 4_600);
}

#[tokio::test]
async fn a_callback_for_an_unknown_payout_changes_nothing() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    // Either a forged callback or money we have no record of sending. Both are
    // serious, and neither may move a balance.
    let applied = db
        .resolve_payout(
            "not-a-correlation-id-we-issued",
            PayoutOutcome::failed(Some(1), None),
        )
        .await
        .expect("resolve");

    assert!(!applied);
    assert_eq!(balance(&db, &driver).await, 500);
}

#[tokio::test]
async fn a_payout_that_was_never_sent_can_be_reversed() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");

    // The B2C call itself failed, so nothing can ever arrive. Reverse now
    // rather than leaving the driver's money in limbo for the reconciler.
    let reversed = db
        .reverse_payout(&payout.id, "B2C request failed")
        .await
        .expect("reverse");

    assert!(reversed);
    assert_eq!(balance(&db, &driver).await, 500);

    // And it is terminal — a late callback cannot re-credit.
    let late = db
        .resolve_payout(
            &payout.originator_conversation_id,
            PayoutOutcome::failed(Some(1), None),
        )
        .await
        .expect("resolve");
    assert!(!late);
    assert_eq!(balance(&db, &driver).await, 500);
}

#[tokio::test]
async fn only_payouts_past_the_threshold_are_reconciled() {
    let db = connect().await;
    let driver = funded_driver(&db, 500).await;

    let payout = db
        .request_payout(&driver, Decimal::from(300), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");

    // Fresh: the result callback still has time to arrive on its own, and
    // asking M-Pesa about every payout the instant it is made would be noise.
    let fresh = db.stale_payouts(10, 100).await.expect("scan");
    assert!(
        !fresh.iter().any(|p| p.id == payout.id),
        "a payout made moments ago is not stuck"
    );

    // A zero-minute threshold catches everything still in flight, which is what
    // the job would see once the payout has genuinely aged.
    let stale = db.stale_payouts(0, 100).await.expect("scan");
    assert!(stale.iter().any(|p| p.id == payout.id));

    // Resolved payouts drop out of the scan entirely.
    db.resolve_payout(
        &payout.originator_conversation_id,
        PayoutOutcome::paid(Some("QKA81LK5CY".into()), None),
    )
    .await
    .expect("resolve");
    let after = db.stale_payouts(0, 100).await.expect("scan");
    assert!(!after.iter().any(|p| p.id == payout.id));
}
