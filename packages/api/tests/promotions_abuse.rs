//! Abuse-control integration tests.
//!
//! First-ride offers are the primary fraud target in this market, and the
//! obvious defence — "has this ACCOUNT ridden before" — is worthless, because
//! deleting and reinstalling is free. These tests pin the defence that
//! actually matters: eligibility is decided for the PERSON behind the account.

mod common;

use api::promotions::eligibility::RideContext;
use api::promotions::rules::RejectionReason;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
    rider_identity_anchors,
};
use api::schemas::promotions::PromotionChannel;
use common::{
    PromotionSpec, connect, promotion, seed_promotion, seed_ride,
    seed_ride_request, seed_rider, seed_rider_with_identity,
};
use utils::gen_strings::ulid_string;

const PICKUP: (f64, f64) = (-1.286389, 36.817223);

fn ride_ctx(fare: i64) -> RideContext {
    RideContext {
        ride_type: "Swift".to_string(),
        estimated_fare: fare,
        channel: PromotionChannel::SitwegoApp,
        geo_ok: true,
    }
}

async fn try_reserve(
    db: &db_store::Database,
    promo_id: &str,
    rider: &str,
) -> ReservationOutcome {
    let (phone_hash, device_id) = rider_identity_anchors(db, rider).await;
    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.to_string(),
        rider_id: rider.to_string(),
        ride_id: ulid_string(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash,
        device_id,
    })
    .await
    .expect("reserve")
}

#[tokio::test]
async fn identity_anchors_are_read_back_for_a_rider() {
    let db = connect().await;
    let phone = format!("hash-{}", ulid_string());
    let device = format!("device-{}", ulid_string());
    let rider =
        seed_rider_with_identity(&db, Some(&phone), Some(&device)).await;

    let (phone_hash, device_id) = rider_identity_anchors(&db, &rider).await;
    assert_eq!(phone_hash.as_deref(), Some(phone.as_str()));
    assert_eq!(device_id.as_deref(), Some(device.as_str()));
}

#[tokio::test]
async fn missing_identity_anchors_do_not_block_a_booking() {
    let db = connect().await;
    // A rider with no customer row and no device id — anchors are an abuse
    // control, not a correctness requirement, so booking must still work.
    let rider = seed_rider(&db).await;
    let (phone_hash, device_id) = rider_identity_anchors(&db, &rider).await;
    assert!(phone_hash.is_none());
    assert!(device_id.is_none());

    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    assert!(matches!(
        try_reserve(&db, &promo_id, &rider).await,
        ReservationOutcome::Reserved(_)
    ));
}

#[tokio::test]
async fn a_recreated_account_cannot_reclaim_a_first_ride_offer_by_phone() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            max_per_rider: 1,
            ..Default::default()
        },
    )
    .await;

    let phone = format!("hash-{}", ulid_string());

    // The original account takes the first-ride offer.
    let original = seed_rider_with_identity(
        &db,
        Some(&phone),
        Some(&format!("device-A-{}", ulid_string())),
    )
    .await;
    assert!(matches!(
        try_reserve(&db, &promo_id, &original).await,
        ReservationOutcome::Reserved(_)
    ));

    // Same person, brand new account id, same SIM. Account age says
    // "first ride"; the phone says otherwise, and the phone wins.
    let reinstalled = seed_rider_with_identity(
        &db,
        Some(&phone),
        Some(&format!("device-B-{}", ulid_string())),
    )
    .await;
    let outcome = try_reserve(&db, &promo_id, &reinstalled).await;
    assert!(
        matches!(
            outcome,
            ReservationOutcome::Rejected(RejectionReason::NotFirstRide)
        ),
        "a recreated account reclaimed a first-ride offer: {outcome:?}"
    );
}

#[tokio::test]
async fn a_recreated_account_cannot_reclaim_a_first_ride_offer_by_device() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            ..Default::default()
        },
    )
    .await;

    let device = format!("device-{}", ulid_string());

    let original = seed_rider_with_identity(
        &db,
        Some(&format!("hash-{}", ulid_string())),
        Some(&device),
    )
    .await;
    assert!(matches!(
        try_reserve(&db, &promo_id, &original).await,
        ReservationOutcome::Reserved(_)
    ));

    // New account, new SIM, same handset.
    let same_phone_new_sim = seed_rider_with_identity(
        &db,
        Some(&format!("hash-{}", ulid_string())),
        Some(&device),
    )
    .await;
    assert!(
        matches!(
            try_reserve(&db, &promo_id, &same_phone_new_sim).await,
            ReservationOutcome::Rejected(RejectionReason::NotFirstRide)
        ),
        "a new account on a known device reclaimed a first-ride offer"
    );
}

#[tokio::test]
async fn a_completed_ride_on_the_same_phone_disqualifies_a_new_account() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            ..Default::default()
        },
    )
    .await;

    let phone = format!("hash-{}", ulid_string());
    let veteran = seed_rider_with_identity(
        &db,
        Some(&phone),
        Some(&format!("device-X-{}", ulid_string())),
    )
    .await;
    let driver = seed_rider(&db).await;

    // The veteran has ridden — but never touched a promotion, so only the
    // ride history can reveal them.
    let ride_id =
        seed_ride_request(&db, &veteran, &driver, 400, "Completed").await;
    seed_ride(&db, &ride_id, &veteran, &driver, 400, "Completed").await;

    let fresh_account = seed_rider_with_identity(
        &db,
        Some(&phone),
        Some(&format!("device-Y-{}", ulid_string())),
    )
    .await;
    assert!(
        matches!(
            try_reserve(&db, &promo_id, &fresh_account).await,
            ReservationOutcome::Rejected(RejectionReason::NotFirstRide)
        ),
        "an account sharing a phone with a rider who has ridden is not new"
    );
}

#[tokio::test]
async fn genuinely_new_riders_still_get_the_first_ride_offer() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            ..Default::default()
        },
    )
    .await;

    // The control case: the anti-abuse checks must not lock out the very
    // people the campaign is for. Unrelated phone, unrelated device.
    for _ in 0..3 {
        let newcomer = seed_rider_with_identity(
            &db,
            Some(&format!("hash-{}", ulid_string())),
            Some(&format!("device-{}", ulid_string())),
        )
        .await;
        assert!(
            matches!(
                try_reserve(&db, &promo_id, &newcomer).await,
                ReservationOutcome::Reserved(_)
            ),
            "a genuinely new rider was refused a first-ride offer"
        );
    }
}

#[tokio::test]
async fn a_released_first_ride_attempt_does_not_burn_the_offer() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            ..Default::default()
        },
    )
    .await;

    let phone = format!("hash-{}", ulid_string());
    let rider = seed_rider_with_identity(
        &db,
        Some(&phone),
        Some(&format!("device-Z-{}", ulid_string())),
    )
    .await;

    let (phone_hash, device_id) = rider_identity_anchors(&db, &rider).await;
    let ride_id = ulid_string();
    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: ride_id.clone(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash,
        device_id,
    })
    .await
    .expect("reserve");

    // Their driver cancelled. That must not consume the one first-ride offer
    // they will ever get — the abuse check looks at non-released redemptions.
    db.release_redemption(
        &ride_id,
        api::schemas::promotion_redemptions::ReleaseReason::RideCancelledDriver,
    )
    .await
    .expect("release");

    assert!(
        matches!(
            try_reserve(&db, &promo_id, &rider).await,
            ReservationOutcome::Reserved(_)
        ),
        "a cancelled ride burned the rider's first-ride offer"
    );
    assert_eq!(promotion(&db, &promo_id).await.redemption_count, 1);
}

#[tokio::test]
async fn non_first_ride_campaigns_ignore_identity_anchors() {
    let db = connect().await;
    // An ordinary campaign: two accounts on one device are just two riders.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: false,
            ..Default::default()
        },
    )
    .await;

    let device = format!("device-{}", ulid_string());
    for _ in 0..2 {
        let rider = seed_rider_with_identity(
            &db,
            Some(&format!("hash-{}", ulid_string())),
            Some(&device),
        )
        .await;
        assert!(matches!(
            try_reserve(&db, &promo_id, &rider).await,
            ReservationOutcome::Reserved(_)
        ));
    }
}
