//! What the DRIVER is told about a discounted ride.
//!
//! The accounting for a platform-funded discount was correct long before these
//! tests existed: the rider was charged less, the driver was credited the full
//! fare, and the gap became a credit against their subscription. What was
//! missing was telling the driver any of it. In a cash market that gap is not
//! cosmetic — the driver asks for KES 400, the rider hands over KES 350 because
//! the app promised a discount, and neither can prove the other wrong at the
//! roadside.
//!
//! So the assertions here are about *numbers a human is shown*, and above all
//! about the two never being confused: `collect_from_rider` is cash changing
//! hands, `you_earn` is income, and a driver shown one in place of the other
//! either loses money or starts an argument.

mod common;

use api::promotions::eligibility::RideContext;
use api::promotions::{DriverFareSplit, RiderFareBreakdown};
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
};
use api::schemas::promotion_redemptions::ReleaseReason;
use api::schemas::promotions::{PromotionChannel, PromotionDiscountType};
use common::{
    PromotionSpec, connect, seed_driver, seed_promotion, seed_ride,
    seed_ride_request, seed_rider,
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter,
    Statement,
};

const PICKUP: (f64, f64) = (-1.286389, 36.817223);
/// Matches the production default (`promotion_variance_tolerance_percent`).
const TOLERANCE: i64 = 50;

fn ride_ctx(fare: i64) -> RideContext {
    RideContext {
        ride_type: "Swift".to_string(),
        estimated_fare: fare,
        channel: PromotionChannel::SitwegoApp,
        geo_ok: true,
    }
}

/// A booked, discounted ride that has not started yet: a `ride_requests` row and
/// a reservation, but no `ride` row. Returns `(ride_id, rider, driver)`.
async fn booked_discounted_ride(
    db: &db_store::Database,
    promo_id: &str,
    fare: i64,
) -> (String, String, String) {
    let rider = seed_rider(db).await;
    // A real `driver` row, not just a profile: settlement credits the driver's
    // wallet, and `driver_wallets` FKs `driver(id)`.
    let driver = seed_driver(db).await;
    let ride_id =
        seed_ride_request(db, &rider, &driver, fare, "Accepted").await;

    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: promo_id.to_string(),
            rider_id: rider.clone(),
            ride_id: ride_id.clone(),
            ride: ride_ctx(fare),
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

    (ride_id, rider, driver)
}

/// The breakdown as the endpoint computes it, minus the HTTP layer.
async fn split(
    db: &db_store::Database,
    ride_id: &str,
    agreed_fare: i64,
) -> DriverFareSplit {
    db.driver_fare_split(ride_id, agreed_fare, true, TOLERANCE)
        .await
        .expect("driver fare split")
}

#[tokio::test]
async fn the_driver_is_told_what_to_collect_and_what_they_earn() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, _driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;

    let split = split(&db, &ride_id, 400).await;

    // The two numbers a driver acts on, and they must not be the same one.
    assert_eq!(
        split.collect_from_rider, 350,
        "the driver would demand cash the rider was never asked for"
    );
    assert_eq!(
        split.you_earn, 400,
        "D1 VIOLATED: the driver would be shown the discounted fare as income"
    );
    assert_eq!(split.platform_covers, 50);
    assert_eq!(split.promotion_id.as_deref(), Some(promo_id.as_str()));
    assert!(!split.settled, "the ride has not been settled yet");
}

#[tokio::test]
async fn a_ride_with_no_promotion_collects_exactly_what_it_earns() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_rider(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 400, "Accepted").await;

    // Answered rather than refused: the driver app renders one layout for every
    // ride, so an undiscounted ride still has to produce a breakdown.
    let split = split(&db, &ride_id, 400).await;
    assert_eq!(split.collect_from_rider, split.you_earn);
    assert_eq!(split.you_earn, 400);
    assert_eq!(split.platform_covers, 0);
    assert!(split.promotion_id.is_none());
}

#[tokio::test]
async fn the_quote_survives_a_mid_ride_reprice() {
    let db = connect().await;
    // A percentage campaign, because that is the kind whose value MOVES when
    // the fare does — a fixed discount would hide the bug this guards.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500, // 25%
            max_discount: Some(1_000),
            ..Default::default()
        },
    )
    .await;
    let (ride_id, rider, driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;

    let before = split(&db, &ride_id, 400).await;
    assert_eq!(before.platform_covers, 100);
    assert_eq!(before.collect_from_rider, 300);

    // The rider adds a stop and the trip starts: `ride.fare` is now the live
    // number and the request's 400 is stale.
    seed_ride(&db, &ride_id, &rider, &driver, 480, "Inprogress").await;

    // Still passing the STALE agreed fare, as the handler does — the point is
    // that the ride row wins once it exists.
    let after = split(&db, &ride_id, 400).await;
    assert_eq!(
        after.you_earn, 480,
        "the driver would earn the pre-detour fare"
    );
    assert_eq!(
        after.platform_covers, 120,
        "25% of the ride actually driven"
    );
    assert_eq!(after.collect_from_rider, 360);
}

#[tokio::test]
async fn what_the_driver_quotes_is_what_settlement_books() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500,
            max_discount: Some(1_000),
            ..Default::default()
        },
    )
    .await;
    let (ride_id, rider, driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;
    seed_ride(&db, &ride_id, &rider, &driver, 440, "Completed").await;

    // What the driver reads off their screen while standing at the kerb.
    let quoted = split(&db, &ride_id, 400).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    // If these ever diverge, the driver named a figure that changed underneath
    // them between quoting it and being paid.
    assert_eq!(
        quoted.collect_from_rider, settlement.final_fare,
        "the driver collected a different amount than the rider was charged"
    );
    assert_eq!(
        quoted.you_earn, settlement.original_fare,
        "the driver was quoted different earnings than they were credited"
    );
    assert_eq!(quoted.platform_covers, settlement.discount);

    // And re-reading after settlement gives the same answer, now marked final.
    let settled = split(&db, &ride_id, 400).await;
    assert_eq!(settled.collect_from_rider, quoted.collect_from_rider);
    assert_eq!(settled.you_earn, quoted.you_earn);
    assert!(settled.settled, "a settled ride must say so");
}

/// The rider's screen and the driver's screen, on one real settled ride.
///
/// Both endpoints answer from this same query — `rider-fare-breakdown` is a
/// relabelling of `driver-fare-breakdown`, not a second calculation — and this
/// is the test that keeps it that way. Two independent implementations would
/// agree in review and diverge in production, and the place that surfaces is a
/// rider counting out notes next to a driver reading a different number.
#[tokio::test]
async fn the_rider_pays_what_the_driver_is_told_to_collect() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500,
            max_discount: Some(1_000),
            ..Default::default()
        },
    )
    .await;
    let (ride_id, rider, driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;
    seed_ride(&db, &ride_id, &rider, &driver, 400, "Completed").await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    let driver_view = split(&db, &ride_id, 400).await;
    let rider_view = RiderFareBreakdown::from(driver_view.clone());

    assert_eq!(
        rider_view.you_pay, driver_view.collect_from_rider,
        "the rider was billed a different amount than the driver was told to collect"
    );
    assert_eq!(rider_view.you_pay, settlement.final_fare);
    assert_eq!(rider_view.total_fare, driver_view.you_earn);
    assert_eq!(rider_view.discount, settlement.discount);
    assert_eq!(
        rider_view.you_pay + rider_view.discount,
        rider_view.total_fare,
        "the rider's receipt has to subtract correctly on its own"
    );
    assert!(rider_view.settled);

    // The one figure the rider must never be handed: what the driver earns is
    // relabelled as the pre-discount fare, which is the rider's own quote.
    // They coincide here by construction — the point is that the RIDER-facing
    // field is not called income.
    assert_eq!(rider_view.total_fare, settlement.original_fare);
}

#[tokio::test]
async fn a_released_reservation_puts_the_ride_back_at_full_price() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, _driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;

    db.release_redemption(&ride_id, ReleaseReason::RideCancelledRider)
        .await
        .expect("release");

    // A driver must not keep collecting the discounted amount for a discount
    // that no longer exists — that is money out of their own pocket.
    let split = split(&db, &ride_id, 400).await;
    assert_eq!(split.collect_from_rider, 400);
    assert_eq!(split.you_earn, 400);
    assert_eq!(split.platform_covers, 0);
}

#[tokio::test]
async fn the_flag_being_off_means_full_price_not_a_stale_discount() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, _driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;

    // With promotions disabled `end_ride` will not settle, so this ride is
    // going to complete at full price whatever is reserved against it. Quoting
    // the discount anyway would send the driver to collect too little.
    let split = db
        .driver_fare_split(&ride_id, 400, false, TOLERANCE)
        .await
        .expect("driver fare split");
    assert_eq!(split.collect_from_rider, 400);
    assert_eq!(split.platform_covers, 0);
}

#[tokio::test]
async fn a_settled_ride_stays_settled_even_with_the_flag_off() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, rider, driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;
    seed_ride(&db, &ride_id, &rider, &driver, 400, "Completed").await;
    db.settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("must settle");

    // The rider has already been charged 350. Turning the feature off after the
    // fact must not send the driver back to ask for the other 50.
    let split = db
        .driver_fare_split(&ride_id, 400, false, TOLERANCE)
        .await
        .expect("driver fare split");
    assert_eq!(
        split.collect_from_rider, 350,
        "the driver would chase money the rider does not owe"
    );
    assert_eq!(split.you_earn, 400);
    assert!(split.settled);
}

#[tokio::test]
async fn the_split_always_reconciles() {
    let db = connect().await;
    // A discount bigger than the fare — the shape that could produce a negative
    // amount to collect if the arithmetic were done by hand at a call site.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::FixedAmount,
            value: 900,
            ..Default::default()
        },
    )
    .await;
    let (ride_id, _rider, _driver) =
        booked_discounted_ride(&db, &promo_id, 300).await;

    let split = split(&db, &ride_id, 300).await;
    assert_eq!(
        split.collect_from_rider + split.platform_covers,
        split.you_earn,
        "the three figures on a driver's screen must add up"
    );
    assert!(
        split.collect_from_rider >= 0,
        "the driver would be asked to hand money BACK to the rider"
    );
    assert_eq!(split.you_earn, 300, "D1: the driver still earns the fare");
}

/// The driver is paid in money, not in a smaller bill.
///
/// This test used to assert the opposite — that settlement reduced
/// `subscriptions.amount_due` and the statement explained the drop. That model
/// was wrong: a bill reduction cannot be spent, and it reached nobody without
/// an active, billable subscription. The assertions are inverted deliberately.
#[tokio::test]
async fn the_credit_is_paid_into_the_wallet_and_not_off_the_bill() {
    use api::queries::bussines::SubscriptionsPlans;
    use api::queries::wallet::WalletQueries;

    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, rider, driver) =
        booked_discounted_ride(&db, &promo_id, 400).await;
    seed_ride(&db, &ride_id, &rider, &driver, 400, "Completed").await;

    // A driver row is needed either way: `driver_wallets` FKs `driver(id)`.
    seed_driver_with_subscription(&db, &driver).await;

    let before = db
        .get_driver_subscription_status(&driver)
        .await
        .expect("status")
        .expect("subscription exists");
    let due_before = before.status.amount_due.unwrap_or_default();
    let balance_before = db.get_wallet_balance(&driver).await.expect("balance");

    db.settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("must settle");

    let after = db
        .get_driver_subscription_status(&driver)
        .await
        .expect("status")
        .expect("subscription exists");
    let due_after = after.status.amount_due.unwrap_or_default();
    let balance_after = db.get_wallet_balance(&driver).await.expect("balance");

    assert_eq!(
        due_before, due_after,
        "settlement touched what the driver owes us; they are being paid in \
         invoices again"
    );
    assert_eq!(
        balance_after - balance_before,
        rust_decimal::Decimal::from(50),
        "the platform's share never reached the driver's wallet"
    );

    // And it is attributable: the ledger row names the ride it came from, so a
    // driver asking "what is this 50 for" can be answered.
    let txn = api::schemas::wallet_transactions::Entity::find()
        .filter(
            api::schemas::wallet_transactions::Column::Reference
                .eq("promotion_credit"),
        )
        .filter(
            api::schemas::wallet_transactions::Column::ReferenceId
                .eq(ride_id.clone()),
        )
        .one(db.conn())
        .await
        .expect("load txn")
        .expect("the credit must name its ride");
    assert_eq!(txn.driver_id, driver);
    assert_eq!(txn.amount.trunc().to_string(), "50");
}

/// A driver row plus an active subscription carrying a balance, so a credit has
/// somewhere to land.
async fn seed_driver_with_subscription(db: &db_store::Database, driver: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO driver (id, password, email_hash, phone_hash)
            VALUES ($1, 'x', $2, $3)
            ON CONFLICT (id) DO NOTHING
            "#,
            vec![
                driver.into(),
                format!("driver-email-{driver}").into(),
                format!("driver-phone-{driver}").into(),
            ],
        ))
        .await
        .expect("seed driver");

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO subscriptions
                (id, driver_id, plan_id, amount_due, is_plan_active,
                 is_on_free_trial, auto_pay_status, plan_start_date,
                 created_at, updated_at)
            VALUES ($1, $2, NULL, 1000, true, false,
                    'not_set'::auto_pay_status, NOW(), NOW(), NOW())
            "#,
            vec![utils::gen_strings::ulid_string().into(), driver.into()],
        ))
        .await
        .expect("seed subscription");
}
