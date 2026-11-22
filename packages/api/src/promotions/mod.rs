//! Ride discounts (promotions).
//!
//! A promotion is **platform-funded**: it reduces what the rider pays and never
//! what the driver earns. On a discounted ride the rider is charged
//! `final_fare`, the driver is credited `original_fare`, and the delta is
//! booked as a marketing liability against the driver's subscription balance
//! (see `platform_funded_credits`). That is invariant D1 and it is the reason
//! this subsystem exists in the shape it does — see `docs/promotions.md`.
//!
//! Layering: [`rules`] is pure (no I/O, fully unit-testable), while all
//! database work lives in `crate::queries::promotions`. Callers that only need
//! to price a discount should depend on [`rules`] alone.

pub mod eligibility;
pub mod rules;

use serde::{Deserialize, Serialize};

pub use eligibility::{RideContext, RiderFacts};
pub use rules::{
    DiscountType, Money, PromotionRules, RejectionReason, SettlementQuote,
    compute_discount, normalize_code, settlement_discount,
};

/// The fare split as the DRIVER must see it.
///
/// Deliberately NOT `AppliedPromotion`, the rider's view of the same discount.
/// The field names are the entire point: a driver app that reads a field called
/// `discounted_fare` and shows it as earnings has made precisely the mistake D1
/// exists to prevent, so the driver's copy contains no field that could be
/// misread that way. Every number here is labelled with who it belongs to.
///
/// This matters because Sitwego is a cash market. The rider physically hands
/// over `collect_from_rider`; the driver is paid `you_earn`; the gap arrives
/// later as a credit against their subscription. A driver who is shown only one
/// of those numbers ends up arguing with a rider at the roadside about which
/// one it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverFareSplit {
    /// Cash the rider physically hands over at the end of the trip.
    pub collect_from_rider: Money,
    /// What the driver is paid: the full, undiscounted subtotal — base fare
    /// plus every surcharge they earned (F2/F3).
    pub you_earn: Money,
    /// `you_earn - collect_from_rider` — Sitwego's share, paid into the
    /// driver's wallet rather than taken out of their earnings.
    pub platform_covers: Money,
    /// The campaign funding this ride. `None` on a full-price ride.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_id: Option<String>,
    /// False while the ride is in flight: these figures are the current best
    /// quote and can still move if the fare does (an added stop reprices).
    /// True once the ride has been settled and the numbers are final.
    pub settled: bool,
}

impl DriverFareSplit {
    /// The only constructor. `collect_from_rider` is derived rather than
    /// passed, so the three figures cannot be supplied in a combination that
    /// disagrees with itself — the arithmetic is the invariant.
    pub fn new(
        you_earn: Money,
        platform_covers: Money,
        promotion_id: Option<String>,
        settled: bool,
    ) -> Self {
        let platform_covers = platform_covers.clamp(0, you_earn.max(0));
        Self {
            collect_from_rider: you_earn - platform_covers,
            you_earn,
            platform_covers,
            promotion_id,
            settled,
        }
    }

    /// A ride with no promotion on it: the driver collects exactly what they
    /// earn. Returned rather than `None` so the driver app renders one layout
    /// for every ride instead of branching on absence.
    pub fn full_price(fare: Money, settled: bool) -> Self {
        Self::new(fare, 0, None, settled)
    }

    /// Whether a discount is actually in play, for the callers that only want
    /// to attach the split when it says something the fare alone does not.
    pub fn is_discounted(&self) -> bool {
        self.platform_covers > 0
    }
}

/// The same ride, priced as the RIDER must see it.
///
/// Deliberately derived from [`DriverFareSplit`] rather than computed
/// separately, because the two views are the same three numbers wearing
/// different labels: what the driver collects is what the rider pays, and what
/// the driver earns is the fare before the discount. Two independent
/// calculations would eventually disagree, and the one place that shows up is
/// a rider holding out cash next to a driver reading a different figure.
///
/// The labels still have to differ. `you_earn` is the driver's income and
/// means nothing to a rider; `total_fare` is the same amount described as
/// their own fare before the discount, which is what they were quoted at
/// booking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiderFareBreakdown {
    /// The fare before any discount — what the rider was quoted at booking.
    pub total_fare: Money,
    /// What the promotion takes off. Zero on a full-price ride.
    pub discount: Money,
    /// What the rider actually hands over.
    pub you_pay: Money,
    /// The campaign funding this ride. `None` on a full-price ride.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion_id: Option<String>,
    /// False while the ride is in flight: still a quote, and an added stop
    /// reprices it. True once the ride is settled and the figures are final.
    pub settled: bool,
}

impl From<DriverFareSplit> for RiderFareBreakdown {
    fn from(split: DriverFareSplit) -> Self {
        Self {
            total_fare: split.you_earn,
            discount: split.platform_covers,
            you_pay: split.collect_from_rider,
            promotion_id: split.promotion_id,
            settled: split.settled,
        }
    }
}

impl RiderFareBreakdown {
    /// Whether a discount is actually in play.
    pub fn is_discounted(&self) -> bool {
        self.discount > 0
    }
}

/// Code alphabet for generated promotion codes: uppercase letters and digits
/// with the visually ambiguous characters removed (`0`/`O`, `1`/`I`/`L`).
/// Campaign codes get read off posters and typed by hand, so an unambiguous
/// alphabet is worth more than the entropy the excluded characters would add.
pub const CODE_ALPHABET: [char; 31] = [
    '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F', 'G',
    'H', 'J', 'K', 'M', 'N', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y',
    'Z',
];

/// Length of the generated portion of a promotion code.
pub const CODE_LENGTH: usize = 8;

/// Builds a fresh promotion code, e.g. `SWG-7K3MQXA9`. Uppercase by
/// construction, so it satisfies the `promotions.code` CHECK constraint
/// without further normalisation. Mirrors the referral system's approach
/// (`queries::referral::generate_referral_code`).
pub fn generate_promotion_code() -> String {
    format!("SWG-{}", nanoid::nanoid!(CODE_LENGTH, &CODE_ALPHABET))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_codes_are_normalized_and_unambiguous() {
        for _ in 0..256 {
            let code = generate_promotion_code();
            assert_eq!(code, normalize_code(&code));
            assert_eq!(code.len(), 4 + CODE_LENGTH);
            let generated = code.strip_prefix("SWG-").expect("prefix");
            assert!(
                !generated.contains(['0', 'O', '1', 'I', 'L']),
                "ambiguous character in {code}"
            );
        }
    }

    #[test]
    fn the_split_always_adds_up() {
        let split = DriverFareSplit::new(400, 50, Some("promo".into()), false);
        assert_eq!(split.you_earn, 400);
        assert_eq!(split.collect_from_rider, 350);
        assert_eq!(split.platform_covers, 50);
        assert_eq!(
            split.collect_from_rider + split.platform_covers,
            split.you_earn
        );
        assert!(split.is_discounted());
    }

    #[test]
    fn a_full_price_ride_collects_exactly_what_it_earns() {
        let split = DriverFareSplit::full_price(400, true);
        assert_eq!(split.collect_from_rider, split.you_earn);
        assert_eq!(split.platform_covers, 0);
        assert!(split.promotion_id.is_none());
        assert!(!split.is_discounted());
    }

    #[test]
    fn the_driver_is_never_shown_a_negative_collection() {
        // A discount larger than the fare would otherwise ask the driver to
        // hand money BACK to the rider. It clamps to a free ride instead: the
        // driver still earns the full fare, which is the D1 direction.
        let split = DriverFareSplit::new(400, 900, None, false);
        assert_eq!(split.collect_from_rider, 0);
        assert_eq!(split.you_earn, 400);
        assert_eq!(split.platform_covers, 400);
    }

    #[test]
    fn the_rider_pays_exactly_what_the_driver_collects() {
        // The property the whole pair of endpoints exists to guarantee. If
        // these two ever drift, a rider and a driver are looking at different
        // numbers for the same ride with cash in between them.
        let split = DriverFareSplit::new(400, 50, Some("promo".into()), true);
        let rider = RiderFareBreakdown::from(split.clone());
        assert_eq!(rider.you_pay, split.collect_from_rider);
        assert_eq!(rider.total_fare, split.you_earn);
        assert_eq!(rider.discount, split.platform_covers);
        assert_eq!(rider.you_pay + rider.discount, rider.total_fare);
        assert!(rider.is_discounted());
    }

    #[test]
    fn a_full_price_ride_reads_the_same_to_the_rider() {
        let rider =
            RiderFareBreakdown::from(DriverFareSplit::full_price(400, false));
        assert_eq!(rider.you_pay, 400);
        assert_eq!(rider.total_fare, 400);
        assert_eq!(rider.discount, 0);
        assert!(rider.promotion_id.is_none());
        assert!(!rider.is_discounted());
    }

    #[test]
    fn generated_codes_are_distinct() {
        let codes: std::collections::HashSet<_> =
            (0..512).map(|_| generate_promotion_code()).collect();
        assert_eq!(codes.len(), 512, "code generation collided");
    }
}
