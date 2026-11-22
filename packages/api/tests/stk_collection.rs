//! STK collection: a driver's subscription debt is cleared only by a callback
//! for a prompt the server sent, for at least the amount the server asked,
//! and only once.
//!
//! Before this, the callback cleared the debt whatever it carried, and the
//! driver chose the amount — so KSh 1, or a hand-written "success" for a
//! cancelled prompt, wiped the subscription.

mod common;

use api::queries::stk_collection::{
    PendingStk, StkCallback, StkCollectionQueries, StkResolution,
};
use common::{connect, seed_driver};
use db_store::Database;
use rust_decimal::Decimal;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use utils::gen_strings::ulid_string;

async fn seed_subscription(db: &Database, driver_id: &str, due: i64) -> String {
    let id = ulid_string();
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO subscriptions
                (id, driver_id, amount_due, is_plan_active, is_on_free_trial)
            VALUES ($1, $2, $3, TRUE, FALSE)
            "#,
            [id.clone().into(), driver_id.into(), due.into()],
        ))
        .await
        .expect("seed subscription");
    id
}

async fn set_due(db: &Database, sub_id: &str, due: i64) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE subscriptions SET amount_due = $1 WHERE id = $2",
            [due.into(), sub_id.into()],
        ))
        .await
        .unwrap();
}

async fn amount_due(db: &Database, sub_id: &str) -> Decimal {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT amount_due FROM subscriptions WHERE id = $1",
            [sub_id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "amount_due")
        .unwrap()
}

async fn ipn_status(db: &Database, checkout: &str) -> String {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT payment_status FROM ipn WHERE checkout_request_id = $1",
            [checkout.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "payment_status")
        .unwrap()
}

struct Prompt {
    driver: String,
    sub: String,
    checkout: String,
    merchant: String,
}

/// A driver owing `due`, with a pending prompt for exactly that.
async fn prompt_for(db: &Database, due: i64) -> Prompt {
    let driver = seed_driver(db).await;
    let sub = seed_subscription(db, &driver, due).await;
    let prompt = Prompt {
        driver,
        sub,
        checkout: format!("ws_CO_{}", ulid_string()),
        merchant: format!("m-{}", ulid_string()),
    };
    let recorded = db
        .record_pending_stk(PendingStk {
            driver_id: prompt.driver.clone(),
            subscription_id: prompt.sub.clone(),
            checkout_request_id: prompt.checkout.clone(),
            merchant_request_id: prompt.merchant.clone(),
            expected_amount: Decimal::from(due),
            phone_number: "254700000000".to_string(),
        })
        .await
        .unwrap();
    assert!(recorded);
    prompt
}

fn paid(p: &Prompt, amount: Option<i64>) -> StkCallback {
    StkCallback {
        checkout_request_id: p.checkout.clone(),
        merchant_request_id: p.merchant.clone(),
        result_code: Some(0),
        result_desc: Some("ok".to_string()),
        amount: amount.map(Decimal::from),
        receipt: Some("TI74VBMJ92".to_string()),
        transaction_date: Some(20261027201500),
        phone_number: Some("254700000000".to_string()),
    }
}

#[tokio::test]
async fn paying_in_full_clears_the_debt_and_the_app_sees_it() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;

    assert_eq!(db.paid_stk(&p.driver, &p.checkout).await.unwrap(), None);
    let res = db.resolve_stk(paid(&p, Some(200))).await.unwrap();

    assert_eq!(res, StkResolution::Credited);
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::ZERO);
    assert_eq!(ipn_status(&db, &p.checkout).await, "success");
    assert!(db.paid_stk(&p.driver, &p.checkout).await.unwrap().is_some());
}

#[tokio::test]
async fn paying_one_shilling_clears_nothing() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;

    let res = db.resolve_stk(paid(&p, Some(1))).await.unwrap();

    assert_eq!(res, StkResolution::Underpaid);
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(200));
    assert_eq!(ipn_status(&db, &p.checkout).await, "underpaid");
    assert_eq!(db.paid_stk(&p.driver, &p.checkout).await.unwrap(), None);
}

/// What a forgery for a cancelled prompt looks like: ResultCode 0, no
/// metadata.
#[tokio::test]
async fn a_success_with_no_amount_clears_nothing() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;

    let res = db.resolve_stk(paid(&p, None)).await.unwrap();

    assert_eq!(res, StkResolution::Underpaid);
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(200));
}

/// The replay bug: a success callback sent again after the nightly accrual
/// must not wipe the new debt.
#[tokio::test]
async fn a_replayed_callback_changes_nothing() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    assert_eq!(
        db.resolve_stk(paid(&p, Some(200))).await.unwrap(),
        StkResolution::Credited
    );
    set_due(&db, &p.sub, 340).await;

    let res = db.resolve_stk(paid(&p, Some(200))).await.unwrap();

    assert_eq!(res, StkResolution::AlreadyResolved);
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(340));
}

#[tokio::test]
async fn a_callback_for_a_prompt_we_never_sent_is_ignored() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    let mut forged = paid(&p, Some(200));
    forged.checkout_request_id = format!("ws_CO_{}", ulid_string());

    let res = db.resolve_stk(forged).await.unwrap();

    assert_eq!(res, StkResolution::Unknown);
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(200));
}

#[tokio::test]
async fn a_mismatched_merchant_id_leaves_the_prompt_pending() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    let mut forged = paid(&p, Some(200));
    forged.merchant_request_id = "m-someone-else".to_string();

    let res = db.resolve_stk(forged).await.unwrap();

    assert_eq!(res, StkResolution::Mismatch);
    assert_eq!(ipn_status(&db, &p.checkout).await, "pending");
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(200));
}

#[tokio::test]
async fn a_cancelled_prompt_is_recorded_and_clears_nothing() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    let mut cancelled = paid(&p, None);
    cancelled.result_code = Some(1032);

    let res = db.resolve_stk(cancelled).await.unwrap();

    assert_eq!(res, StkResolution::NotPaid);
    assert_eq!(ipn_status(&db, &p.checkout).await, "canceled");
    assert_eq!(amount_due(&db, &p.sub).await, Decimal::from(200));
}

/// Safaricom retries arrive together; exactly one may credit.
#[tokio::test]
async fn concurrent_duplicate_callbacks_credit_once() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;

    let attempts = (0..8).map(|_| db.resolve_stk(paid(&p, Some(200))));
    let results = futures::future::join_all(attempts).await;

    let credited = results
        .into_iter()
        .map(|r| r.unwrap())
        .filter(|r| *r == StkResolution::Credited)
        .count();
    assert_eq!(credited, 1);
}

#[tokio::test]
async fn recording_the_same_prompt_twice_is_a_no_op() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;

    let again = db
        .record_pending_stk(PendingStk {
            driver_id: p.driver.clone(),
            subscription_id: p.sub.clone(),
            checkout_request_id: p.checkout.clone(),
            merchant_request_id: p.merchant.clone(),
            expected_amount: Decimal::ONE,
            phone_number: "254700000000".to_string(),
        })
        .await
        .unwrap();

    assert!(!again);
    // The first record's amount stands.
    assert_eq!(
        db.resolve_stk(paid(&p, Some(1))).await.unwrap(),
        StkResolution::Underpaid
    );
}

/// The old reset ignored the driver and reset whatever subscription id it was
/// handed.
#[tokio::test]
async fn a_payment_only_ever_resets_its_own_drivers_subscription() {
    let db = connect().await;
    let victim = seed_driver(&db).await;
    let victims_sub = seed_subscription(&db, &victim, 500).await;
    let payer = seed_driver(&db).await;
    let checkout = format!("ws_CO_{}", ulid_string());
    let merchant = format!("m-{}", ulid_string());
    db.record_pending_stk(PendingStk {
        driver_id: payer.clone(),
        subscription_id: victims_sub.clone(),
        checkout_request_id: checkout.clone(),
        merchant_request_id: merchant.clone(),
        expected_amount: Decimal::ONE,
        phone_number: "254700000000".to_string(),
    })
    .await
    .unwrap();

    db.resolve_stk(StkCallback {
        checkout_request_id: checkout,
        merchant_request_id: merchant,
        result_code: Some(0),
        amount: Some(Decimal::ONE),
        ..Default::default()
    })
    .await
    .unwrap();

    assert_eq!(amount_due(&db, &victims_sub).await, Decimal::from(500));
}

#[tokio::test]
async fn the_payment_poll_only_answers_the_paying_driver() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    db.resolve_stk(paid(&p, Some(200))).await.unwrap();
    let other = seed_driver(&db).await;

    assert_eq!(db.paid_stk(&other, &p.checkout).await.unwrap(), None);
}

#[tokio::test]
async fn a_recent_pending_prompt_is_found_for_reuse() {
    let db = connect().await;
    let p = prompt_for(&db, 200).await;
    let since = chrono::Utc::now() - chrono::Duration::seconds(90);

    let found = db
        .pending_stk_since(&p.driver, "254700000000", since)
        .await
        .unwrap()
        .map(|r| r.checkout_request_id);
    assert_eq!(found.as_deref(), Some(p.checkout.as_str()));

    let other_phone =
        db.pending_stk_since(&p.driver, "254711111111", since).await.unwrap();
    assert!(other_phone.is_none());

    db.resolve_stk(paid(&p, Some(200))).await.unwrap();
    let after =
        db.pending_stk_since(&p.driver, "254700000000", since).await.unwrap();
    assert!(after.is_none());
}
