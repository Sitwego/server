//! **F2** — a discount prices against the post-surcharge subtotal.
//!
//! The defect these exist for: a KES 500 ride with a KES 20 waiting charge and
//! a KES 30 promotion settled as 500/470. The rider was told to hand over 470
//! when they owed 490, and the driver — who had done the waiting — was credited
//! 500 instead of 520.
//!
//! It survived review because it *reconciled*. Both sides of the split were
//! computed off `ride.fare`, the bare pre-surcharge estimate, so
//! `driver_credit − rider_charge` still equalled `discount_amount` exactly.
//! F4 held while F1 and F2 were both broken, which is precisely why F4 alone is
//! not enough of a check and why these tests assert the line items sum.
//!
//! The surcharge only ever lived in `ride_fare.components`; `start_ride` copies
//! `ride_requests.fare` into `ride.fare` and nothing adds to it afterwards
//! except the stop-detour reprice. So every test here seeds a `ride_fare`
//! snapshot — a test that skips it is testing a ride with no surcharge on it.

mod common;

use api::promotions::eligibility::RideContext;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest, Settlement,
};
use api::schemas::promotions::{PromotionChannel, PromotionDiscountType};
use common::{
    PromotionSpec, connect, seed_driver, seed_promotion, seed_ride,
    seed_ride_fare, seed_ride_request, seed_rider,
};
use db_store::Database;

const PICKUP: (f64, f64) = (-1.286389, 36.817223);
const TOLERANCE: i64 = 50;

/// A completed ride priced at `base` with `surcharges` on top, carrying
/// `promo_id`, settled. Returns the settlement and the ride id.
async fn settle_ride_with_surcharges(
    db: &Database,
    promo_id: &str,
    base: i64,
    surcharges: &[(&str, i64)],
) -> (Settlement, String) {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    let ride_id =
        seed_ride_request(db, &rider, &driver, base, "Accepted").await;

    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: promo_id.to_string(),
            rider_id: rider.clone(),
            ride_id: ride_id.clone(),
            ride: RideContext {
                ride_type: "Swift".to_string(),
                // The rider books against the estimate; surcharges accrue after.
                estimated_fare: base,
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

    // `ride.fare` is the bare estimate, exactly as `start_ride` writes it.
    seed_ride(db, &ride_id, &rider, &driver, base, "Completed").await;
    seed_ride_fare(db, &ride_id, base, surcharges).await;

    let settlement = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("a discounted ride must settle");

    (settlement, ride_id)
}

fn fixed(value: i64) -> PromotionSpec {
    PromotionSpec {
        discount_type: PromotionDiscountType::FixedAmount,
        value,
        ..Default::default()
    }
}

/// **Case 1 — the reported defect.** `base=500, waiting=20, discount=30`.
#[tokio::test]
async fn case1_a_waiting_charge_is_part_of_what_the_discount_applies_to() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;

    let (settlement, ride_id) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    // F2: the subtotal is base + surcharges, not the base alone.
    assert_eq!(
        settlement.original_fare, 520,
        "the waiting charge was left out of the subtotal the discount prices against"
    );
    assert_eq!(settlement.discount, 30);
    // F1: 500 + 20 − 30. The number in the bug report was 470.
    assert_eq!(
        settlement.final_fare, 490,
        "the rider was charged as though the waiting charge did not exist"
    );

    // And the same figures reach both apps, since one query feeds both.
    let split = db
        .driver_fare_split(&ride_id, 500, true, TOLERANCE)
        .await
        .expect("driver fare split");
    assert_eq!(split.collect_from_rider, 490);
    assert_eq!(split.you_earn, 520);
    assert_eq!(split.platform_covers, 30);
}

/// **Case 2** — `base=500, waiting=0, discount=30`. Guards against a "fix"
/// that only works when a surcharge happens to be present.
#[tokio::test]
async fn case2_a_ride_with_no_surcharge_is_unchanged() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;

    let (settlement, _) =
        settle_ride_with_surcharges(&db, &promo_id, 500, &[]).await;

    assert_eq!(settlement.original_fare, 500);
    assert_eq!(settlement.discount, 30);
    assert_eq!(settlement.final_fare, 470);
}

/// **Case 3** — `base=500, waiting=20, discount=0`. No promotion in play, so
/// the rider owes the whole subtotal.
#[tokio::test]
async fn case3_a_surcharge_with_no_discount_is_fully_payable() {
    let db = connect().await;
    // A campaign worth nothing: the reservation exists, the discount is zero.
    let promo_id = seed_promotion(&db, fixed(0)).await;

    let (settlement, ride_id) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    assert_eq!(settlement.original_fare, 520);
    assert_eq!(settlement.discount, 0);
    assert_eq!(settlement.final_fare, 520);

    let split = db
        .driver_fare_split(&ride_id, 500, true, TOLERANCE)
        .await
        .expect("driver fare split");
    assert_eq!(split.collect_from_rider, 520);
    assert_eq!(split.you_earn, 520);
}

/// **Case 4 (F5)** — `base=500, waiting=20, discount=600`. The ride is free,
/// never negative, and the 80 the fare could not absorb is reported.
#[tokio::test]
async fn case4_a_discount_larger_than_the_subtotal_clamps_and_records_the_rest()
{
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(600)).await;

    let (settlement, _) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    assert_eq!(settlement.original_fare, 520);
    assert_eq!(settlement.discount, 520);
    assert_eq!(
        settlement.final_fare, 0,
        "F5: the total may never go negative"
    );
    assert_eq!(
        settlement.fare_clamped_remainder, 80,
        "F5: the unspendable 80 was discarded instead of recorded"
    );
}

/// **Case 5 (F1)** — every surcharge in the schema enters the sum, not just
/// the one that was reported. A fix keyed on `waiting_charge` fails here.
#[tokio::test]
async fn case5_every_surcharge_enters_the_subtotal() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;

    let (settlement, _) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[
            ("waiting_charge", 20),
            ("toll", 80),
            ("extra_dx", 15),
            ("fuel_surcharge", 10),
        ],
    )
    .await;

    assert_eq!(settlement.original_fare, 625, "500 + 20 + 80 + 15 + 10");
    assert_eq!(settlement.discount, 30);
    assert_eq!(settlement.final_fare, 595);
}

/// **Case 6 (F3)** — the driver earns the whole subtotal. The discount is
/// Sitwego's to fund, and D1 says it never comes out of driver pay.
#[tokio::test]
async fn case6_the_driver_earns_the_subtotal_undiminished_by_the_discount() {
    use api::queries::wallet::WalletQueries;
    use sea_orm::EntityTrait;

    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;

    let (settlement, ride_id) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    // What every driver-facing surface reads (`ride::Model::driver_fare`).
    let ride = api::schemas::ride::Entity::find_by_id(ride_id.clone())
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");
    assert_eq!(
        ride.driver_fare().map(|f| f.trunc().to_string()),
        Some("520".to_string()),
        "D1/F3 VIOLATED: the driver would be paid less because a rider used a \
         promotion, or would go unpaid for the waiting"
    );

    // F4: driver credit − rider charge == the discount, and all three now agree
    // on a subtotal that includes the surcharge.
    assert_eq!(
        settlement.original_fare - settlement.final_fare,
        settlement.discount
    );

    // The platform's 30 reaches the driver as money, not as a smaller bill.
    let driver = ride.driver_id.clone();
    let balance = db.get_wallet_balance(&driver).await.expect("balance");
    assert_eq!(balance, rust_decimal::Decimal::from(30));
}

/// **Case 7 (F7)** — rounding happens once, on the subtotal.
///
/// A percentage applied per line item and summed gives a different answer than
/// the same percentage on the total. 25% of 501 is 126 (rounds up, in the
/// rider's favour) and 25% of 21 is 6, summing to 132; 25% of 522 is 131. The
/// one-shilling gap is per surcharge, on every ride.
#[tokio::test]
async fn case7_rounding_happens_once_on_the_subtotal() {
    let db = connect().await;
    let promo_id = seed_promotion(
        &db,
        PromotionSpec {
            discount_type: PromotionDiscountType::Percentage,
            value: 2_500,
            max_discount: Some(10_000),
            ..Default::default()
        },
    )
    .await;

    let (settlement, _) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        501,
        &[("waiting_charge", 21)],
    )
    .await;

    assert_eq!(settlement.original_fare, 522);
    assert_eq!(
        settlement.discount, 131,
        "rounding was applied per line item rather than once on the subtotal"
    );
    assert_eq!(settlement.final_fare, 391);
}

/// A snapshot that prices the ride below the ride row is not a subtotal — it is
/// stale or partial. Trusting it would cut what the driver earns, so the ride
/// row wins.
#[tokio::test]
async fn a_snapshot_below_the_ride_row_never_lowers_what_the_driver_earns() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;

    // Snapshot total 300 against a ride row of 500.
    let (settlement, _) =
        settle_ride_with_surcharges(&db, &promo_id, 300, &[]).await;
    assert_eq!(settlement.original_fare, 300, "sanity: the aligned case");

    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: ride_id.clone(),
        ride: RideContext {
            ride_type: "Swift".to_string(),
            estimated_fare: 500,
            channel: PromotionChannel::SitwegoApp,
            geo_ok: true,
        },
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");
    seed_ride(&db, &ride_id, &rider, &driver, 500, "Completed").await;
    seed_ride_fare(&db, &ride_id, 300, &[]).await;

    let settled = db
        .settle_redemption(&ride_id, TOLERANCE)
        .await
        .expect("settle")
        .expect("must settle");
    assert_eq!(
        settled.original_fare, 500,
        "a stale snapshot was allowed to cut the driver's earnings"
    );
}

/// Before trip start there is no `ride` row and no snapshot, so the agreed fare
/// is the whole story. The quote must still answer.
#[tokio::test]
async fn a_ride_that_has_not_started_quotes_against_the_agreed_fare() {
    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 400, "Accepted").await;

    db.reserve_promotion(ReservationRequest {
        promotion_id: promo_id.clone(),
        rider_id: rider.clone(),
        ride_id: ride_id.clone(),
        ride: RideContext {
            ride_type: "Swift".to_string(),
            estimated_fare: 400,
            channel: PromotionChannel::SitwegoApp,
            geo_ok: true,
        },
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");

    let split = db
        .driver_fare_split(&ride_id, 400, true, TOLERANCE)
        .await
        .expect("driver fare split");
    assert_eq!(split.you_earn, 400);
    assert_eq!(split.collect_from_rider, 370);
    assert!(!split.settled);
}

// ── Driver earnings (F3) ────────────────────────────────────────────────────
//
// `confirm_collected_cash` builds the `driver_earning` row from
// `ride_subtotal`, so these call it directly — the handler around it only adds
// an HTTP envelope and the driver's own discount fields.

/// The surcharge defect was never limited to discounted rides. A driver who
/// waited at the pickup on an ORDINARY full-price ride was credited the bare
/// estimate, because `ride.fare` is all `driver_fare()` has to fall back on and
/// nothing outside `ride_fare` ever knew the waiting charge existed.
#[tokio::test]
async fn a_full_price_ride_pays_the_driver_for_the_waiting_they_did() {
    use api::queries::ride_fare::ride_subtotal;
    use sea_orm::EntityTrait;

    let db = connect().await;
    let rider = seed_rider(&db).await;
    let driver = seed_driver(&db).await;
    let ride_id =
        seed_ride_request(&db, &rider, &driver, 500, "Accepted").await;
    seed_ride(&db, &ride_id, &rider, &driver, 500, "Completed").await;
    seed_ride_fare(&db, &ride_id, 500, &[("waiting_charge", 20)]).await;

    let ride = api::schemas::ride::Entity::find_by_id(ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");

    // No promotion anywhere near this ride: `original_fare` is NULL and
    // `driver_fare()` resolves to the 500 estimate.
    assert!(ride.original_fare.is_none(), "sanity: an undiscounted ride");
    assert_eq!(
        ride_subtotal(db.conn(), &ride).await.expect("subtotal"),
        520,
        "the driver would be credited 500 for a trip on which they earned 520"
    );
}

/// F3: the discount comes out of Sitwego's pocket, never the driver's, and the
/// subtotal they earn is the one with the surcharge in it.
#[tokio::test]
async fn a_discounted_ride_still_pays_the_driver_the_whole_subtotal() {
    use api::queries::ride_fare::ride_subtotal;
    use sea_orm::EntityTrait;

    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;
    let (_settlement, ride_id) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    let ride = api::schemas::ride::Entity::find_by_id(ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");

    // The rider pays 490; the driver earns 520. Both true at once — that gap is
    // the promotion, and it is Sitwego's to fund.
    assert_eq!(ride.rider_fare().unwrap().trunc().to_string(), "490");
    assert_eq!(
        ride_subtotal(db.conn(), &ride).await.expect("subtotal"),
        520,
        "F3 VIOLATED: the rider's discount was taken out of driver earnings"
    );
}

/// The fallback when no snapshot exists must be `driver_fare()`, never `fare`.
///
/// On a settled discounted ride `fare` is what the RIDER paid. Falling back to
/// it would hand the driver the marketing spend to fund — the exact failure D1
/// exists to prevent, reintroduced through a missing row.
#[tokio::test]
async fn a_missing_snapshot_never_pays_the_driver_the_discounted_amount() {
    use api::queries::ride_fare::ride_subtotal;
    use sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement};

    let db = connect().await;
    let promo_id = seed_promotion(&db, fixed(30)).await;
    let (_settlement, ride_id) = settle_ride_with_surcharges(
        &db,
        &promo_id,
        500,
        &[("waiting_charge", 20)],
    )
    .await;

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "DELETE FROM ride_fare WHERE ride_id = $1",
            vec![ride_id.clone().into()],
        ))
        .await
        .expect("drop the snapshot");

    let ride = api::schemas::ride::Entity::find_by_id(ride_id)
        .one(db.conn())
        .await
        .expect("load ride")
        .expect("ride exists");

    assert_eq!(
        ride_subtotal(db.conn(), &ride).await.expect("subtotal"),
        520,
        "D1 VIOLATED: with no snapshot the driver was paid what the rider paid"
    );
}
