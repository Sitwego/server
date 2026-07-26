//! Pure promotion domain logic. No I/O, no database, no clock reads beyond
//! what the caller passes in.
//!
//! Everything that decides "how much is this discount worth" lives here and
//! ONLY here — validation, reservation and settlement all call
//! [`compute_discount`], so the number a rider is quoted, the number reserved
//! against the budget and the number finally charged can never diverge through
//! three separate implementations.
//!
//! Money is `i64` WHOLE KES throughout. No floating point appears anywhere in
//! this module: fares in this system are whole shillings, and integer math is
//! the only way `original_fare == final_fare + discount` holds exactly (D2).

use serde::{Deserialize, Serialize};

/// Whole Kenyan shillings. Alias rather than a newtype so the arithmetic below
/// stays readable; every value crossing this module's boundary is already
/// validated non-negative by the database CHECK constraints.
pub type Money = i64;

/// Basis-point denominator: 10_000 bps = 100%.
const BPS_DENOMINATOR: i64 = 10_000;

/// How a promotion's `value` is interpreted. Mirrors the Postgres
/// `promotion_discount_type` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiscountType {
    /// `value` is basis points (2500 = 25%), capped by `max_discount`.
    Percentage,
    /// `value` is a flat discount in whole KES.
    FixedAmount,
    /// `value` is the fare the rider ends up paying.
    FlatFare,
}

/// The subset of a promotion row that the discount math needs. Deliberately
/// decoupled from the SeaORM model so the rules can be unit-tested without a
/// database and without constructing an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromotionRules {
    pub discount_type: DiscountType,
    pub value: Money,
    /// Required (and enforced by a CHECK constraint) for [`DiscountType::Percentage`].
    pub max_discount: Option<Money>,
}

/// Computes the discount for `original_fare` under `promo`.
///
/// Total and pure: every input produces a value in `0..=original_fare`, which
/// is what guarantees D8 (no negative fares) and lets D2's conservation
/// identity hold by construction — the caller derives
/// `final_fare = original_fare - compute_discount(..)` and never the reverse.
///
/// Rounding is rider-favourable: a percentage discount rounds UP, so the amount
/// payable rounds down. This is the only place in the subsystem that rounds.
pub fn compute_discount(promo: &PromotionRules, original_fare: Money) -> Money {
    // A non-positive fare has nothing to discount. Guarding here keeps every
    // branch below free of sign edge cases.
    if original_fare <= 0 {
        return 0;
    }

    let discount = match promo.discount_type {
        DiscountType::Percentage => {
            // Ceiling division on a product of non-negative values, written
            // out because i64::div_ceil is still unstable. Saturating so an
            // absurd `value` clamps instead of wrapping; the clamp at the end
            // brings it back inside the fare either way.
            let product = original_fare.saturating_mul(promo.value.max(0));
            let raw = product
                .saturating_add(BPS_DENOMINATOR - 1)
                .saturating_div(BPS_DENOMINATOR);
            match promo.max_discount {
                Some(cap) => raw.min(cap.max(0)),
                None => raw,
            }
        }
        DiscountType::FixedAmount => promo.value.max(0),
        // The rider pays `value`; anything already cheaper is left alone.
        DiscountType::FlatFare => {
            original_fare.saturating_sub(promo.value.max(0))
        }
    };

    // D8: a discount never exceeds the fare, so the rider is never owed money
    // and the platform never issues a credit through this path.
    discount.clamp(0, original_fare)
}

/// Why a promotion could not be used. Returned to riders as a stable machine
/// code so the app can localise the copy, and logged on every rejection so
/// marketing can answer "why are redemptions low" from data rather than guesswork.
///
/// `InvalidCode` is deliberately overloaded: an unknown code and a known but
/// ineligible code look identical from outside, which stops the endpoint from
/// being used to enumerate the code space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RejectionReason {
    InvalidCode,
    NotActive,
    NotStarted,
    Expired,
    Exhausted,
    BudgetExhausted,
    RideTypeIneligible,
    BelowMinFare,
    RiderLimitReached,
    NotFirstRide,
    OutsideServiceArea,
    ChannelIneligible,
}

impl RejectionReason {
    /// Stable string form for structured logs and metric labels.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidCode => "INVALID_CODE",
            Self::NotActive => "NOT_ACTIVE",
            Self::NotStarted => "NOT_STARTED",
            Self::Expired => "EXPIRED",
            Self::Exhausted => "EXHAUSTED",
            Self::BudgetExhausted => "BUDGET_EXHAUSTED",
            Self::RideTypeIneligible => "RIDE_TYPE_INELIGIBLE",
            Self::BelowMinFare => "BELOW_MIN_FARE",
            Self::RiderLimitReached => "RIDER_LIMIT_REACHED",
            Self::NotFirstRide => "NOT_FIRST_RIDE",
            Self::OutsideServiceArea => "OUTSIDE_SERVICE_AREA",
            Self::ChannelIneligible => "CHANNEL_INELIGIBLE",
        }
    }

    /// Whether the reason should be masked as [`Self::InvalidCode`] before it
    /// reaches a rider. Eligibility reasons are useful feedback ("your fare is
    /// below the minimum"); existence reasons are not, because they confirm a
    /// guessed code is real.
    pub const fn is_code_existence_leak(self) -> bool {
        matches!(
            self,
            Self::NotActive
                | Self::NotStarted
                | Self::Expired
                | Self::Exhausted
        )
    }
}

/// Normalises a rider-entered code to the stored form: uppercase, trimmed.
/// The `promotions.code` CHECK constraint enforces the same shape at rest, so
/// writes and lookups cannot disagree about casing.
pub fn normalize_code(code: &str) -> String {
    code.trim().to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn percentage(bps: i64, cap: Option<i64>) -> PromotionRules {
        PromotionRules {
            discount_type: DiscountType::Percentage,
            value: bps,
            max_discount: cap,
        }
    }

    fn fixed(amount: i64) -> PromotionRules {
        PromotionRules {
            discount_type: DiscountType::FixedAmount,
            value: amount,
            max_discount: None,
        }
    }

    fn flat_fare(pays: i64) -> PromotionRules {
        PromotionRules {
            discount_type: DiscountType::FlatFare,
            value: pays,
            max_discount: None,
        }
    }

    #[test]
    fn percentage_rounds_up_in_riders_favour() {
        // 25% of 101 is 25.25 → the rider gets 26 off, paying 75.
        assert_eq!(compute_discount(&percentage(2500, Some(1_000)), 101), 26);
        // Exact division needs no rounding.
        assert_eq!(compute_discount(&percentage(2500, Some(1_000)), 100), 25);
        // 1 bps of 1 KES still rounds up to a whole shilling off.
        assert_eq!(compute_discount(&percentage(1, Some(1_000)), 1), 1);
    }

    #[test]
    fn percentage_respects_cap() {
        // 50% of 1000 = 500, capped at 200.
        assert_eq!(compute_discount(&percentage(5000, Some(200)), 1_000), 200);
    }

    #[test]
    fn fixed_amount_is_capped_by_the_fare() {
        assert_eq!(compute_discount(&fixed(100), 250), 100);
        // D8: a 300 KES discount on a 250 KES fare pays out 250, not 300.
        assert_eq!(compute_discount(&fixed(300), 250), 250);
    }

    #[test]
    fn flat_fare_charges_the_rider_the_stated_amount() {
        // Rider pays 99 on a 250 fare → 151 off.
        assert_eq!(compute_discount(&flat_fare(99), 250), 151);
        // Fare already below the flat price → nothing off.
        assert_eq!(compute_discount(&flat_fare(99), 80), 0);
        assert_eq!(compute_discount(&flat_fare(99), 99), 0);
    }

    #[test]
    fn zero_and_negative_fares_yield_no_discount() {
        for rules in [percentage(5000, Some(500)), fixed(100), flat_fare(10)] {
            assert_eq!(compute_discount(&rules, 0), 0);
            assert_eq!(compute_discount(&rules, -5), 0);
        }
    }

    #[test]
    fn hundred_percent_discount_makes_the_ride_free_but_not_negative() {
        let free = percentage(10_000, Some(i64::MAX));
        assert_eq!(compute_discount(&free, 450), 450);
    }

    #[test]
    fn uncapped_percentage_is_still_bounded_by_the_fare() {
        // max_discount is NOT NULL-checked for percentage promotions at the DB
        // level, but the function must stay total if one ever arrives.
        assert_eq!(compute_discount(&percentage(20_000, None), 100), 100);
    }

    proptest! {
        /// The universal invariant: whatever the configuration, the discount is
        /// never negative and never exceeds the fare (D8).
        #[test]
        fn discount_is_always_within_fare(
            fare in 0i64..10_000_000,
            value in 0i64..10_000_000,
            cap in proptest::option::of(0i64..10_000_000),
            kind in 0usize..3,
        ) {
            let discount_type = match kind {
                0 => DiscountType::Percentage,
                1 => DiscountType::FixedAmount,
                _ => DiscountType::FlatFare,
            };
            let rules = PromotionRules { discount_type, value, max_discount: cap };
            let discount = compute_discount(&rules, fare);
            prop_assert!(discount >= 0, "negative discount: {discount}");
            prop_assert!(discount <= fare, "discount {discount} exceeds fare {fare}");
        }

        /// Conservation (D2) holds by construction for every input.
        #[test]
        fn fare_conservation_holds(
            fare in 0i64..10_000_000,
            value in 0i64..10_000_000,
            kind in 0usize..3,
        ) {
            let discount_type = match kind {
                0 => DiscountType::Percentage,
                1 => DiscountType::FixedAmount,
                _ => DiscountType::FlatFare,
            };
            let rules = PromotionRules {
                discount_type,
                value,
                max_discount: Some(value),
            };
            let discount = compute_discount(&rules, fare);
            let final_fare = fare - discount;
            prop_assert!(final_fare >= 0);
            prop_assert_eq!(final_fare + discount, fare);
        }

        /// Percentage rounding always favours the rider: the discount is never
        /// smaller than the exact (truncated) share.
        #[test]
        fn percentage_never_rounds_against_the_rider(
            fare in 1i64..1_000_000,
            bps in 0i64..=10_000,
        ) {
            let rules = percentage(bps, Some(i64::MAX));
            let discount = compute_discount(&rules, fare);
            prop_assert!(discount >= fare * bps / 10_000);
        }

        /// Extreme values must not panic or wrap.
        #[test]
        fn saturates_instead_of_overflowing(
            fare in (i64::MAX - 1_000)..i64::MAX,
            value in (i64::MAX - 1_000)..i64::MAX,
        ) {
            for discount_type in [
                DiscountType::Percentage,
                DiscountType::FixedAmount,
                DiscountType::FlatFare,
            ] {
                let rules = PromotionRules { discount_type, value, max_discount: None };
                let discount = compute_discount(&rules, fare);
                prop_assert!((0..=fare).contains(&discount));
            }
        }
    }

    #[test]
    fn normalize_code_uppercases_and_trims() {
        assert_eq!(normalize_code("  ride50 "), "RIDE50");
        assert_eq!(normalize_code("RIDE50"), "RIDE50");
    }

    #[test]
    fn existence_reasons_are_masked_but_eligibility_reasons_are_not() {
        assert!(RejectionReason::Expired.is_code_existence_leak());
        assert!(RejectionReason::NotActive.is_code_existence_leak());
        assert!(!RejectionReason::BelowMinFare.is_code_existence_leak());
        assert!(!RejectionReason::RiderLimitReached.is_code_existence_leak());
    }
}
