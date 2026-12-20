//! Ride funnel: how many deliberate searches lead to a booking request, a
//! driver's acceptance and a completed ride.
//!
//! **Search.** The rider app makes a `search_id` once, when the rider confirms
//! a pickup and destination ("Confirm Location", or "Book again" on a past
//! ride), and sends it on every `/ride-fair-estimation` call for that search.
//! The server's own `search_req_id` can't be used for this: it is minted per
//! estimate call, so the app's retries and any re-render of the estimate
//! screen each get a new one. One estimate call prices every category (Cab,
//! Tuk Tuk, Boda) at once, so switching categories never calls again. The
//! first call for an id counts the search (server clock); repeats only bump
//! `calls`. See `RideFunnelQueries::record_search`.
//!
//! **Requested.** `/send-ride-request` records a booking attempt once the
//! request is registered (a resend while it runs is refused with 409 and
//! records nothing), linked to the search when the app sends its id and the
//! search is the rider's own. Older builds send no id and the booking goes
//! ahead unlinked.
//!
//! **Accepted / completed / cancelled.** Written inside the transactions
//! that make those changes (`queries::ride`), so a milestone can't exist
//! without the change or the other way round. Dispatch ending without a
//! driver is recorded when the state machine returns.
//!
//! Every write here is best effort: a funnel failure is logged and never
//! fails a search or a booking. The milestone writes inside the ride
//! transactions are the exception, by design, since they must commit with
//! the change.

pub mod report;

use std::sync::Arc;

use redis_store::r_types::GeoPoint;

use crate::APIContext;
use crate::dispatch::state_machine::DispatchResult;
use crate::queries::ride::SEARCH_CANCEL_REASON;
use crate::queries::ride_funnel::{RideFunnelQueries, SearchRecorded};

/// What a search showed the rider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchOutcome {
    /// At least one category was priced.
    OptionsReturned,
    /// The estimate worked but no vehicles were nearby.
    NoAvailability,
    /// The estimate call failed.
    Error,
}

impl SearchOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OptionsReturned => "options_returned",
            Self::NoAvailability => "no_availability",
            Self::Error => "error",
        }
    }

    pub fn of_estimates(options: usize) -> Self {
        if options == 0 {
            Self::NoAvailability
        } else {
            Self::OptionsReturned
        }
    }
}

/// How a booking attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptEnd {
    Completed,
    /// Dispatch gave up without a driver accepting.
    NoAcceptance,
    CancelledBeforeAcceptance,
    CancelledAfterAcceptance,
}

impl AttemptEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NoAcceptance => "no_acceptance",
            Self::CancelledBeforeAcceptance => "cancelled_before_acceptance",
            Self::CancelledAfterAcceptance => "cancelled_after_acceptance",
        }
    }

    /// Ends that only an accepted attempt can reach.
    pub fn needs_acceptance(self) -> bool {
        matches!(self, Self::Completed | Self::CancelledAfterAcceptance)
    }
}

/// A search id the app may send: 16 to 64 of `[A-Za-z0-9-]` (a UUID or a
/// ULID fits). Mirrors the `ride_searches.id` CHECK, so a bad id is dropped
/// here instead of failing the insert.
pub fn valid_search_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_point(p: &GeoPoint) -> bool {
    let (lat, lon) = (p.lat.0, p.lon.0);
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

/// The search id to count for an estimate call, or `None` when it must not
/// count: no id (older builds), a malformed id, or a pickup or destination
/// that isn't a real point.
pub fn countable_search<'a>(
    search_id: Option<&'a str>,
    from: &GeoPoint,
    to: &GeoPoint,
) -> Option<&'a str> {
    let id = search_id?;
    if !valid_search_id(id) {
        tracing::warn!(
            tag = "ride_funnel",
            search_id = %id,
            "Malformed search id; search not counted"
        );
        return None;
    }
    (valid_point(from) && valid_point(to)).then_some(id)
}

/// Count the search behind an estimate call. Returns the id when the search
/// is this rider's, so the outcome can be recorded against it.
pub async fn begin_search(
    ctx: &Arc<APIContext>,
    rider_id: &str,
    search_id: &str,
) -> Option<String> {
    match ctx.db.record_search(search_id, rider_id).await {
        Ok(SearchRecorded::New | SearchRecorded::Repeat) => {
            Some(search_id.to_owned())
        }
        Ok(SearchRecorded::NotOwned) => {
            tracing::warn!(
                tag = "ride_funnel",
                rider_id = %rider_id,
                search_id = %search_id,
                "Search id belongs to another rider; not counted"
            );
            None
        }
        Err(err) => {
            tracing::error!(
                tag = "ride_funnel",
                rider_id = %rider_id,
                search_id = %search_id,
                error = %err,
                "Failed to record search"
            );
            None
        }
    }
}

/// The area a pickup is in: its coordinates rounded to two decimals, about a
/// kilometre. Enough to see where riders find no vehicles without keeping
/// where anyone was standing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickupArea {
    pub lat: f64,
    pub lon: f64,
}

impl PickupArea {
    pub fn of(p: &GeoPoint) -> Self {
        let round = |deg: f64| (deg * 100.0).round() / 100.0;
        Self {
            lat: round(p.lat.0),
            lon: round(p.lon.0),
        }
    }
}

/// Record what a search showed the rider, and where the pickup was when it
/// showed no vehicles.
pub async fn finish_search(
    ctx: &Arc<APIContext>,
    rider_id: &str,
    search_id: &str,
    outcome: SearchOutcome,
    options_count: Option<usize>,
    pickup: &GeoPoint,
) {
    let unserved_area = (outcome == SearchOutcome::NoAvailability)
        .then(|| PickupArea::of(pickup));
    let count = options_count.map(|n| i32::try_from(n).unwrap_or(i32::MAX));
    if let Err(err) = ctx
        .db
        .finish_search(search_id, rider_id, outcome, count, unserved_area)
        .await
    {
        tracing::error!(
            tag = "ride_funnel",
            search_id = %search_id,
            outcome = outcome.as_str(),
            error = %err,
            "Failed to record search outcome"
        );
    }
}

/// Record a booking attempt for a registered request. Returns its id so a
/// request whose dispatch never starts can be discarded.
pub async fn record_booking(
    ctx: &Arc<APIContext>,
    ride_id: &str,
    rider_id: &str,
    search_id: Option<&str>,
    vehicle_category: Option<&str>,
) -> Option<i64> {
    let search_id = search_id.filter(|id| {
        let ok = valid_search_id(id);
        if !ok {
            tracing::warn!(
                tag = "ride_funnel",
                ride_id = %ride_id,
                search_id = %id,
                "Malformed search id on booking; booking left unlinked"
            );
        }
        ok
    });
    match ctx
        .db
        .record_booking_attempt(ride_id, rider_id, search_id, vehicle_category)
        .await
    {
        Ok(attempt) => {
            if search_id.is_some() && attempt.search_id.is_none() {
                tracing::warn!(
                    tag = "ride_funnel",
                    ride_id = %ride_id,
                    rider_id = %rider_id,
                    search_id = ?search_id,
                    "Search id unknown or not this rider's; booking left unlinked"
                );
            }
            Some(attempt.id)
        }
        Err(err) => {
            tracing::error!(
                tag = "ride_funnel",
                ride_id = %ride_id,
                error = %err,
                "Failed to record booking attempt"
            );
            None
        }
    }
}

pub async fn discard_booking(ctx: &Arc<APIContext>, attempt_id: Option<i64>) {
    let Some(id) = attempt_id else { return };
    if let Err(err) = ctx.db.discard_booking_attempt(id).await {
        tracing::error!(
            tag = "ride_funnel",
            attempt_id = id,
            error = %err,
            "Failed to discard booking attempt"
        );
    }
}

/// How a dispatch result ends the current attempt, if it does. An accept
/// is recorded in its own transaction, so `Success` ends nothing here.
pub fn dispatch_end(
    result: &DispatchResult,
) -> Option<(AttemptEnd, Option<&'static str>)> {
    Some(match result {
        DispatchResult::Success { .. } => return None,
        DispatchResult::NoDriversAvailable => {
            (AttemptEnd::NoAcceptance, Some("no_drivers"))
        }
        DispatchResult::MaxAttemptsReached => {
            (AttemptEnd::NoAcceptance, Some("max_attempts"))
        }
        DispatchResult::DeadlineExceeded => {
            (AttemptEnd::NoAcceptance, Some("deadline"))
        }
        DispatchResult::ChannelClosed => {
            (AttemptEnd::NoAcceptance, Some("channel_closed"))
        }
        // Whoever cancelled has already recorded it with their role; this
        // only fills in when no route did.
        DispatchResult::CanceledRequest => {
            (AttemptEnd::CancelledBeforeAcceptance, None)
        }
    })
}

pub async fn record_dispatch_end(
    ctx: &APIContext,
    ride_id: &str,
    result: &DispatchResult,
) {
    let Some((end, detail)) = dispatch_end(result) else {
        return;
    };
    if let Err(err) =
        ctx.db.end_attempt_unaccepted(ride_id, end, detail, None).await
    {
        tracing::error!(
            tag = "ride_funnel",
            ride_id = %ride_id,
            end = end.as_str(),
            error = %err,
            "Failed to record dispatch end"
        );
    }
}

/// The rider gave up the search before any driver accepted.
pub async fn record_search_cancelled(ctx: &Arc<APIContext>, ride_id: &str) {
    if let Err(err) = ctx
        .db
        .end_attempt_unaccepted(
            ride_id,
            AttemptEnd::CancelledBeforeAcceptance,
            Some(SEARCH_CANCEL_REASON),
            Some("customer"),
        )
        .await
    {
        tracing::error!(
            tag = "ride_funnel",
            ride_id = %ride_id,
            error = %err,
            "Failed to record search cancel"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis_store::r_types::{Latitude, Longitude};

    fn point(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint {
            lat: Latitude(lat),
            lon: Longitude(lon),
        }
    }

    #[test]
    fn uuids_and_ulids_are_valid_search_ids() {
        assert!(valid_search_id("0190f3a2-7b1c-7cde-8f00-112233445566"));
        assert!(valid_search_id("01JD3X5Q8ZB7W2M4N6P8R0T2V4"));
        assert!(!valid_search_id("short"));
        assert!(!valid_search_id(&"a".repeat(65)));
        assert!(!valid_search_id("0190f3a2 7b1c 7cde 8f00 112233445566"));
        assert!(!valid_search_id("0190f3a2-7b1c-7cde-8f00-11223344556'"));
    }

    #[test]
    fn a_search_counts_only_with_an_id_and_real_points() {
        let nairobi = point(-1.286, 36.817);
        let id = "0190f3a2-7b1c-7cde-8f00-112233445566";
        assert_eq!(countable_search(Some(id), &nairobi, &nairobi), Some(id));
        assert_eq!(countable_search(None, &nairobi, &nairobi), None);
        assert_eq!(countable_search(Some("bad"), &nairobi, &nairobi), None);
        assert_eq!(
            countable_search(Some(id), &point(f64::NAN, 0.0), &nairobi),
            None
        );
        assert_eq!(
            countable_search(Some(id), &nairobi, &point(0.0, 181.0)),
            None
        );
    }

    #[test]
    fn a_pickup_area_hides_the_exact_spot() {
        let area = PickupArea::of(&point(-1.28637, 36.81722));
        assert_eq!(
            area,
            PickupArea {
                lat: -1.29,
                lon: 36.82
            }
        );
        assert_eq!(area, PickupArea::of(&point(-1.2941, 36.8151)));
    }

    #[test]
    fn no_priced_category_means_no_availability() {
        assert_eq!(
            SearchOutcome::of_estimates(0),
            SearchOutcome::NoAvailability
        );
        assert_eq!(
            SearchOutcome::of_estimates(3),
            SearchOutcome::OptionsReturned
        );
    }

    #[test]
    fn only_a_failed_dispatch_or_cancel_ends_an_attempt() {
        let success = DispatchResult::Success {
            driver_id: "d".into(),
            distance_km: 1.0,
        };
        assert_eq!(dispatch_end(&success), None);
        assert_eq!(
            dispatch_end(&DispatchResult::NoDriversAvailable),
            Some((AttemptEnd::NoAcceptance, Some("no_drivers")))
        );
        assert_eq!(
            dispatch_end(&DispatchResult::CanceledRequest),
            Some((AttemptEnd::CancelledBeforeAcceptance, None))
        );
        for result in [
            DispatchResult::NoDriversAvailable,
            DispatchResult::MaxAttemptsReached,
            DispatchResult::DeadlineExceeded,
            DispatchResult::ChannelClosed,
            DispatchResult::CanceledRequest,
        ] {
            let (end, _) = dispatch_end(&result).unwrap();
            assert!(!end.needs_acceptance(), "{result:?}");
        }
    }
}
