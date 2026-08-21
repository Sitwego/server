//! Reservation-path integration tests against a real PostgreSQL.
//!
//! The concurrency tests here are the reason this suite exists: budget and
//! redemption caps are the one part of the promotions subsystem where a race
//! costs real money, and a single-threaded test proves nothing about them.
//!
//! Requires `TEST_DATABASE_URL` (or `DATABASE_URL`) pointing at a database with
//! the migrations applied. CI provisions one; see `.github/workflows/ci.yml`.

mod common;

use api::promotions::eligibility::RideContext;
use api::promotions::rules::RejectionReason;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
    budget_reconciliation, find_stale_reservations,
};
use api::schemas::promotion_redemptions::{RedemptionState, ReleaseReason};
use api::schemas::promotions::{
    PromotionChannel, PromotionDiscountType, PromotionStatus,
};
use common::{
    PromotionSpec, age_reservation, connect, promotion, seed_promotion,
    seed_ride_request, seed_rider,
};
use utils::gen_strings::ulid_string;

/// Nairobi CBD — inside any sane service area, and irrelevant for campaigns
/// with no geo scope (which is all of these).
const PICKUP: (f64, f64) = (-1.286389, 36.817223);

fn ride_ctx(fare: i64) -> RideContext {
    RideContext {
        ride_type: "Swift".to_string(),
        estimated_fare: fare,
        channel: PromotionChannel::SitwegoApp,
        geo_ok: true,
    }
}

fn request(
    promotion_id: &str,
    rider_id: &str,
    ride_id: &str,
    fare: i64,
) -> ReservationRequest {
    ReservationRequest {
        promotion_id: promotion_id.to_string(),
        rider_id: rider_id.to_string(),
        ride_id: ride_id.to_string(),
        ride: ride_ctx(fare),
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    }
}

#[tokio::test]
async fn reserves_a_discount_and_moves_the_counters() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;

    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 400))
        .await
        .expect("reserve");

    let ReservationOutcome::Reserved(reservation) = outcome else {
        panic!("expected a reservation, got {outcome:?}");
    };
    assert_eq!(reservation.discount, 50);
    assert_eq!(reservation.discounted_fare, 350);

    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.budget_spent, 50, "budget must be held at reservation");
    assert_eq!(promo.redemption_count, 1);
}

/// Reserving moves `budget_spent` on the campaign row, and every partial
/// update in this codebase is built from `..Default::default()` — so anything
/// the entity's `new()` stamps gets written by that update too. `created_at`
/// used to be stamped there, so a campaign's creation date was rewritten on
/// every single booking.
///
/// This is the path that made it bite: an admin edit is rare, but a booking is
/// not, so a busy campaign's recorded creation date was never more than one
/// ride old. `list_promotions` orders by it.
#[tokio::test]
async fn a_booking_does_not_reset_how_old_the_campaign_is() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;

    let opened = promotion(&db, &promo_id).await.created_at;

    db.reserve_promotion(request(&promo_id, &rider, &ulid_string(), 400))
        .await
        .expect("reserve");

    let after = promotion(&db, &promo_id).await;
    assert_eq!(
        after.created_at, opened,
        "reserving a discount moved the campaign's creation date"
    );
    assert_eq!(after.budget_spent, 50, "the reservation did happen");
    assert!(
        after.updated_at >= opened,
        "updated_at is the field that should move"
    );
}

#[tokio::test]
async fn d3_one_promotion_per_ride() {
    let db = connect().await;
    let rider_a = seed_rider(&db).await;
    let rider_b = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_per_rider: 5,
            ..Default::default()
        },
    )
    .await;
    let ride_id = ulid_string();

    let first = db
        .reserve_promotion(request(&promo_id, &rider_a, &ride_id, 400))
        .await
        .expect("first reserve");
    assert!(matches!(first, ReservationOutcome::Reserved(_)));

    // A different rider claiming the SAME ride must be refused by the partial
    // unique index, not by application logic.
    let second = db
        .reserve_promotion(request(&promo_id, &rider_b, &ride_id, 400))
        .await
        .expect("second reserve should be a clean rejection, not an error");
    assert!(
        matches!(second, ReservationOutcome::Rejected(_)),
        "expected rejection, got {second:?}"
    );

    let promo = promotion(&db, &promo_id).await;
    assert_eq!(
        promo.redemption_count, 1,
        "the refused attempt must not count"
    );
    assert_eq!(promo.budget_spent, 50);
}

#[tokio::test]
async fn d4_budget_cap_is_never_exceeded_under_concurrency() {
    let db = connect().await;
    // 5 × 50 KES exactly exhausts a 250 KES budget; the 6th must be refused.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            value: 50,
            budget_cap: Some(250),
            max_per_rider: 1,
            ..Default::default()
        },
    )
    .await;

    // 40 distinct riders all booking at once — well above the 5 the budget
    // affords.
    const CONTENDERS: usize = 40;
    let mut riders = Vec::with_capacity(CONTENDERS);
    for _ in 0..CONTENDERS {
        riders.push(seed_rider(&db).await);
    }

    let mut handles = Vec::with_capacity(CONTENDERS);
    for rider in riders {
        let db = db.clone();
        let promo_id = promo_id.clone();
        handles.push(tokio::spawn(async move {
            db.reserve_promotion(request(
                &promo_id,
                &rider,
                &ulid_string(),
                400,
            ))
            .await
        }));
    }

    let mut reserved = 0;
    for handle in handles {
        match handle.await.expect("task panicked").expect("reserve") {
            ReservationOutcome::Reserved(_) => reserved += 1,
            ReservationOutcome::Rejected(_) => {}
        }
    }

    assert_eq!(reserved, 5, "budget affords exactly 5 redemptions");

    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.budget_spent, 250);
    assert!(
        promo.budget_spent <= promo.budget_cap.unwrap(),
        "D4 violated: spent {} against a cap of {:?}",
        promo.budget_spent,
        promo.budget_cap
    );
    assert_eq!(promo.status, PromotionStatus::Exhausted);
}

#[tokio::test]
async fn d5_redemption_cap_is_never_exceeded_under_concurrency() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_total_redemptions: Some(5),
            budget_cap: None,
            ..Default::default()
        },
    )
    .await;

    const CONTENDERS: usize = 40;
    let mut riders = Vec::with_capacity(CONTENDERS);
    for _ in 0..CONTENDERS {
        riders.push(seed_rider(&db).await);
    }

    let mut handles = Vec::with_capacity(CONTENDERS);
    for rider in riders {
        let db = db.clone();
        let promo_id = promo_id.clone();
        handles.push(tokio::spawn(async move {
            db.reserve_promotion(request(
                &promo_id,
                &rider,
                &ulid_string(),
                400,
            ))
            .await
        }));
    }

    let mut reserved = 0;
    for handle in handles {
        if let ReservationOutcome::Reserved(_) =
            handle.await.expect("task panicked").expect("reserve")
        {
            reserved += 1;
        }
    }

    assert_eq!(reserved, 5, "exactly max_total_redemptions may succeed");
    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.redemption_count, 5);
}

#[tokio::test]
async fn d5_per_rider_cap_holds_when_one_rider_hammers() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_per_rider: 1,
            max_total_redemptions: None,
            ..Default::default()
        },
    )
    .await;

    // The same rider submitting 25 bookings simultaneously — the double-tap
    // an impatient user with a flaky connection actually produces.
    const ATTEMPTS: usize = 25;
    let mut handles = Vec::with_capacity(ATTEMPTS);
    for _ in 0..ATTEMPTS {
        let db = db.clone();
        let promo_id = promo_id.clone();
        let rider = rider.clone();
        handles.push(tokio::spawn(async move {
            db.reserve_promotion(request(
                &promo_id,
                &rider,
                &ulid_string(),
                400,
            ))
            .await
        }));
    }

    let mut reserved = 0;
    for handle in handles {
        if let ReservationOutcome::Reserved(_) =
            handle.await.expect("task panicked").expect("reserve")
        {
            reserved += 1;
        }
    }

    assert_eq!(reserved, 1, "max_per_rider = 1 admits exactly one");
    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.redemption_count, 1);
    assert_eq!(promo.budget_spent, 50);
}

#[tokio::test]
async fn d7_release_returns_budget_and_is_idempotent() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            budget_cap: Some(500),
            ..Default::default()
        },
    )
    .await;
    let ride_id = ulid_string();

    db.reserve_promotion(request(&promo_id, &rider, &ride_id, 400))
        .await
        .expect("reserve");
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 50);

    let released = db
        .release_redemption(&ride_id, ReleaseReason::RideCancelledRider)
        .await
        .expect("release");
    assert!(released, "first release performs the work");

    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.budget_spent, 0, "released budget must come back");
    assert_eq!(promo.redemption_count, 0);

    // D7: releasing twice must not double-refund. Two more calls, both no-ops.
    for _ in 0..2 {
        let again = db
            .release_redemption(&ride_id, ReleaseReason::RideCancelledRider)
            .await
            .expect("repeat release");
        assert!(!again, "a repeat release must report that it did nothing");
    }

    let promo = promotion(&db, &promo_id).await;
    assert_eq!(promo.budget_spent, 0, "budget must not go negative");
    assert_eq!(promo.redemption_count, 0);
}

#[tokio::test]
async fn releasing_frees_the_riders_slot_for_a_rebooking() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let first_ride = ulid_string();

    db.reserve_promotion(request(&promo_id, &rider, &first_ride, 400))
        .await
        .expect("reserve");
    db.release_redemption(&first_ride, ReleaseReason::RideCancelledDriver)
        .await
        .expect("release");

    // A rider whose driver cancelled must be able to rebook with the same
    // code — otherwise a cancellation silently burns their one redemption.
    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 400))
        .await
        .expect("re-reserve");
    assert!(
        matches!(outcome, ReservationOutcome::Reserved(_)),
        "expected a fresh reservation, got {outcome:?}"
    );
}

#[tokio::test]
async fn releasing_reopens_an_exhausted_campaign() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_total_redemptions: Some(1),
            ..Default::default()
        },
    )
    .await;
    let ride_id = ulid_string();

    db.reserve_promotion(request(&promo_id, &rider, &ride_id, 400))
        .await
        .expect("reserve");
    assert_eq!(
        promotion(&db, &promo_id).await.status,
        PromotionStatus::Exhausted
    );

    db.release_redemption(&ride_id, ReleaseReason::NoDriverFound)
        .await
        .expect("release");

    // One cancelled ride must not retire a campaign that still has capacity.
    assert_eq!(
        promotion(&db, &promo_id).await.status,
        PromotionStatus::Active
    );
}

#[tokio::test]
async fn d9_a_paused_campaign_is_refused_at_reservation() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            status: PromotionStatus::Paused,
            ..Default::default()
        },
    )
    .await;

    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 400))
        .await
        .expect("reserve");
    assert!(
        matches!(
            outcome,
            ReservationOutcome::Rejected(RejectionReason::NotActive)
        ),
        "expected NOT_ACTIVE, got {outcome:?}"
    );
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 0);
}

#[tokio::test]
async fn d8_a_discount_never_exceeds_the_fare() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    // 500 KES off a 300 KES ride: the rider pays 0, never -200.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            value: 500,
            ..Default::default()
        },
    )
    .await;

    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 300))
        .await
        .expect("reserve");
    let ReservationOutcome::Reserved(reservation) = outcome else {
        panic!("expected a reservation, got {outcome:?}");
    };
    assert_eq!(reservation.discount, 300);
    assert_eq!(reservation.discounted_fare, 0);
}

#[tokio::test]
async fn channel_ineligible_rides_are_refused_explicitly() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;

    let mut req = request(&promo_id, &rider, &ulid_string(), 400);
    req.ride.channel = PromotionChannel::BecknBap;

    let outcome = db.reserve_promotion(req).await.expect("reserve");
    assert!(
        matches!(
            outcome,
            ReservationOutcome::Rejected(RejectionReason::ChannelIneligible)
        ),
        "Beckn rides must be refused with CHANNEL_INELIGIBLE, got {outcome:?}"
    );
}

#[tokio::test]
async fn below_min_fare_is_refused_without_holding_budget() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            min_fare: 500,
            ..Default::default()
        },
    )
    .await;

    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 400))
        .await
        .expect("reserve");
    assert!(matches!(
        outcome,
        ReservationOutcome::Rejected(RejectionReason::BelowMinFare)
    ));
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 0);
}

#[tokio::test]
async fn percentage_discounts_reserve_the_capped_amount() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    // 25% capped at 100: a 1000 KES ride would be 250 off, capped to 100.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500,
            max_discount: Some(100),
            ..Default::default()
        },
    )
    .await;

    let outcome = db
        .reserve_promotion(request(&promo_id, &rider, &ulid_string(), 1_000))
        .await
        .expect("reserve");
    let ReservationOutcome::Reserved(reservation) = outcome else {
        panic!("expected a reservation, got {outcome:?}");
    };
    assert_eq!(reservation.discount, 100);
    assert_eq!(promotion(&db, &promo_id).await.budget_spent, 100);
}

#[tokio::test]
async fn counters_never_drift_from_the_redemption_rows() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_total_redemptions: Some(6),
            budget_cap: Some(400),
            ..Default::default()
        },
    )
    .await;

    // Churn: a burst of contended bookings, then release half of them. If any
    // transaction boundary were wrong, the denormalised counters and the rows
    // they summarise would disagree afterwards.
    let mut ride_ids = Vec::new();
    let mut handles = Vec::new();
    for _ in 0..20 {
        let rider = seed_rider(&db).await;
        let ride_id = ulid_string();
        ride_ids.push(ride_id.clone());
        let db = db.clone();
        let promo_id = promo_id.clone();
        handles.push(tokio::spawn(async move {
            db.reserve_promotion(request(&promo_id, &rider, &ride_id, 400))
                .await
        }));
    }
    for handle in handles {
        handle.await.expect("task panicked").expect("reserve");
    }
    for ride_id in ride_ids.iter().take(10) {
        db.release_redemption(ride_id, ReleaseReason::RideCancelledRider)
            .await
            .expect("release");
    }

    let drift = budget_reconciliation(&db).await.expect("reconcile");
    let ours = drift
        .iter()
        .find(|d| d.promotion_id == promo_id)
        .expect("campaign present in reconciliation");

    assert!(
        !ours.is_drifted(),
        "counters drifted: recorded {}/{} vs actual {}/{}",
        ours.recorded_spent,
        ours.recorded_count,
        ours.actual_spent,
        ours.actual_count
    );
}

#[tokio::test]
async fn d6_abandoned_reservations_are_found_for_release() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;

    // The case dispatch cannot signal: a rider searched, no driver was ever
    // offered the ride, and no ride_requests row was created. Nothing will
    // ever cancel or complete this booking, so only the reaper can free it.
    let orphan_rider = seed_rider(&db).await;
    let orphan_ride = ulid_string();
    db.reserve_promotion(request(&promo_id, &orphan_rider, &orphan_ride, 400))
        .await
        .expect("reserve orphan");
    age_reservation(&db, &orphan_ride, 45).await;

    // A booking whose dispatch failed and left the request Expired.
    let expired_rider = seed_rider(&db).await;
    let driver = seed_rider(&db).await;
    let expired_ride =
        seed_ride_request(&db, &expired_rider, &driver, 400, "Expired").await;
    db.reserve_promotion(request(
        &promo_id,
        &expired_rider,
        &expired_ride,
        400,
    ))
    .await
    .expect("reserve expired");
    age_reservation(&db, &expired_ride, 45).await;

    // A live booking, freshly reserved: must NOT be swept.
    let live_rider = seed_rider(&db).await;
    let live_ride =
        seed_ride_request(&db, &live_rider, &driver, 400, "Accepted").await;
    db.reserve_promotion(request(&promo_id, &live_rider, &live_ride, 400))
        .await
        .expect("reserve live");

    // An old reservation on a ride that is still in progress: also safe, the
    // TTL alone must not be enough to steal a discount mid-trip.
    let inflight_rider = seed_rider(&db).await;
    let inflight_ride =
        seed_ride_request(&db, &inflight_rider, &driver, 400, "Inprogress")
            .await;
    db.reserve_promotion(request(
        &promo_id,
        &inflight_rider,
        &inflight_ride,
        400,
    ))
    .await
    .expect("reserve inflight");
    age_reservation(&db, &inflight_ride, 45).await;

    let stale: Vec<String> = find_stale_reservations(&db, 30)
        .await
        .expect("sweep")
        .into_iter()
        .filter_map(|r| r.ride_id)
        .collect();

    assert!(
        stale.contains(&orphan_ride),
        "orphaned search must be swept"
    );
    assert!(
        stale.contains(&expired_ride),
        "expired dispatch must be swept"
    );
    assert!(
        !stale.contains(&live_ride),
        "a fresh reservation must not be swept"
    );
    assert!(
        !stale.contains(&inflight_ride),
        "an in-progress ride must not have its discount swept"
    );
}

#[tokio::test]
async fn reservation_is_recorded_with_its_identity_anchors() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;
    let ride_id = ulid_string();

    let mut req = request(&promo_id, &rider, &ride_id, 400);
    req.phone_hash = Some("hash-of-254711000111".to_string());
    req.device_id = Some("device-abc".to_string());
    db.reserve_promotion(req).await.expect("reserve");

    let redemption = db
        .find_reservation_for_ride(&ride_id)
        .await
        .expect("lookup")
        .expect("reservation exists");

    assert_eq!(redemption.state, RedemptionState::Reserved);
    assert_eq!(redemption.estimated_discount, 50);
    assert_eq!(redemption.rider_id, rider);
    // Snapshotted so a deleted-and-recreated account can still be matched.
    assert_eq!(
        redemption.phone_hash.as_deref(),
        Some("hash-of-254711000111")
    );
    assert_eq!(redemption.device_id.as_deref(), Some("device-abc"));
}
