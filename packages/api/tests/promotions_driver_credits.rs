//! "Sitwego owes me for these rides" — and whether that is still true.
//!
//! The driver's payout screen lists every ride they drove at a discounted fare
//! and counts the ones they have not been compensated for. Settlement pays the
//! platform's share into the wallet the moment the trip ends, so the honest
//! reading of *compensated* is not "the credit was written" — it is **the money
//! left the wallet and reached the driver's phone**.
//!
//! That answer cannot be read off any single row. The wallet is one pooled
//! balance holding promotion credits and referral rewards together, and a
//! payout drains the pool rather than any particular ride, so the mapping from
//! withdrawals back to rides is a FIFO watermark over the whole ledger. These
//! tests exist because that is easy to write in a way that looks right and
//! quietly reports a debt as settled — see
//! [`an_earlier_referral_reward_absorbs_the_withdrawal_first`], which is the
//! one that fails if the ladder is built from promotion credits alone.

mod common;

use api::promotions::eligibility::RideContext;
use api::queries::payouts::{PayoutLimits, PayoutOutcome, PayoutQueries};
use api::queries::promotion_credits::{CreditStatus, DriverCreditQueries};
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
};
use api::queries::wallet::credit_wallet;
use api::schemas::promotions::{PromotionChannel, PromotionDiscountType};
use common::{
    PromotionSpec, connect, seed_driver, seed_promotion, seed_ride,
    seed_ride_request, seed_rider,
};
use db_store::Database;
use rust_decimal::Decimal;

const PICKUP: (f64, f64) = (-1.286389, 36.817223);
const TOLERANCE: i64 = 50;
const LIMITS: PayoutLimits = PayoutLimits {
    minimum: 100,
    daily_cap: 20_000,
};

/// A campaign that takes KES 200 off a fare, which is over the payout minimum —
/// so one discounted ride is enough to fund a real withdrawal.
fn two_hundred_off() -> PromotionSpec {
    PromotionSpec {
        discount_type: PromotionDiscountType::FixedAmount,
        value: 200,
        ..Default::default()
    }
}

/// Drives one discounted ride to completion for `driver` and settles it, which
/// is what puts the platform's share in their wallet. Returns the ride id.
///
/// A fresh rider each time: the default campaign allows one redemption per
/// rider, and these tests need several rides against one driver.
async fn settled_discounted_ride(
    db: &Database,
    promo_id: &str,
    driver: &str,
    fare: i64,
) -> String {
    let rider = seed_rider(db).await;
    let ride_id = seed_ride_request(db, &rider, driver, fare, "Accepted").await;

    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: promo_id.to_string(),
            rider_id: rider.clone(),
            ride_id: ride_id.clone(),
            ride: RideContext {
                ride_type: "Swift".to_string(),
                estimated_fare: fare,
                channel: PromotionChannel::SitwegoApp,
                geo_ok: true,
            },
            pickup: PICKUP,
            phone_hash: None,
            device_id: None,
        })
        .await
        .expect("reserve");
    assert!(
        matches!(outcome, ReservationOutcome::Reserved(_)),
        "setup failed to reserve: {outcome:?}"
    );

    seed_ride(db, &ride_id, &rider, driver, fare, "Completed").await;
    db.settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    ride_id
}

/// Withdraw `amount` and drive the payout to a terminal `paid`, as a completed
/// M-Pesa disbursement would.
async fn withdraw_and_complete(db: &Database, driver: &str, amount: i64) {
    let payout = db
        .request_payout(driver, Decimal::from(amount), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("withdrawal should be accepted");

    db.mark_payout_acked(&payout.id, "AG_CONV_1").await.expect("ack");

    let resolved = db
        .resolve_payout(
            &payout.originator_conversation_id,
            PayoutOutcome::paid(Some("QK12345678".to_string()), None),
        )
        .await
        .expect("resolve");
    assert!(resolved, "the payout should have moved to a terminal state");
}

#[tokio::test]
async fn a_settled_discounted_ride_is_money_the_driver_has_not_had_yet() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;
    let ride_id = settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(report.summary.total_rides, 1);
    assert_eq!(
        report.summary.awaiting_payout, 1,
        "the driver handed over KES 200 of fare and is owed it back"
    );
    assert_eq!(report.summary.paid_out, 0);
    assert_eq!(report.summary.total_discount, Decimal::from(200));

    let ride = &report.rides[0];
    assert_eq!(ride.ride_id, ride_id);
    assert_eq!(ride.status, CreditStatus::AwaitingPayout);
    assert_eq!(ride.discount, Decimal::from(200));
    // D1: the ride is listed at what the driver EARNED, not at the reduced
    // amount the rider handed over.
    assert_eq!(
        ride.fare,
        Decimal::from(400),
        "the driver would be shown the discounted fare as their earnings"
    );
    assert_eq!(ride.currency, "KES");
}

#[tokio::test]
async fn a_completed_payout_clears_the_ride_from_the_count_but_not_the_list() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;
    settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    withdraw_and_complete(&db, &driver, 200).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(
        report.summary.awaiting_payout, 0,
        "the money reached the driver's phone; they are not still owed it"
    );
    assert_eq!(report.summary.paid_out, 1);
    assert_eq!(report.summary.total_discount, Decimal::ZERO);

    // But the ride itself stays. A driver who cashes out should not watch the
    // record of what the money was for vanish along with it.
    assert_eq!(report.summary.total_rides, 1);
    assert_eq!(report.rides.len(), 1);
    assert_eq!(report.rides[0].status, CreditStatus::PaidOut);
}

/// A requested payout has left the wallet but can still fail and reverse.
/// Reporting it as paid tells a driver they have been compensated with money
/// that may yet come back — and if it does, they are owed it twice over.
#[tokio::test]
async fn money_still_in_flight_is_not_money_received() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;
    settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    let payout = db
        .request_payout(&driver, Decimal::from(200), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");
    db.mark_payout_acked(&payout.id, "AG_CONV_1").await.expect("ack");

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(report.rides[0].status, CreditStatus::InTransit);
    assert_eq!(report.summary.in_transit, 1);
    assert_eq!(report.summary.paid_out, 0);
    assert_eq!(
        report.summary.total_discount,
        Decimal::from(200),
        "money in flight is still money the driver has not got"
    );
}

/// A failed payout credits the balance back as `payout_reversal`. That returned
/// money was never earned, so it must not advance the FIFO ladder — counting it
/// would discharge a credit nobody was ever paid.
#[tokio::test]
async fn a_reversed_payout_puts_the_ride_back_in_the_count() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;
    settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    let payout = db
        .request_payout(&driver, Decimal::from(200), "254712345678", LIMITS)
        .await
        .expect("request")
        .expect("accepted");
    db.resolve_payout(
        &payout.originator_conversation_id,
        PayoutOutcome::failed(Some(2001), Some("insufficient funds".into())),
    )
    .await
    .expect("resolve");

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(
        report.rides[0].status,
        CreditStatus::AwaitingPayout,
        "a withdrawal that failed left the ride marked as compensated"
    );
    assert_eq!(report.summary.awaiting_payout, 1);
    assert_eq!(report.summary.paid_out, 0);
    assert_eq!(report.summary.total_discount, Decimal::from(200));
}

/// The test the whole FIFO design exists for.
///
/// The wallet is pooled. A referral reward earned *before* the discounted ride
/// is first in the queue, so a withdrawal that only covers one credit pays out
/// the referral — not the ride. A ladder built from `platform_funded_credits`
/// alone cannot see the referral at all, would bill the withdrawal against the
/// ride instead, and would tell a driver they have been paid for a discount
/// that is still sitting in their balance.
#[tokio::test]
async fn an_earlier_referral_reward_absorbs_the_withdrawal_first() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;

    // Backdated so the ordering is a fact about the ledger rather than a race
    // between two calls in the same millisecond.
    credit_wallet(
        db.conn(),
        &driver,
        Decimal::from(200),
        "referral_reward",
        Some(&utils::gen_strings::ulid_string()),
        chrono::Utc::now().fixed_offset() - chrono::Duration::hours(1),
    )
    .await
    .expect("seed referral reward");

    settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    // Balance is 400; the driver takes out 200. FIFO spends the referral.
    withdraw_and_complete(&db, &driver, 200).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(
        report.rides[0].status,
        CreditStatus::AwaitingPayout,
        "the withdrawal was billed against the ride when it paid out the \
         referral reward — the driver is still owed for this ride"
    );
    assert_eq!(report.summary.awaiting_payout, 1);
    assert_eq!(report.summary.total_discount, Decimal::from(200));
}

/// A withdrawal that only partly covers a credit leaves it owed. Rounding this
/// the other way would report a ride as compensated on the strength of a
/// payment that did not cover it.
#[tokio::test]
async fn a_partly_covered_ride_is_still_owed() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;
    settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    withdraw_and_complete(&db, &driver, 150).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(report.rides[0].status, CreditStatus::AwaitingPayout);
    assert_eq!(report.summary.awaiting_payout, 1);
}

/// Two rides, one withdrawal covering the older one. FIFO must discharge them
/// oldest-first rather than all-or-nothing.
#[tokio::test]
async fn a_withdrawal_clears_the_oldest_rides_first() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;

    let older = settled_discounted_ride(&db, &promo_id, &driver, 400).await;
    let newer = settled_discounted_ride(&db, &promo_id, &driver, 400).await;

    withdraw_and_complete(&db, &driver, 200).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert_eq!(report.summary.total_rides, 2);
    assert_eq!(report.summary.paid_out, 1);
    assert_eq!(report.summary.awaiting_payout, 1);
    assert_eq!(report.summary.total_discount, Decimal::from(200));

    let status_of = |id: &str| {
        report
            .rides
            .iter()
            .find(|r| r.ride_id == id)
            .unwrap_or_else(|| panic!("ride {id} missing from the report"))
            .status
    };
    assert_eq!(status_of(&older), CreditStatus::PaidOut);
    assert_eq!(status_of(&newer), CreditStatus::AwaitingPayout);
}

/// The list is newest-first and pages, but the counts are over the driver's
/// whole history. A count computed from the page would shrink as the driver
/// scrolled.
#[tokio::test]
async fn the_count_covers_everything_even_when_the_list_does_not() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;

    for _ in 0..3 {
        settled_discounted_ride(&db, &promo_id, &driver, 400).await;
    }

    let page =
        db.get_discounted_rides(&driver, 2, 0).await.expect("discounted rides");

    assert_eq!(page.rides.len(), 2, "the page should be honoured");
    assert_eq!(page.summary.total_rides, 3);
    assert_eq!(page.summary.awaiting_payout, 3);
    assert_eq!(page.summary.total_discount, Decimal::from(600));

    let rest =
        db.get_discounted_rides(&driver, 2, 2).await.expect("discounted rides");
    assert_eq!(rest.rides.len(), 1);
    assert_eq!(rest.summary.awaiting_payout, 3);

    // An offset past the end is an empty page, not an error or a panic.
    let past_end = db
        .get_discounted_rides(&driver, 2, 99)
        .await
        .expect("discounted rides");
    assert!(past_end.rides.is_empty());
    assert_eq!(past_end.summary.total_rides, 3);
}

#[tokio::test]
async fn another_drivers_discounts_are_not_visible() {
    let db = connect().await;
    let mine = seed_driver(&db).await;
    let theirs = seed_driver(&db).await;
    let promo_id = seed_promotion(&db, two_hundred_off()).await;

    let my_ride = settled_discounted_ride(&db, &promo_id, &mine, 400).await;
    let their_ride =
        settled_discounted_ride(&db, &promo_id, &theirs, 400).await;

    let report =
        db.get_discounted_rides(&mine, 20, 0).await.expect("discounted rides");

    assert_eq!(report.summary.total_rides, 1);
    assert_eq!(report.rides[0].ride_id, my_ride);
    assert!(
        report.rides.iter().all(|r| r.ride_id != their_ride),
        "one driver can read another driver's earnings"
    );
}

#[tokio::test]
async fn a_driver_who_has_never_had_a_discount_gets_an_empty_report() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let report = db
        .get_discounted_rides(&driver, 20, 0)
        .await
        .expect("discounted rides");

    assert!(report.rides.is_empty());
    assert_eq!(report.summary.total_rides, 0);
    assert_eq!(report.summary.awaiting_payout, 0);
    assert_eq!(report.summary.total_discount, Decimal::ZERO);
}
