//! Which vehicle categories a driver may claim.
//!
//! The app names its categories in the `vc` header on every location update,
//! and dispatch matches riders on them. Until this check, nothing compared
//! that header with the categories an admin assigned to the driver's vehicle,
//! so a boda rider could go online as `Taxi` and take — and price — taxi work.

use tracing::{error, warn};

use crate::{
    APIContext,
    queries::drivers::DriverQueries,
    types::{DriverId, VehicleCategory},
};

/// Location updates arrive every few seconds; an admin's change to the
/// assignment may take this long to bite.
const ASSIGNED_CACHE_SECS: i64 = 300;

fn assigned_key(driver_id: &str) -> String {
    format!("driver::assigned_categories::{driver_id}")
}

/// The categories assigned to the driver's vehicle, cached in Redis.
///
/// Empty when nothing is assigned — and, deliberately, when the lookup fails:
/// both fall back to trusting the header (see [`permit`]) rather than
/// pulling working drivers out of dispatch over an infrastructure blip.
pub async fn assigned_categories(
    ctx: &APIContext,
    driver_id: &str,
) -> Vec<VehicleCategory> {
    let key = assigned_key(driver_id);
    if let Ok(Some(cached)) =
        ctx.redis.get_key::<Vec<VehicleCategory>>(&key).await
    {
        return cached;
    }
    match ctx.db.get_driver_categories(&DriverId(driver_id.to_owned())).await {
        Ok(rows) => {
            let assigned: Vec<VehicleCategory> =
                rows.into_iter().map(|r| r.category).collect();
            if let Err(err) = ctx
                .redis
                .set_key(&key, assigned.clone(), ASSIGNED_CACHE_SECS)
                .await
            {
                warn!(tag = "assigned_categories_cache_failed", "{err:?}");
            }
            assigned
        }
        Err(err) => {
            error!(
                tag = "assigned_categories_lookup_failed",
                driver_id, "Trusting the client's categories for now: {err:?}"
            );
            Vec::new()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permit {
    /// Every claimed category is assigned.
    Allowed,
    /// Some claims were dropped, or — none being assigned — replaced by the
    /// assignment.
    Corrected,
    /// The driver has no assignment to check against.
    Unassigned,
}

/// The categories a driver may be matched under: the claimed ones that are
/// assigned, in the order claimed (the first is the one dispatch uses). A
/// claim naming nothing assigned is replaced by the assignment rather than
/// refused, so a stale app keeps its driver in dispatch, just under the
/// right category.
pub fn permit(
    claimed: Vec<VehicleCategory>,
    assigned: &[VehicleCategory],
) -> (Vec<VehicleCategory>, Permit) {
    if assigned.is_empty() {
        return (claimed, Permit::Unassigned);
    }
    let before = claimed.len();
    let kept: Vec<VehicleCategory> =
        claimed.into_iter().filter(|c| assigned.contains(c)).collect();
    if kept.is_empty() {
        (assigned.to_vec(), Permit::Corrected)
    } else if kept.len() == before {
        (kept, Permit::Allowed)
    } else {
        (kept, Permit::Corrected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn cats(names: &[&str]) -> Vec<VehicleCategory> {
        names.iter().map(|n| VehicleCategory::from_str(n).unwrap()).collect()
    }

    fn two_distinct() -> (VehicleCategory, VehicleCategory) {
        use sea_orm::Iterable;
        let mut all = VehicleCategory::iter();
        (all.next().unwrap(), all.next().unwrap())
    }

    #[test]
    fn assigned_claims_pass_through_in_order() {
        let (a, b) = two_distinct();
        let (got, permit_) = permit(vec![b, a], &[a, b]);
        assert_eq!(got, vec![b, a]);
        assert_eq!(permit_, Permit::Allowed);
    }

    /// The attack: claiming a category the vehicle was never assigned.
    #[test]
    fn an_unassigned_claim_is_dropped() {
        let (a, b) = two_distinct();
        let (got, permit_) = permit(vec![b, a], &[a]);
        assert_eq!(got, vec![a]);
        assert_eq!(permit_, Permit::Corrected);
    }

    #[test]
    fn claiming_only_unassigned_categories_falls_back_to_the_assignment() {
        let (a, b) = two_distinct();
        let (got, permit_) = permit(vec![b], &[a]);
        assert_eq!(got, vec![a]);
        assert_eq!(permit_, Permit::Corrected);
    }

    #[test]
    fn a_driver_with_no_assignment_keeps_todays_behaviour() {
        let (a, _) = two_distinct();
        let (got, permit_) = permit(vec![a], &[]);
        assert_eq!(got, vec![a]);
        assert_eq!(permit_, Permit::Unassigned);
    }

    #[test]
    fn category_names_round_trip() {
        let (a, _) = two_distinct();
        assert_eq!(cats(&[&a.to_string()]), vec![a]);
    }
}
