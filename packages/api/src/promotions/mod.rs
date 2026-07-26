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

pub use eligibility::{RideContext, RiderFacts};
pub use rules::{
    DiscountType, Money, PromotionRules, RejectionReason, compute_discount,
    normalize_code,
};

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
    fn generated_codes_are_distinct() {
        let codes: std::collections::HashSet<_> =
            (0..512).map(|_| generate_promotion_code()).collect();
        assert_eq!(codes.len(), 512, "code generation collided");
    }
}
