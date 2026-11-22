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
    // D8: a discount never exceeds the fare, so the rider is never owed money
    // and the platform never issues a credit through this path.
    //
    // `max(0)` on the upper bound because `clamp` panics when min > max, and a
    // negative fare is not a caller error this function may abort on — it stays
    // total for every input, which is what the D8 guarantee rests on.
    intended_discount(promo, original_fare).clamp(0, original_fare.max(0))
}

/// What the offer's rules ASK for, before the fare is allowed to veto it.
///
/// Split out of [`compute_discount`] for **F5**: the clamp there is where an
/// oversized offer loses the part the fare cannot absorb, so measuring the
/// remainder after the fact is impossible — by then both figures are the fare.
/// This is the pre-clamp intent, and the difference between the two is exactly
/// what F5 requires be recorded rather than discarded.
///
/// Never negative: a `FlatFare` priced above the ride is not a negative
/// discount, it is no discount, and no remainder either.
fn intended_discount(promo: &PromotionRules, original_fare: Money) -> Money {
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

    discount.max(0)
}

/// What settlement will charge, and whether either guard had to step in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettlementQuote {
    pub discount: Money,
    /// True when the fare moved further than tolerance allows and the discount
    /// fell back to the reserved estimate.
    pub variance_clamped: bool,
    /// **F5** — discount the campaign would have given but the fare could not
    /// absorb, i.e. how far past the subtotal the offer reached. Always `>= 0`,
    /// and `0` on the overwhelming majority of rides.
    ///
    /// Surfaced rather than dropped because it is the gap between what a
    /// campaign promises and what it can ever actually spend. A KES 900 offer
    /// meeting a KES 300 fare pays out 300; the missing 600 is not budget saved
    /// through good luck, it is an offer mispriced against the rides it is
    /// landing on, and a campaign whose remainder is routinely non-zero is
    /// buying less goodwill per shilling than its rules imply.
    pub fare_clamped_remainder: Money,
}

/// Prices a reserved discount against the fare as it actually stands.
///
/// Two callers, and they MUST agree: settlement books this number, and the
/// driver's fare breakdown quotes it mid-ride so the driver can tell a rider
/// what to hand over. If the quote and the settlement disagreed, the driver
/// would name a figure that changed underneath them at the roadside — which is
/// the whole failure this function exists to prevent.
///
/// The fare can legitimately move between booking and completion (an added
/// stop reprices the ride), so the discount is recomputed rather than replayed
/// from the estimate. What the guard blocks is the *illegitimate* move: a
/// runaway detour or a bad meter reading must not be able to drain a campaign
/// budget through one ride, so past the tolerance the discount reverts to what
/// was actually reserved.
pub fn settlement_discount(
    promo: &PromotionRules,
    reserved_estimate: Money,
    live_fare: Money,
    variance_tolerance_percent: i64,
) -> SettlementQuote {
    let recomputed = compute_discount(promo, live_fare);

    let ceiling = reserved_estimate
        .saturating_mul(100 + variance_tolerance_percent.max(0))
        / 100;
    let variance_clamped = recomputed > ceiling;
    let discount = if variance_clamped {
        reserved_estimate
    } else {
        recomputed
    };

    // D8 again, after the guard has had its say: the fallback estimate was
    // priced against a different fare and could exceed this one.
    let payable = discount.clamp(0, live_fare.max(0));

    // F5: what the offer asked for before the fare vetoed it. Taken pre-clamp,
    // because `compute_discount` above has already capped `recomputed` at the
    // fare — measuring the gap after that point would always read zero.
    let attempted = if variance_clamped {
        reserved_estimate.max(0)
    } else {
        intended_discount(promo, live_fare)
    };

    SettlementQuote {
        discount: payable,
        variance_clamped,
        fare_clamped_remainder: (attempted - payable).max(0),
    }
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
///
/// Deliberately permissive: a rider who fat-fingers the promo field must get an
/// `INVALID_CODE` rejection, not a validation error. Operator-supplied codes go
/// through [`parse_code`] instead.
pub fn normalize_code(code: &str) -> String {
    code.trim().to_uppercase()
}

/// Shortest code an operator may pick. Two characters is not a campaign name,
/// it is a typo that someone will redeem by accident.
pub const CODE_MIN_LEN: usize = 3;

/// Longest code an operator may pick. Past this nobody types it off a poster.
pub const CODE_MAX_LEN: usize = 24;

/// Why a hand-picked promotion code was refused.
///
/// An enum rather than a bare string so tests can pin the rule that fired
/// rather than the sentence describing it — the sentences are for operators and
/// should be free to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeError {
    TooShort,
    TooLong,
    /// The first character that is not `A-Z`, `0-9` or `-`.
    IllegalCharacter(char),
    LeadingHyphen,
    TrailingHyphen,
}

impl std::fmt::Display for CodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort => write!(
                f,
                "A promotion code needs at least {CODE_MIN_LEN} characters"
            ),
            Self::TooLong => write!(
                f,
                "A promotion code cannot be longer than {CODE_MAX_LEN} \
                 characters"
            ),
            Self::IllegalCharacter(c) => write!(
                f,
                "'{c}' is not allowed in a promotion code — use A-Z, 0-9 and \
                 hyphen"
            ),
            Self::LeadingHyphen => {
                write!(f, "A promotion code cannot start with a hyphen")
            }
            Self::TrailingHyphen => {
                write!(f, "A promotion code cannot end with a hyphen")
            }
        }
    }
}

/// Normalises an operator-supplied code and checks it is one a person could
/// read off a poster and type on a phone. Both steps in one call, so no call
/// site can get the order wrong or skip the second half.
///
/// The ASCII restriction is not only about legibility. The `promotions.code`
/// CHECK is `code = upper(btrim(code))` evaluated by **Postgres**, whose
/// `upper()` follows the server's `LC_CTYPE`, while Rust's `to_uppercase` is
/// always full Unicode. On a `C`-locale cluster the two disagree for any
/// non-ASCII letter and the insert dies on a constraint violation that reads
/// like a bug in the schema. Confining codes to ASCII means they cannot
/// disagree at all.
pub fn parse_code(raw: &str) -> Result<String, CodeError> {
    let code = normalize_code(raw);

    // Counted in chars, not bytes: a byte-length check would let a short
    // multi-byte string past the lower bound. Such a string fails the charset
    // test below anyway — this just keeps the two bounds honest on their own.
    let len = code.chars().count();
    if len < CODE_MIN_LEN {
        return Err(CodeError::TooShort);
    }
    if len > CODE_MAX_LEN {
        return Err(CodeError::TooLong);
    }

    if let Some(c) = code
        .chars()
        .find(|c| !(c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '-'))
    {
        return Err(CodeError::IllegalCharacter(c));
    }

    // A code with a hyphen hanging off either end reads as half-typed, and the
    // person reading it off a poster cannot tell whether it belongs.
    if code.starts_with('-') {
        return Err(CodeError::LeadingHyphen);
    }
    if code.ends_with('-') {
        return Err(CodeError::TrailingHyphen);
    }

    Ok(code)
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
    fn settlement_reprices_against_the_fare_that_actually_happened() {
        // Booked at 400 with 25% off (100 reserved), then a stop pushed the
        // fare to 440. The rider gets 25% of what they actually rode.
        let rules = percentage(2500, Some(1_000));
        let quote = settlement_discount(&rules, 100, 440, 50);
        assert_eq!(quote.discount, 110);
        assert!(!quote.variance_clamped);
    }

    #[test]
    fn variance_guard_falls_back_to_the_reserved_estimate() {
        // Same campaign, but the fare tripled — a detour bug, not a ride. With
        // a 50% tolerance the ceiling is 150, so 300 is refused and the held
        // 100 stands.
        let rules = percentage(2500, Some(10_000));
        let quote = settlement_discount(&rules, 100, 1_200, 50);
        assert_eq!(quote.discount, 100);
        assert!(quote.variance_clamped);
    }

    #[test]
    fn a_clamped_estimate_still_cannot_exceed_the_fare() {
        // The estimate was priced against a bigger fare than the one being
        // settled: the ride got CHEAPER after booking. Falling back to 300 on
        // a 200 fare would hand the rider money (D8).
        let rules = fixed(300);
        let quote = settlement_discount(&rules, 300, 200, 0);
        assert_eq!(quote.discount, 200);
    }

    #[test]
    fn a_zero_tolerance_still_admits_an_unchanged_fare() {
        // Tolerance 0 must not clamp the ordinary case, or every undisturbed
        // ride would look like an anomaly.
        let rules = percentage(2500, Some(1_000));
        let quote = settlement_discount(&rules, 100, 400, 0);
        assert_eq!(quote.discount, 100);
        assert!(!quote.variance_clamped);
    }

    // ── F5: the discount the fare could not absorb ──────────────────────────

    /// Step 5 case 4, arithmetic half: a discount larger than the fare pays out
    /// the fare and the excess is REPORTED rather than silently dropped.
    #[test]
    fn f5_an_oversized_discount_records_what_the_fare_could_not_absorb() {
        // A KES 600 offer meeting a KES 520 subtotal.
        let quote = settlement_discount(&fixed(600), 600, 520, 50);
        assert_eq!(quote.discount, 520, "the ride is free, never negative");
        assert_eq!(
            quote.fare_clamped_remainder, 80,
            "the 80 the campaign could not spend was thrown away silently"
        );
    }

    #[test]
    fn f5_an_ordinary_discount_has_no_remainder() {
        // The overwhelmingly common case. A non-zero remainder here would make
        // the signal useless by firing on every ride.
        let quote = settlement_discount(&fixed(30), 30, 520, 50);
        assert_eq!(quote.discount, 30);
        assert_eq!(quote.fare_clamped_remainder, 0);
    }

    /// The remainder measures what the offer ASKED for, which is not what
    /// `compute_discount` returns — that has already been capped at the fare.
    /// Measuring after the cap reads zero on every ride and reports nothing.
    #[test]
    fn f5_the_remainder_measures_the_discount_actually_attempted() {
        // A 300 offer meeting a 200 fare: 200 is spendable, 100 is not.
        let quote = settlement_discount(&fixed(300), 300, 200, 0);
        assert_eq!(quote.discount, 200);
        assert_eq!(quote.fare_clamped_remainder, 100);
    }

    /// A `FlatFare` priced above the ride is not an oversized discount — the
    /// rider simply keeps the cheaper fare. Reporting a remainder here would
    /// make the signal fire on every ride cheaper than the flat rate.
    #[test]
    fn f5_a_flat_fare_above_the_ride_leaves_no_remainder() {
        let quote = settlement_discount(&flat_fare(600), 0, 520, 50);
        assert_eq!(quote.discount, 0);
        assert_eq!(quote.fare_clamped_remainder, 0);
    }

    // ── F7: rounding happens once ───────────────────────────────────────────

    /// A percentage priced against the whole subtotal must not equal the same
    /// percentage rounded per line item and then summed. This is what F7 buys:
    /// with 25% on 501 + 21, per-item rounding gives 126 + 6 = 132 while the
    /// single rounding gives 131. Off-by-one per surcharge, every ride.
    #[test]
    fn f7_rounding_once_on_the_subtotal_beats_rounding_per_line_item() {
        let rules = percentage(2500, Some(i64::MAX));

        let base = 501;
        let waiting = 21;
        let once = compute_discount(&rules, base + waiting);
        let per_line =
            compute_discount(&rules, base) + compute_discount(&rules, waiting);

        assert_eq!(once, 131);
        assert_eq!(per_line, 132);
        assert_ne!(
            once, per_line,
            "this test is only meaningful while the two differ"
        );
    }

    proptest! {
        /// **F1/F5 as a property.** For any subtotal and any offer: the payable
        /// discount never exceeds the subtotal, the remainder is never
        /// negative, and `discount + remainder` accounts for everything the
        /// offer attempted. Nothing goes missing.
        #[test]
        fn f1_and_f5_hold_for_arbitrary_line_items(
            base in 0i64..100_000,
            waiting in 0i64..100_000,
            toll in 0i64..100_000,
            offer in 0i64..200_000,
        ) {
            let subtotal = base + waiting + toll;
            let quote = settlement_discount(&fixed(offer), offer, subtotal, 50);

            prop_assert!(quote.discount >= 0);
            prop_assert!(quote.discount <= subtotal, "F5: total would go negative");
            prop_assert!(quote.fare_clamped_remainder >= 0);
            // Nothing goes missing: every shilling the offer asked for is
            // either paid to the rider or reported as unspendable.
            prop_assert_eq!(
                quote.discount + quote.fare_clamped_remainder,
                offer,
                "F5: the offer must be fully accounted for"
            );
            // F1: subtotal − discount is the payable total, and it is payable.
            prop_assert!(subtotal - quote.discount >= 0);
        }
    }

    proptest! {
        /// The property the driver's breakdown depends on: quoting mid-ride
        /// and settling later run the same function over the same inputs, so
        /// the number the driver reads is the number that gets booked.
        #[test]
        fn quoting_twice_gives_the_same_answer(
            estimate in 0i64..100_000,
            fare in 0i64..1_000_000,
            bps in 0i64..=10_000,
            tolerance in 0i64..200,
        ) {
            let rules = percentage(bps, Some(i64::MAX));
            let quoted = settlement_discount(&rules, estimate, fare, tolerance);
            let settled = settlement_discount(&rules, estimate, fare, tolerance);
            prop_assert_eq!(quoted, settled);
            prop_assert!(quoted.discount >= 0);
            prop_assert!(quoted.discount <= fare);
        }
    }

    #[test]
    fn normalize_code_uppercases_and_trims() {
        assert_eq!(normalize_code("  ride50 "), "RIDE50");
        assert_eq!(normalize_code("RIDE50"), "RIDE50");
    }

    #[test]
    fn an_operator_can_name_a_campaign_something_meaningful() {
        assert_eq!(parse_code("LAUNCH"), Ok("LAUNCH".to_string()));
        assert_eq!(parse_code("SWG-SCLR"), Ok("SWG-SCLR".to_string()));
        assert_eq!(parse_code("LAUNCH2026"), Ok("LAUNCH2026".to_string()));
        assert_eq!(parse_code("2FOR1"), Ok("2FOR1".to_string()));
    }

    #[test]
    fn a_code_is_stored_the_way_a_rider_will_be_looked_up_by() {
        // Whatever an operator types, what lands in the row is what
        // `normalize_code` will produce from the rider's entry — otherwise a
        // campaign exists that nobody can redeem.
        assert_eq!(parse_code("  swg-sclr "), Ok("SWG-SCLR".to_string()));
        assert_eq!(parse_code("Launch"), Ok("LAUNCH".to_string()));
    }

    #[test]
    fn punctuation_a_phone_keyboard_buries_is_refused() {
        assert_eq!(
            parse_code("@LAUNCH"),
            Err(CodeError::IllegalCharacter('@'))
        );
        assert_eq!(
            parse_code("RIDE_50"),
            Err(CodeError::IllegalCharacter('_'))
        );
        assert_eq!(
            parse_code("L@UNCH 50%"),
            Err(CodeError::IllegalCharacter('@'))
        );
        assert_eq!(
            parse_code("SWG SCLR"),
            Err(CodeError::IllegalCharacter(' '))
        );
        assert_eq!(
            parse_code("SWG\tSCLR"),
            Err(CodeError::IllegalCharacter('\t'))
        );
    }

    /// Non-ASCII is where Rust's `to_uppercase` and Postgres' locale-dependent
    /// `upper()` can disagree, which surfaces as a CHECK violation nobody can
    /// read. Refusing it here means that can never happen.
    #[test]
    fn a_code_outside_ascii_never_reaches_the_check_constraint() {
        assert_eq!(
            parse_code("NAIROBÍ"),
            Err(CodeError::IllegalCharacter('Í'))
        );
        assert_eq!(
            parse_code("RIDE🎉"),
            Err(CodeError::IllegalCharacter('🎉'))
        );
        // `ß` uppercases to `SS`, so it lands inside ASCII and is allowed —
        // but as `STRASSE`, which is what the rider's entry normalises to as
        // well. The operator gets a code they did not literally type; that is
        // preferable to a row Postgres' CHECK would reject.
        assert_eq!(parse_code("STRAßE"), Ok("STRASSE".to_string()));
    }

    #[test]
    fn a_code_has_to_be_long_enough_to_be_deliberate() {
        assert_eq!(parse_code("AB"), Err(CodeError::TooShort));
        assert_eq!(parse_code("  A "), Err(CodeError::TooShort));
        assert_eq!(parse_code(""), Err(CodeError::TooShort));
        assert_eq!(parse_code("ABC"), Ok("ABC".to_string()));
    }

    #[test]
    fn a_code_has_to_be_short_enough_to_type() {
        let longest = "A".repeat(CODE_MAX_LEN);
        assert_eq!(parse_code(&longest), Ok(longest.clone()));
        assert_eq!(
            parse_code(&"A".repeat(CODE_MAX_LEN + 1)),
            Err(CodeError::TooLong)
        );
    }

    #[test]
    fn a_hyphen_hanging_off_either_end_reads_as_half_typed() {
        assert_eq!(parse_code("-LAUNCH"), Err(CodeError::LeadingHyphen));
        assert_eq!(parse_code("SWG-"), Err(CodeError::TrailingHyphen));
        // Interior hyphens are the whole point of allowing the character.
        assert_eq!(parse_code("SWG-SCLR-26"), Ok("SWG-SCLR-26".to_string()));
    }

    /// The coupling test. Generated and hand-picked codes share one column and
    /// one lookup, so a generated code the validator would reject means the two
    /// halves have drifted apart — which is how you end up unable to rename a
    /// draft onto a shape the system itself produces.
    #[test]
    fn every_generated_code_is_one_an_operator_could_have_typed() {
        for _ in 0..256 {
            let generated = crate::promotions::generate_promotion_code();
            assert_eq!(
                parse_code(&generated),
                Ok(generated.clone()),
                "the generator produced a code its own validator refuses"
            );
        }
    }

    #[test]
    fn existence_reasons_are_masked_but_eligibility_reasons_are_not() {
        assert!(RejectionReason::Expired.is_code_existence_leak());
        assert!(RejectionReason::NotActive.is_code_existence_leak());
        assert!(!RejectionReason::BelowMinFare.is_code_existence_leak());
        assert!(!RejectionReason::RiderLimitReached.is_code_existence_leak());
    }
}
