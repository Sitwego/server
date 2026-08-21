//! Settlement and lifecycle integration tests.
//!
//! The test that matters most here is `d1_driver_is_paid_the_full_fare`. A
//! discount that reaches the driver's earnings would directly contradict the
//! zero-commission promise the whole platform is sold on, so it is asserted
//! from the driver_earning row a real cash confirmation would write, not from
//! an intermediate value.

mod common;

use api::promotions::eligibility::RideContext;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
    budget_reconciliation,
};
use api::schemas::platform_funded_credits::{self, CreditSettlementState};
use api::schemas::promotion_redemptions::{RedemptionState, ReleaseReason};
use api::schemas::promotions::{PromotionChannel, PromotionDiscountType};
use api::schemas::wallet_transactions;
use common::{
    PromotionSpec, connect, promotion, seed_driver, seed_promotion, seed_ride,
    seed_ride_request, seed_rider,
};
use db_store::Database;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter,
    Statement,
};

const PICKUP: (f64, f64) = (-1.286389, 36.817223);

/// Gives a driver a paid subscription carrying `amount_due`, so a test can show
/// that settlement does not touch it. `plan_id` is left null — nothing under
/// test reads the plan, and picking one would couple these tests to the seed
/// data in `20250306211900_sub_plans.sql`.
async fn seed_subscription(db: &Database, driver_id: &str, amount_due: i64) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO subscriptions
                (id, driver_id, amount_due, is_plan_active, is_on_free_trial)
            VALUES ($1, $2, $3, TRUE, FALSE)
            ON CONFLICT (driver_id) DO UPDATE SET amount_due = $3
            "#,
            [
                utils::gen_strings::ulid_string().into(),
                driver_id.into(),
                amount_due.into(),
            ],
        ))
        .await
        .expect("seed subscription");
}

/// A driver mid-free-trial: the accrual job skips these entirely, which is why
/// the old bill-offset model paid them nothing.
async fn seed_free_trial_subscription(db: &Database, driver_id: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO subscriptions
                (id, driver_id, amount_due, is_plan_active, is_on_free_trial,
                 free_trial_end_date)
            VALUES ($1, $2, 0, TRUE, TRUE, NOW() + INTERVAL '30 days')
            ON CONFLICT (driver_id) DO UPDATE SET is_on_free_trial = TRUE
            "#,
            [utils::gen_strings::ulid_string().into(), driver_id.into()],
        ))
        .await
        .expect("seed free-trial subscription");
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct AmountDue {
    amount_due: Option<sea_orm::prelude::Decimal>,
}

async fn subscription_amount_due(db: &Database, driver_id: &str) -> String {
    use sea_orm::FromQueryResult;
    AmountDue::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT amount_due FROM subscriptions WHERE driver_id = $1",
        [driver_id.into()],
    ))
    .one(db.conn())
    .await
    .expect("read amount_due")
    .and_then(|r| r.amount_due)
    .map(|d| d.trunc().to_string())
    .unwrap_or_else(|| "none".to_string())
}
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

/// Books a discounted ride and drives it to `Completed`, returning
/// `(ride_id, rider_id, driver_id)`. `actual_fare` is what the meter ended up
/// at, which may differ from the `booked_fare` the discount was reserved
/// against.
async fn completed_discounted_ride(
    db: &db_store::Database,
    promo_id: &str,
    booked_fare: i64,
    actual_fare: i64,
) -> (String, String, String) {
    let rider = seed_rider(db).await;
    // A real `driver` row, not just a profile: settlement now credits the
    // driver's wallet, and `driver_wallets` FKs `driver(id)`.
    let driver = seed_driver(db).await;
    let ride_id =
        seed_ride_request(db, &rider, &driver, actual_fare, "Completed").await;

    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: promo_id.to_string(),
            rider_id: rider.clone(),
            ride_id: ride_id.clone(),
            ride: ride_ctx(booked_fare),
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

    seed_ride(db, &ride_id, &rider, &driver, actual_fare, "Completed").await;
    (ride_id, rider, driver)
}

#[tokio::test]
async fn d1_driver_is_paid_the_full_fare() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, driver) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    // The rider pays less...
    assert_eq!(settlement.final_fare, 350);
    assert_eq!(settlement.discount, 50);
    // ...and the driver does NOT.
    assert_eq!(
        settlement.original_fare, 400,
        "D1 VIOLATED: driver would be paid the discounted fare"
    );

    // The ride row must carry the split, since that is what every driver-facing
    // read consults.
    let ride = api::schemas::ride::Entity::find_by_id(&ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");
    assert_eq!(ride.original_fare.unwrap().trunc().to_string(), "400");
    assert_eq!(ride.fare.unwrap().trunc().to_string(), "350");
    assert_eq!(ride.discount_amount.trunc().to_string(), "50");

    // And the driver's earnings — the number they actually see. This calls the
    // SAME function confirm_collected_cash uses to build the driver_earning
    // row, so this assertion fails if that path is ever pointed back at `fare`.
    assert_eq!(
        ride.driver_fare().expect("a fare").trunc().to_string(),
        "400",
        "D1 VIOLATED: driver earnings derived from the discounted fare"
    );
    // The rider-facing counterpart must remain the discounted amount.
    assert_eq!(
        ride.rider_fare().expect("a fare").trunc().to_string(),
        "350"
    );

    // The platform's share is recorded against the driver, not deducted.
    let credit = platform_funded_credits::Entity::find()
        .filter(platform_funded_credits::Column::RideId.eq(ride_id.clone()))
        .one(db.conn())
        .await
        .expect("load credit")
        .expect("a discounted ride must produce a credit");
    assert_eq!(credit.amount, 50);
    assert_eq!(credit.driver_id, driver);
    assert_eq!(
        credit.settlement_state,
        CreditSettlementState::CreditedToWallet
    );

    // And the money is actually in the driver's hands-to-be. This seeded driver
    // has no subscription row at all — under the old bill-offset model that was
    // precisely the case that paid them nothing, leaving the credit `pending`
    // in a state no code ever read again.
    let txn = wallet_transactions::Entity::find()
        .filter(wallet_transactions::Column::Reference.eq("promotion_credit"))
        .filter(wallet_transactions::Column::ReferenceId.eq(ride_id.clone()))
        .one(db.conn())
        .await
        .expect("load wallet txn")
        .expect("the platform's share must reach the driver's wallet");
    assert_eq!(txn.amount.trunc().to_string(), "50");
    assert_eq!(txn.driver_id, driver);
    assert_eq!(
        txn.balance_after.trunc().to_string(),
        "50",
        "the credit should be the driver's whole balance on a fresh wallet"
    );
}

/// Settling a discounted ride must not touch what the driver owes us.
///
/// This is the regression guard on the whole change: paying a driver by
/// shrinking their subscription bill is not paying them, and if `amount_due`
/// ever moves again during settlement, someone has reinstated that model.
#[tokio::test]
async fn settlement_leaves_the_subscription_balance_alone() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, driver) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    seed_subscription(&db, &driver, 3_000).await;

    db.settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    let due = subscription_amount_due(&db, &driver).await;
    assert_eq!(
        due, "3000",
        "settlement moved amount_due; the driver is being paid in invoices again"
    );

    // The money went somewhere — just not there.
    let txn = wallet_transactions::Entity::find()
        .filter(wallet_transactions::Column::Reference.eq("promotion_credit"))
        .filter(wallet_transactions::Column::ReferenceId.eq(ride_id))
        .one(db.conn())
        .await
        .expect("load wallet txn")
        .expect("credit must exist");
    assert_eq!(txn.amount.trunc().to_string(), "50");
}

/// A driver on an active free trial is still owed the platform's share.
///
/// Under the bill-offset model this driver was invisible: the nightly accrual
/// skips free-trial subscriptions entirely, so a credit netted off `amount_due`
/// was never billed against and never became anything.
#[tokio::test]
async fn a_free_trial_driver_is_paid_the_same_as_anyone_else() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _rider, driver) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    seed_free_trial_subscription(&db, &driver).await;

    db.settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    let txn = wallet_transactions::Entity::find()
        .filter(wallet_transactions::Column::Reference.eq("promotion_credit"))
        .filter(wallet_transactions::Column::ReferenceId.eq(ride_id))
        .one(db.conn())
        .await
        .expect("load wallet txn")
        .expect("a free-trial driver must be paid too");
    assert_eq!(txn.amount.trunc().to_string(), "50");
    assert_eq!(txn.driver_id, driver);
}

#[tokio::test]
async fn d1_settlement_never_discounts_the_agreed_ride_request_fare() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    db.settle_redemption(&ride_id, TOLERANCE).await.expect("settle");

    // ride_requests.fare is the agreed full-price fare, and driver-facing
    // surfaces such as get_accepted_ride_by_driver read it. Settlement must
    // leave it alone; discounting it would break D1 somewhere the promotions
    // code never looks.
    let request = api::schemas::ride_request::Entity::find_by_id(&ride_id)
        .one(db.conn())
        .await
        .expect("load ride request")
        .expect("request exists");
    assert_eq!(
        request.fare.trunc().to_string(),
        "400",
        "D1 VIOLATED: settlement discounted the agreed ride_requests fare"
    );
}

#[tokio::test]
async fn d2_conservation_holds_across_settlement() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500,
            max_discount: Some(500),
            ..Default::default()
        },
    )
    .await;
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("settles");

    assert_eq!(
        settlement.original_fare,
        settlement.final_fare + settlement.discount,
        "D2: original must equal final plus discount"
    );

    let credit = platform_funded_credits::Entity::find()
        .filter(platform_funded_credits::Column::RideId.eq(ride_id))
        .one(db.conn())
        .await
        .expect("load credit")
        .expect("credit exists");
    assert_eq!(
        credit.amount, settlement.discount,
        "D2: the credit must equal the discount exactly"
    );
}

#[tokio::test]
async fn settlement_is_idempotent() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    let first = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("first settlement does the work");
    assert_eq!(first.discount, 50);

    // Retried settlement (app retry of end_ride, or the reaper) must not
    // credit the driver again or re-discount the fare.
    for _ in 0..3 {
        let repeat =
            db.settle_redemption(&ride_id, TOLERANCE).await.expect("settle");
        assert!(repeat.is_none(), "a settled ride must not settle again");
    }

    let credits = platform_funded_credits::Entity::find()
        .filter(platform_funded_credits::Column::RideId.eq(ride_id.clone()))
        .all(db.conn())
        .await
        .expect("load credits");
    assert_eq!(credits.len(), 1, "exactly one credit per discounted ride");

    let ride = api::schemas::ride::Entity::find_by_id(&ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");
    assert_eq!(
        ride.fare.unwrap().trunc().to_string(),
        "350",
        "the fare must not be discounted twice"
    );
    assert_eq!(ride.original_fare.unwrap().trunc().to_string(), "400");
}

#[tokio::test]
async fn settlement_reprices_against_the_actual_fare() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 1_000, // 10%
            max_discount: Some(500),
            ..Default::default()
        },
    )
    .await;

    // Booked at 400 (reserves 40), but a mid-trip stop pushed the fare to 500.
    // The rider should get 10% of what they actually pay, not of the estimate.
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 500).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("settles");
    assert_eq!(settlement.original_fare, 500);
    assert_eq!(settlement.discount, 50, "10% of the actual 500 fare");
    assert_eq!(settlement.final_fare, 450);
    assert!(!settlement.variance_clamped);

    // Budget moved from the 40 held to the 50 spent.
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 50);
}

#[tokio::test]
async fn variance_guard_clamps_a_runaway_fare() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 5_000, // 50%
            max_discount: Some(100_000),
            ..Default::default()
        },
    )
    .await;

    // Booked at 400 → reserves 200. The meter then reports 40_000, which would
    // be a 20_000 discount: one anomalous ride emptying the campaign.
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 40_000).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("settles");

    assert!(settlement.variance_clamped, "the guard should have tripped");
    assert_eq!(
        settlement.discount, 200,
        "discount falls back to what was reserved"
    );
    assert_eq!(settlement.original_fare, 40_000);
    assert_eq!(settlement.final_fare, 39_800);
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 200);
}

#[tokio::test]
async fn a_fare_that_moves_within_tolerance_is_honoured() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 5_000,
            max_discount: Some(10_000),
            ..Default::default()
        },
    )
    .await;

    // Booked at 400 → reserves 200; tolerance allows up to 300. A detour
    // taking the fare to 560 yields 280, which is inside the guard.
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 560).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("settles");
    assert!(!settlement.variance_clamped);
    assert_eq!(settlement.discount, 280);
}

#[tokio::test]
async fn settlement_leaves_counters_reconciled() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            budget_cap: Some(10_000),
            ..Default::default()
        },
    )
    .await;

    for _ in 0..5 {
        let (ride_id, _, _) =
            completed_discounted_ride(&db, &promo_id, 400, 400).await;
        db.settle_redemption(&ride_id, TOLERANCE).await.expect("settle");
    }

    let drift = budget_reconciliation(&db).await.expect("reconcile");
    let ours = drift
        .iter()
        .find(|d| d.promotion_id == promo_id)
        .expect("campaign present");
    assert!(
        !ours.is_drifted(),
        "counters drifted after settlement: {ours:?}"
    );
    assert_eq!(ours.recorded_spent, 250);
}

#[tokio::test]
async fn an_undiscounted_ride_settles_to_nothing() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_rider(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 400, "Completed").await;
    seed_ride(&db, &ride_id, &rider, &driver, 400, "Completed").await;

    // No reservation was ever made, so settlement must be a clean no-op — the
    // overwhelmingly common path once promotions are live.
    assert!(
        db.settle_redemption(&ride_id, TOLERANCE)
            .await
            .expect("settle")
            .is_none()
    );

    let ride = api::schemas::ride::Entity::find_by_id(&ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");
    assert!(ride.original_fare.is_none(), "no discount, no split");
    assert_eq!(ride.discount_amount.trunc().to_string(), "0");
    assert_eq!(ride.fare.unwrap().trunc().to_string(), "400");
}

#[tokio::test]
async fn a_released_reservation_never_settles() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let (ride_id, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;

    db.release_redemption(&ride_id, ReleaseReason::RideCancelledRider)
        .await
        .expect("release");

    // A cancelled-then-somehow-completed ride must not resurrect its discount.
    assert!(
        db.settle_redemption(&ride_id, TOLERANCE)
            .await
            .expect("settle")
            .is_none()
    );
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 0);

    let credits = platform_funded_credits::Entity::find()
        .filter(platform_funded_credits::Column::RideId.eq(ride_id))
        .all(db.conn())
        .await
        .expect("load credits");
    assert!(credits.is_empty(), "a released redemption owes nothing");
}

#[tokio::test]
async fn d6_reaper_frees_a_reservation_orphaned_by_a_crash() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            budget_cap: Some(500),
            ..Default::default()
        },
    )
    .await;

    // Simulate the crash window the spec calls out: the reservation committed,
    // then the process died before the booking completed. Nothing downstream
    // will ever cancel or settle it.
    let rider = seed_rider(&db).await;
    let ride_id = utils::gen_strings::ulid_string();
    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: ride_id.clone(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 50);

    common::age_reservation(&db, &ride_id, 45).await;

    // The reaper's exact sequence: scan, then release each orphan by id.
    let stale = api::queries::promotions::find_stale_reservations(&db, 30)
        .await
        .expect("scan");
    let mine: Vec<_> = stale
        .iter()
        .filter(|r| r.ride_id.as_deref() == Some(ride_id.as_str()))
        .collect();
    assert_eq!(mine.len(), 1, "the orphan must be picked up by the sweep");

    let released = db
        .release_redemption_by_id(
            &mine[0].id,
            ReleaseReason::ExpiredReservation,
        )
        .await
        .expect("release");
    assert!(released);

    // Budget is back and the campaign is usable again.
    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.budget_spent, 0, "orphaned budget must be recovered");
    assert_eq!(promo.redemption_count, 0);

    let redemption = api::schemas::promotion_redemptions::Entity::find()
        .filter(
            api::schemas::promotion_redemptions::Column::RideId
                .eq(ride_id.clone()),
        )
        .one(db.conn())
        .await
        .expect("load redemption")
        .expect("redemption exists");
    assert_eq!(redemption.state, RedemptionState::Released);
    assert_eq!(
        redemption.release_reason,
        Some(ReleaseReason::ExpiredReservation)
    );

    // A second sweep must not double-refund.
    assert!(
        !db.release_redemption_by_id(
            &mine[0].id,
            ReleaseReason::ExpiredReservation
        )
        .await
        .expect("repeat release")
    );
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 0);
}

#[tokio::test]
async fn d6_every_reservation_reaches_a_terminal_state() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_per_rider: 1,
            ..Default::default()
        },
    )
    .await;

    // One of each terminal path.
    let (completed, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;
    db.settle_redemption(&completed, TOLERANCE).await.expect("settle");

    let (cancelled, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;
    db.release_redemption(&cancelled, ReleaseReason::RideCancelledDriver)
        .await
        .expect("release");

    let (no_driver, _, _) =
        completed_discounted_ride(&db, &promo_id, 400, 400).await;
    db.release_redemption(&no_driver, ReleaseReason::NoDriverFound)
        .await
        .expect("release");

    for (ride_id, expected) in [
        (completed, RedemptionState::Applied),
        (cancelled, RedemptionState::Released),
        (no_driver, RedemptionState::Released),
    ] {
        let redemption = api::schemas::promotion_redemptions::Entity::find()
            .filter(
                api::schemas::promotion_redemptions::Column::RideId
                    .eq(ride_id.clone()),
            )
            .one(db.conn())
            .await
            .expect("load redemption")
            .expect("redemption exists");
        assert_eq!(
            redemption.state, expected,
            "ride {ride_id} ended in the wrong redemption state"
        );
        assert!(
            redemption.resolved_at.is_some(),
            "a terminal redemption must record when it resolved"
        );
    }
}
