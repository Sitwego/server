//! Offers-screen and auto-apply integration tests.
//!
//! The property that matters: the offers list is exactly the set of campaigns
//! that would succeed at booking. Showing a code the booking then refuses is a
//! bad experience; showing a code the rider is not entitled to leaks it.

mod common;

use api::promotions::eligibility::RideContext;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
};
use api::schemas::promotions::{PromotionChannel, PromotionStatus};
use common::{
    PromotionSpec, connect, seed_promotion, seed_ride, seed_ride_request,
    seed_rider,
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

/// Offers for this rider, as promotion ids.
async fn offer_ids(
    db: &db_store::Database,
    rider: &str,
    fare: i64,
    auto_only: bool,
) -> Vec<String> {
    db.eligible_promotions(rider, &ride_ctx(fare), PICKUP, auto_only)
        .await
        .expect("eligible")
        .into_iter()
        .map(|e| e.promotion.id)
        .collect()
}

#[tokio::test]
async fn offers_list_only_campaigns_the_rider_can_actually_use() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    let usable = seed_promotion(&db, PromotionSpec::default()).await;
    let paused = seed_promotion(
        &db,
        PromotionSpec {
            status: PromotionStatus::Paused,
            ..Default::default()
        },
    )
    .await;
    let too_expensive = seed_promotion(
        &db,
        PromotionSpec {
            min_fare: 5_000,
            ..Default::default()
        },
    )
    .await;
    let wrong_category = seed_promotion(
        &db,
        PromotionSpec {
            ride_types: vec!["Bike".to_string()],
            ..Default::default()
        },
    )
    .await;

    let offers = offer_ids(&db, &rider, 400, false).await;

    assert!(offers.contains(&usable));
    // Each of these would be refused at booking, so showing them would be
    // an invitation to a failure.
    assert!(!offers.contains(&paused));
    assert!(!offers.contains(&too_expensive));
    assert!(!offers.contains(&wrong_category));
}

#[tokio::test]
async fn offers_are_ordered_best_value_first() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    let small = seed_promotion(
        &db,
        PromotionSpec {
            value: 20,
            ..Default::default()
        },
    )
    .await;
    let large = seed_promotion(
        &db,
        PromotionSpec {
            value: 150,
            ..Default::default()
        },
    )
    .await;
    let medium = seed_promotion(
        &db,
        PromotionSpec {
            value: 80,
            ..Default::default()
        },
    )
    .await;

    let offers = db
        .eligible_promotions(&rider, &ride_ctx(400), PICKUP, false)
        .await
        .expect("eligible");

    let ours: Vec<_> = offers
        .iter()
        .filter(|e| [&small, &large, &medium].contains(&&e.promotion.id))
        .collect();
    assert_eq!(ours.len(), 3);
    assert_eq!(ours[0].promotion.id, large);
    assert_eq!(ours[0].discount, 150);
    assert_eq!(ours[1].promotion.id, medium);
    assert_eq!(ours[2].promotion.id, small);
}

/// Two campaigns worth exactly the same amount used to be ranked by whatever
/// order Postgres handed the rows back in, which meant the one that actually
/// spent was decided by physical row layout. An operator watching a new
/// campaign sit at zero redemptions had no way to explain it — the older row
/// won every time, invisibly.
///
/// The tie goes to the campaign that expires first: use it or lose it.
#[tokio::test]
async fn of_two_equally_good_offers_the_one_expiring_first_is_taken() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let now = chrono::Utc::now().fixed_offset();

    // Seeded in the order that would come out WRONG if row order still
    // decided: the one that should lose is inserted first.
    let ends_next_month = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: true,
            valid_until: Some(now + chrono::Duration::days(30)),
            ..Default::default()
        },
    )
    .await;
    let ends_on_saturday = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: true,
            valid_until: Some(now + chrono::Duration::days(3)),
            ..Default::default()
        },
    )
    .await;

    // Filtered to ours: the suite shares one database and other tests seed
    // their own live campaigns concurrently.
    let ours: Vec<String> = offer_ids(&db, &rider, 400, true)
        .await
        .into_iter()
        .filter(|id| *id == ends_on_saturday || *id == ends_next_month)
        .collect();

    assert_eq!(
        ours,
        vec![ends_on_saturday, ends_next_month],
        "the campaign about to expire should be spent first"
    );
}

/// Same value, same expiry — and still a defined answer. The one the operator
/// set up most recently is the one they meant to run.
#[tokio::test]
async fn of_two_offers_alike_in_every_way_the_newer_campaign_is_taken() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let now = chrono::Utc::now().fixed_offset();
    // Identical to the microsecond, so `valid_until` cannot settle this and
    // the test is genuinely about `created_at`.
    let expiry = now + chrono::Duration::days(7);

    let last_month = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: true,
            valid_until: Some(expiry),
            created_at: Some(now - chrono::Duration::days(30)),
            ..Default::default()
        },
    )
    .await;
    let this_morning = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: true,
            valid_until: Some(expiry),
            created_at: Some(now - chrono::Duration::hours(3)),
            ..Default::default()
        },
    )
    .await;

    let ours: Vec<String> = offer_ids(&db, &rider, 400, true)
        .await
        .into_iter()
        .filter(|id| *id == this_morning || *id == last_month)
        .collect();

    assert_eq!(ours, vec![this_morning, last_month]);
}

#[tokio::test]
async fn a_code_the_rider_has_already_used_disappears_from_their_offers() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let promo_id = seed_promotion(&db, PromotionSpec::default()).await;

    assert!(offer_ids(&db, &rider, 400, false).await.contains(&promo_id));

    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: ulid_string(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");

    assert!(
        !offer_ids(&db, &rider, 400, false).await.contains(&promo_id),
        "a spent per-rider allowance must not still be advertised"
    );

    // ...but it is still on offer to somebody else.
    let other = seed_rider(&db).await;
    assert!(offer_ids(&db, &other, 400, false).await.contains(&promo_id));
}

#[tokio::test]
async fn first_ride_offers_are_hidden_from_returning_riders() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            first_ride_only: true,
            auto_apply: true,
            ..Default::default()
        },
    )
    .await;

    let newcomer = seed_rider(&db).await;
    assert!(offer_ids(&db, &newcomer, 400, false).await.contains(&promo_id));

    let returning = seed_rider(&db).await;
    let driver = seed_rider(&db).await;
    let ride_id =
        seed_ride_request(&db, &returning, &driver, 400, "Completed").await;
    seed_ride(&db, &ride_id, &returning, &driver, 400, "Completed").await;

    assert!(
        !offer_ids(&db, &returning, 400, false).await.contains(&promo_id),
        "a first-ride offer must not be shown to someone who has ridden"
    );
}

#[tokio::test]
async fn auto_apply_filter_excludes_code_only_campaigns() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    let code_only = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: false,
            ..Default::default()
        },
    )
    .await;
    let automatic = seed_promotion(
        &db,
        PromotionSpec {
            auto_apply: true,
            ..Default::default()
        },
    )
    .await;

    let auto = offer_ids(&db, &rider, 400, true).await;
    assert!(auto.contains(&automatic));
    assert!(
        !auto.contains(&code_only),
        "a campaign requiring a code must not apply itself"
    );

    // Both still appear on the Offers screen, which lists everything usable.
    let all = offer_ids(&db, &rider, 400, false).await;
    assert!(all.contains(&code_only));
    assert!(all.contains(&automatic));
}

#[tokio::test]
async fn auto_apply_picks_the_best_value_campaign() {
    let db = connect().await;
    let rider = seed_rider(&db).await;

    let worse = seed_promotion(
        &db,
        PromotionSpec {
            value: 30,
            auto_apply: true,
            ..Default::default()
        },
    )
    .await;
    let best = seed_promotion(
        &db,
        PromotionSpec {
            value: 120,
            auto_apply: true,
            ..Default::default()
        },
    )
    .await;

    let auto = db
        .eligible_promotions(&rider, &ride_ctx(400), PICKUP, true)
        .await
        .expect("eligible");

    // Scoped to this test's own campaigns: the test database is shared and
    // persists between runs, so asserting on the globally best campaign would
    // be answered by whatever some other test happened to seed.
    let positions: Vec<_> = auto
        .iter()
        .enumerate()
        .filter(|(_, e)| [&worse, &best].contains(&&e.promotion.id))
        .collect();
    assert_eq!(positions.len(), 2);
    assert_eq!(
        positions[0].1.promotion.id, best,
        "the better campaign must sort first — the booking path takes the head"
    );
    assert_eq!(positions[0].1.discount, 120);
    assert_eq!(positions[1].1.promotion.id, worse);
}

#[tokio::test]
async fn an_exhausted_campaign_drops_off_the_offers_list() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            max_total_redemptions: Some(1),
            ..Default::default()
        },
    )
    .await;

    let first = seed_rider(&db).await;
    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: promo_id.clone(),
            rider_id: first,
            ride_id: ulid_string(),
            ride: ride_ctx(400),
            pickup: PICKUP,
            phone_hash: None,
            device_id: None,
        })
        .await
        .expect("reserve");
    assert!(matches!(outcome, ReservationOutcome::Reserved(_)));

    // The single redemption is gone; nobody else should be offered it.
    let other = seed_rider(&db).await;
    assert!(!offer_ids(&db, &other, 400, false).await.contains(&promo_id));
}

#[tokio::test]
async fn a_campaign_too_expensive_for_the_remaining_budget_is_not_offered() {
    let db = connect().await;
    let rider = seed_rider(&db).await;
    let spender = seed_rider(&db).await;

    // 60 of budget; a 50 KES discount fits once, then 10 remain.
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            value: 50,
            budget_cap: Some(60),
            ..Default::default()
        },
    )
    .await;

    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: spender,
        ride_id: ulid_string(),
        ride: ride_ctx(400),
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");

    assert!(
        !offer_ids(&db, &rider, 400, false).await.contains(&promo_id),
        "a campaign that cannot afford this ride's discount must not be offered"
    );
}
