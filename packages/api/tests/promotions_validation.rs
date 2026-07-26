//! Validation-path integration tests.
//!
//! Validation is advisory: it exists so the rider app can show a discount
//! before booking. These tests pin the two properties that matter — it must
//! never mutate anything, and it must not become an oracle for discovering
//! which campaign codes exist.

mod common;

use api::promotions::eligibility::RideContext;
use api::promotions::rules::{RejectionReason, normalize_code};
use api::queries::promotions::PromotionQueries;
use api::schemas::promotions::{PromotionChannel, PromotionStatus};
use common::{PromotionSpec, connect, promotion, seed_promotion, seed_rider};

const PICKUP: (f64, f64) = (-1.286389, 36.817223);

fn ride_ctx(fare: i64) -> RideContext {
    RideContext {
        ride_type: "Swift".to_string(),
        estimated_fare: fare,
        channel: PromotionChannel::SitwegoApp,
        geo_ok: true,
    }
}

#[tokio::test]
async fn validation_quotes_a_discount_without_reserving_anything() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let promo = promotion(&db, &promo_id).await;

    let result = db
        .validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
        .await
        .expect("validate");
    assert_eq!(result, Ok(50));

    // The whole point: no side effects. A rider checking a code fifty times
    // must not consume any of the campaign.
    let after = promotion(&db, &promo_id).await;
    assert_eq!(after.budget_spent, 0, "validation must not hold budget");
    assert_eq!(after.redemption_count, 0);
    assert!(
        db.find_reservation_for_ride("any-ride")
            .await
            .expect("lookup")
            .is_none()
    );
}

#[tokio::test]
async fn validation_is_repeatable_and_stays_side_effect_free() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let promo = promotion(&db, &promo_id).await;

    for _ in 0..25 {
        let result = db
            .validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
            .await
            .expect("validate");
        assert_eq!(result, Ok(50));
    }

    let after = promotion(&db, &promo_id).await;
    assert_eq!(after.budget_spent, 0);
    assert_eq!(after.redemption_count, 0);
}

#[tokio::test]
async fn code_lookup_is_case_insensitive_via_normalization() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let stored = promotion(&db, &promo_id).await.code;

    // However the rider types it, the same campaign must be found.
    for typed in [
        stored.to_lowercase(),
        format!("  {stored}  "),
        stored.clone(),
    ] {
        let found = db
            .find_promotion_by_code(&normalize_code(&typed))
            .await
            .expect("lookup");
        assert_eq!(
            found.map(|p| p.id).as_deref(),
            Some(promo_id.as_str()),
            "failed to resolve code typed as {typed:?}"
        );
    }
}

#[tokio::test]
async fn existence_leaking_reasons_are_masked_for_riders() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    // A real campaign the rider simply cannot use right now. Validation knows
    // the precise reason, but surfacing "this campaign is paused" would
    // confirm to someone guessing codes that they found a real one.
    let paused = seed_promotion(
        &db,
        PromotionSpec {
            status: PromotionStatus::Paused,
            ..Default::default()
        },
    )
    .await;
    let promo = promotion(&db, &paused).await;

    let reason = db
        .validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
        .await
        .expect("validate")
        .expect_err("paused campaign must be refused");

    assert_eq!(reason, RejectionReason::NotActive);
    assert!(
        reason.is_code_existence_leak(),
        "NOT_ACTIVE must be masked before it reaches the rider"
    );

    // By contrast, an eligibility reason is safe to show — the rider already
    // knows the code is real because it was accepted, and the message tells
    // them something actionable.
    let min_fare = seed_promotion(
        &db,
        PromotionSpec {
            min_fare: 1_000,
            ..Default::default()
        },
    )
    .await;
    let promo = promotion(&db, &min_fare).await;
    let reason = db
        .validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
        .await
        .expect("validate")
        .expect_err("below min fare must be refused");
    assert_eq!(reason, RejectionReason::BelowMinFare);
    assert!(
        !reason.is_code_existence_leak(),
        "BELOW_MIN_FARE is actionable feedback and should reach the rider"
    );
}

#[tokio::test]
async fn validation_reflects_a_rider_who_already_used_the_code() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let promo = promotion(&db, &promo_id).await;

    // Before booking: usable.
    assert_eq!(
        db.validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
            .await
            .expect("validate"),
        Ok(50)
    );

    db.reserve_promotion(api::queries::promotions::ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: utils::gen_strings::ulid_string(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");

    // After booking: the per-rider cap is reflected immediately, so the app
    // does not offer a code the booking would then refuse.
    let promo = promotion(&db, &promo_id).await;
    assert_eq!(
        db.validate_promotion(&promo, &rider, &ride_ctx(400), PICKUP)
            .await
            .expect("validate"),
        Err(RejectionReason::RiderLimitReached)
    );
}

#[tokio::test]
async fn first_ride_campaigns_check_the_riders_history() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            ..Default::default()
        },
    )
    .await;
    let promo = promotion(&db, &promo_id).await;

    let newcomer = seed_rider(&db).await;
    assert_eq!(
        db.validate_promotion(&promo, &newcomer, &ride_ctx(400), PICKUP)
            .await
            .expect("validate"),
        Ok(50)
    );

    // A rider with a completed ride behind them is not a first-ride rider.
    let returning = seed_rider(&db).await;
    let driver = seed_rider(&db).await;
    let ride_id =
        common::seed_ride_request(&db, &returning, &driver, 400, "Completed")
            .await;
    common::seed_ride(&db, &ride_id, &returning, &driver, 400, "Completed")
        .await;

    assert_eq!(
        db.validate_promotion(&promo, &returning, &ride_ctx(400), PICKUP)
            .await
            .expect("validate"),
        Err(RejectionReason::NotFirstRide)
    );
}
