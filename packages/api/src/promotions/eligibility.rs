//! Eligibility evaluation: "may this rider use this promotion on this ride,
//! and if so for how much?"
//!
//! Pure. Every fact that needs a database lives in [`RiderFacts`] and is
//! gathered by the caller, so the same function backs BOTH the side-effect-free
//! validation endpoint and the reservation transaction. That is deliberate: if
//! validation and reservation implemented these rules separately they would
//! drift, and a rider would be quoted a discount the booking then refuses.
//!
//! Reservation calls this again under the promotion's row lock rather than
//! trusting an earlier validation result, which is what makes a pause take
//! effect immediately (D9).

use crate::db::schemas::promotions::{
    Model as Promotion, PromotionChannel, PromotionStatus,
};
use crate::promotions::rules::{Money, RejectionReason, compute_discount};

/// What the rider is trying to do. Fares are whole KES.
#[derive(Debug, Clone)]
pub struct RideContext {
    /// `VehicleCategory` as its string value, e.g. `"Swift"`.
    pub ride_type: String,
    pub estimated_fare: Money,
    pub channel: PromotionChannel,
    /// Whether the pickup point falls inside the campaign's service area.
    /// Always `true` for a campaign with no geo scope — computed by the caller
    /// because it needs PostGIS.
    pub geo_ok: bool,
}

/// Rider-specific facts that require database reads.
#[derive(Debug, Clone, Copy)]
pub struct RiderFacts {
    /// Redemptions of THIS promotion by this rider that still count against
    /// the per-rider cap (i.e. not released).
    pub active_redemptions: i64,
    /// Whether the rider has ever completed a ride. Only consulted when the
    /// campaign is `first_ride_only`.
    pub has_completed_ride: bool,
}

/// Evaluates `promo` against the request, returning the discount in whole KES
/// or the reason it cannot be used.
///
/// `now` is passed in rather than read from the clock so the decision is
/// reproducible in tests and identical across the two call sites in a single
/// request.
pub fn evaluate(
    promo: &Promotion,
    ride: &RideContext,
    rider: &RiderFacts,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<Money, RejectionReason> {
    // Status first: a paused or exhausted campaign is rejected regardless of
    // how eligible the rider otherwise is.
    match promo.status {
        PromotionStatus::Active => {}
        PromotionStatus::Exhausted => return Err(RejectionReason::Exhausted),
        PromotionStatus::Expired => return Err(RejectionReason::Expired),
        PromotionStatus::Draft | PromotionStatus::Paused => {
            return Err(RejectionReason::NotActive);
        }
    }

    if now < promo.valid_from {
        return Err(RejectionReason::NotStarted);
    }
    if now >= promo.valid_until {
        return Err(RejectionReason::Expired);
    }

    // v1 scopes promotions to first-party bookings; cross-network settlement
    // policy is unresolved, so a Beckn-originated ride is refused explicitly
    // rather than falling through some other check by accident.
    let channel_ok =
        promo.channel == PromotionChannel::Any || promo.channel == ride.channel;
    if !channel_ok {
        return Err(RejectionReason::ChannelIneligible);
    }

    // Empty ride_types means "all categories".
    if !promo.ride_types.is_empty()
        && !promo.ride_types.iter().any(|t| t == &ride.ride_type)
    {
        return Err(RejectionReason::RideTypeIneligible);
    }

    if ride.estimated_fare < promo.min_fare {
        return Err(RejectionReason::BelowMinFare);
    }

    if !ride.geo_ok {
        return Err(RejectionReason::OutsideServiceArea);
    }

    if rider.active_redemptions >= i64::from(promo.max_per_rider) {
        return Err(RejectionReason::RiderLimitReached);
    }

    if promo.first_ride_only && rider.has_completed_ride {
        return Err(RejectionReason::NotFirstRide);
    }

    let discount = compute_discount(&promo.rules(), ride.estimated_fare);

    // Capacity is checked LAST, against the discount this specific ride would
    // consume: a campaign with KES 40 of budget left is exhausted for a KES 50
    // discount but still usable for a KES 30 one.
    if !promo.has_capacity_for(discount) {
        // Distinguish "no redemptions left" from "no money left" — they lead
        // to different operator actions (raise the cap vs top up the budget).
        let count_full = promo
            .max_total_redemptions
            .is_some_and(|cap| promo.redemption_count >= cap);
        return Err(if count_full {
            RejectionReason::Exhausted
        } else {
            RejectionReason::BudgetExhausted
        });
    }

    Ok(discount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schemas::promotions::PromotionDiscountType;

    fn now() -> chrono::DateTime<chrono::FixedOffset> {
        chrono::DateTime::parse_from_rfc3339("2026-07-26T12:00:00Z").unwrap()
    }

    fn promo() -> Promotion {
        Promotion {
            id: "01PROMO".to_string(),
            code: "SWG-TEST".to_string(),
            name: "test".to_string(),
            description: None,
            discount_type: PromotionDiscountType::FixedAmount,
            value: 50,
            max_discount: None,
            min_fare: 0,
            ride_types: vec![],
            valid_from: now() - chrono::Duration::days(1),
            valid_until: now() + chrono::Duration::days(1),
            max_total_redemptions: None,
            max_per_rider: 1,
            first_ride_only: false,
            budget_cap: None,
            budget_spent: 0,
            redemption_count: 0,
            geo_scope_polygon: None,
            status: PromotionStatus::Active,
            auto_apply: false,
            stackable: false,
            channel: PromotionChannel::SitwegoApp,
            created_by: "admin".to_string(),
            created_at: now(),
            updated_at: now(),
        }
    }

    fn ride() -> RideContext {
        RideContext {
            ride_type: "Swift".to_string(),
            estimated_fare: 400,
            channel: PromotionChannel::SitwegoApp,
            geo_ok: true,
        }
    }

    fn fresh_rider() -> RiderFacts {
        RiderFacts {
            active_redemptions: 0,
            has_completed_ride: false,
        }
    }

    #[test]
    fn happy_path_returns_the_discount() {
        assert_eq!(evaluate(&promo(), &ride(), &fresh_rider(), now()), Ok(50));
    }

    #[test]
    fn paused_campaigns_are_rejected_immediately() {
        // D9: a pause between validation and booking must bite.
        let mut p = promo();
        p.status = PromotionStatus::Paused;
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::NotActive)
        );
    }

    #[test]
    fn window_boundaries_are_half_open() {
        let mut p = promo();
        // Starts exactly now: usable.
        p.valid_from = now();
        assert!(evaluate(&p, &ride(), &fresh_rider(), now()).is_ok());
        // Ends exactly now: not usable.
        p.valid_until = now();
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::Expired)
        );
    }

    #[test]
    fn beckn_rides_are_refused_on_app_scoped_campaigns() {
        let mut r = ride();
        r.channel = PromotionChannel::BecknBap;
        assert_eq!(
            evaluate(&promo(), &r, &fresh_rider(), now()),
            Err(RejectionReason::ChannelIneligible)
        );

        // A campaign explicitly scoped to `any` accepts it.
        let mut p = promo();
        p.channel = PromotionChannel::Any;
        assert!(evaluate(&p, &r, &fresh_rider(), now()).is_ok());
    }

    #[test]
    fn ride_type_restriction_matches_by_category() {
        let mut p = promo();
        p.ride_types = vec!["Bike".to_string(), "Auto".to_string()];
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::RideTypeIneligible)
        );

        let mut r = ride();
        r.ride_type = "Auto".to_string();
        assert!(evaluate(&p, &r, &fresh_rider(), now()).is_ok());
    }

    #[test]
    fn min_fare_is_inclusive() {
        let mut p = promo();
        p.min_fare = 400;
        assert!(evaluate(&p, &ride(), &fresh_rider(), now()).is_ok());
        p.min_fare = 401;
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::BelowMinFare)
        );
    }

    #[test]
    fn outside_the_service_area_is_rejected() {
        let mut r = ride();
        r.geo_ok = false;
        assert_eq!(
            evaluate(&promo(), &r, &fresh_rider(), now()),
            Err(RejectionReason::OutsideServiceArea)
        );
    }

    #[test]
    fn per_rider_cap_is_enforced() {
        let rider = RiderFacts {
            active_redemptions: 1,
            has_completed_ride: false,
        };
        assert_eq!(
            evaluate(&promo(), &ride(), &rider, now()),
            Err(RejectionReason::RiderLimitReached)
        );

        // Raising the cap lets the same rider through.
        let mut p = promo();
        p.max_per_rider = 2;
        assert!(evaluate(&p, &ride(), &rider, now()).is_ok());
    }

    #[test]
    fn first_ride_only_rejects_a_returning_rider() {
        let mut p = promo();
        p.first_ride_only = true;
        let returning = RiderFacts {
            active_redemptions: 0,
            has_completed_ride: true,
        };
        assert_eq!(
            evaluate(&p, &ride(), &returning, now()),
            Err(RejectionReason::NotFirstRide)
        );
        assert!(evaluate(&p, &ride(), &fresh_rider(), now()).is_ok());
    }

    #[test]
    fn budget_and_redemption_exhaustion_are_reported_separately() {
        // Budget: 30 left, this ride wants 50 off.
        let mut p = promo();
        p.budget_cap = Some(1_000);
        p.budget_spent = 970;
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::BudgetExhausted)
        );

        // Redemption count: all used.
        let mut p = promo();
        p.max_total_redemptions = Some(5);
        p.redemption_count = 5;
        assert_eq!(
            evaluate(&p, &ride(), &fresh_rider(), now()),
            Err(RejectionReason::Exhausted)
        );
    }

    #[test]
    fn a_smaller_discount_still_fits_a_nearly_spent_budget() {
        // 30 KES of budget left; a 10% cap-20 promotion on a 200 fare wants 20.
        let mut p = promo();
        p.discount_type = PromotionDiscountType::Percentage;
        p.value = 1_000;
        p.max_discount = Some(20);
        p.budget_cap = Some(1_000);
        p.budget_spent = 970;

        let mut r = ride();
        r.estimated_fare = 200;
        assert_eq!(evaluate(&p, &r, &fresh_rider(), now()), Ok(20));
    }
}
