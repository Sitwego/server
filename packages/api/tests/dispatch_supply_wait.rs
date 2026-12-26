//! A confirmed request with no driver online, through the real dispatch
//! worker (`common/dispatch.rs`).

mod common;
#[path = "common/dispatch.rs"]
mod dispatch;

use std::sync::Arc;
use std::time::Duration;

use api::APIContext;
use api::dispatch::state_machine::{AcceptOutcome, AcceptReply, DispatchEvent};
use api::promotions::eligibility::RideContext;
use api::queries::promotions::{
    PromotionQueries, ReservationOutcome, ReservationRequest,
};
use api::schemas::promotions::PromotionChannel;
use api::standby::alerts::AlertMode;
use common::{
    PromotionSpec, run, seed_promotion, seed_standby_area, seed_standby_driver,
    test_config, test_context,
};
use dispatch::{
    accept, boda_goes_online, offered, offers_sent, request_boda, respond,
    search_ends, searching, somewhere, text,
};
use tokio::sync::OnceCell;
use tokio::time::{Instant, sleep};

/// How long a driver takes to notice, open the app and go online. Longer than
/// the 2s dispatch waits before its first pass.
const DRIVER_ARRIVES_AFTER: Duration = Duration::from_secs(5);

/// The default wait, `DISPATCH_SUPPLY_WAIT_SECS`.
const PILOT_WAIT: Duration = Duration::from_secs(120);

async fn context() -> Arc<APIContext> {
    static SHARED: OnceCell<Arc<APIContext>> = OnceCell::const_new();
    SHARED
        .get_or_init(|| {
            // Standby's dry run is on throughout: it must change nothing that
            // the tests of dispatch itself look at.
            test_context(|c| {
                c.driver_standby_enabled = true;
                c.driver_standby_alerts = AlertMode::DryRun;
                c.driver_standby_second_batch_secs = 4;
            })
        })
        .await
        .clone()
}

/// The pilot. A rider requests a Boda, nobody is online, and a driver who
/// comes online while the rider is still waiting gets that same request.
#[test]
fn a_driver_who_comes_online_during_the_search_gets_that_request() {
    run(async {
        let ctx = context().await;
        let pickup = somewhere();
        let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;

        sleep(DRIVER_ARRIVES_AFTER).await;
        assert!(
            searching(&ctx, &ride_id),
            "the search ended before any driver could come online"
        );

        let driver = boda_goes_online(&ctx, pickup).await;
        assert!(offered(&ctx, &driver, Duration::from_secs(10)).await);
        assert_eq!(accept(&ctx, &ride_id, &driver).await, AcceptOutcome::Won);
        assert!(search_ends(&ctx, &ride_id, Duration::from_secs(5)).await);

        assert_eq!(
            text(
                &ctx,
                "SELECT request_status::text || ':' || driver_id AS v \
             FROM ride_requests WHERE id = $1",
                &ride_id
            )
            .await,
            Some(format!("Accepted:{driver}"))
        );
        assert_eq!(offers_sent(&ctx, &driver).await, 1);
    })
}

/// How the ride's booking attempt ended, as the funnel report sees it.
const ATTEMPT_END: &str = "SELECT end_state || ':' || COALESCE(end_detail, '') \
     AS v FROM ride_booking_attempts WHERE ride_id = $1";

#[test]
fn the_wait_is_off_by_default_and_capped() {
    let mut config = test_config();
    assert_eq!(config.dispatch_supply_wait(), Duration::ZERO);
    config.dispatch_supply_wait_enabled = true;
    assert_eq!(config.dispatch_supply_wait(), PILOT_WAIT);
    config.dispatch_supply_wait_secs = 3_600;
    assert_eq!(config.dispatch_supply_wait(), Duration::from_secs(240));
}

#[test]
fn without_the_wait_an_unserved_search_ends_at_once() {
    run(async {
        let ctx = context().await;
        let ride_id = request_boda(&ctx, somewhere(), Duration::ZERO).await;

        assert!(search_ends(&ctx, &ride_id, DRIVER_ARRIVES_AFTER).await);
        assert_eq!(
            text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
            Some("no_acceptance:no_drivers")
        );
    })
}

#[test]
fn the_wait_ends_when_nobody_comes_online() {
    run(async {
        let ctx = context().await;
        let wait = Duration::from_secs(9);
        let started = Instant::now();
        let ride_id = request_boda(&ctx, somewhere(), wait).await;

        assert!(search_ends(&ctx, &ride_id, Duration::from_secs(15)).await);
        let lasted = started.elapsed();
        assert!(lasted > Duration::from_secs(5), "gave up after {lasted:?}");
        assert!(lasted < wait + Duration::from_secs(2), "ran for {lasted:?}");
        assert_eq!(
            text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
            Some("no_acceptance:no_drivers")
        );
    })
}

/// The request stays `New`, which the promotion reaper never frees, so the
/// end of the search has to.
#[test]
fn a_request_nobody_takes_frees_its_promotion() {
    run(async {
        let ctx = context().await;
        let ride_id =
            request_boda(&ctx, somewhere(), Duration::from_secs(4)).await;
        let rider = ctx.dispatch_api_manager.rider_of(&ride_id).expect("rider");
        let promotion_id =
            seed_promotion(&ctx.db, PromotionSpec::default()).await;
        let held = ctx
            .db
            .reserve_promotion(ReservationRequest {
                promotion_id,
                rider_id: rider,
                ride_id: ride_id.clone(),
                ride: RideContext {
                    ride_type: "Bike".to_string(),
                    estimated_fare: 150,
                    channel: PromotionChannel::SitwegoApp,
                    geo_ok: true,
                },
                pickup: (-1.26, 36.59),
                phone_hash: None,
                device_id: None,
            })
            .await
            .expect("reserve");
        assert!(matches!(held, ReservationOutcome::Reserved(_)));

        assert!(search_ends(&ctx, &ride_id, Duration::from_secs(15)).await);
        let freed = "SELECT state::text || ':' || \
                     coalesce(release_reason::text, '') AS v \
                     FROM promotion_redemptions WHERE ride_id = $1";
        let until = Instant::now() + Duration::from_secs(5);
        let mut state = text(&ctx, freed, &ride_id).await;
        while state.as_deref() != Some("released:no_driver_found")
            && Instant::now() < until
        {
            sleep(Duration::from_millis(100)).await;
            state = text(&ctx, freed, &ride_id).await;
        }
        assert_eq!(state.as_deref(), Some("released:no_driver_found"));
    })
}

#[test]
fn a_cancel_ends_the_wait_and_nobody_is_offered_the_ride() {
    run(async {
        let ctx = context().await;
        let pickup = somewhere();
        let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
        sleep(DRIVER_ARRIVES_AFTER).await;

        ctx.dispatch_api_manager
            .send_driver_response(&ride_id, DispatchEvent::CancelRequest)
            .expect("the search is still running");
        assert!(search_ends(&ctx, &ride_id, Duration::from_secs(1)).await);

        let driver = boda_goes_online(&ctx, pickup).await;
        assert!(!offered(&ctx, &driver, Duration::from_secs(5)).await);
        assert_eq!(
            text(&ctx, ATTEMPT_END, &ride_id).await.as_deref(),
            Some("cancelled_before_acceptance:")
        );
    })
}

/// Waiting must not turn one decline into a string of them.
#[test]
fn a_driver_who_declined_is_not_asked_again_but_the_next_one_is() {
    run(async {
        let ctx = context().await;
        let pickup = somewhere();
        let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
        let first = boda_goes_online(&ctx, pickup).await;
        assert!(offered(&ctx, &first, Duration::from_secs(10)).await);
        respond(&ctx, &ride_id, &first, false, AcceptReply::channel().0);

        // Past the 5s cooldown, so only the memory of the decline holds it back.
        sleep(Duration::from_secs(12)).await;
        assert!(searching(&ctx, &ride_id));
        assert_eq!(offers_sent(&ctx, &first).await, 1);

        let second = boda_goes_online(&ctx, pickup).await;
        assert!(offered(&ctx, &second, Duration::from_secs(10)).await);
        assert_eq!(accept(&ctx, &ride_id, &second).await, AcceptOutcome::Won);
        assert_eq!(offers_sent(&ctx, &first).await, 1);
        assert_eq!(
            text(
                &ctx,
                "SELECT offers_received::text AS v FROM driver_stats \
             WHERE driver_id = $1",
                &first
            )
            .await
            .as_deref(),
            Some("1")
        );
    })
}

/// Two batches of Standby drivers are chosen while nobody is online, and one
/// of them coming online gets the request like anyone else.
#[test]
fn a_shortage_is_matched_to_standby_drivers_without_telling_them() {
    run(async {
        let ctx = context().await;
        let pickup = somewhere();
        let area = seed_standby_area(&ctx.db, pickup.lat.0, pickup.lon.0).await;
        for _ in 0..3 {
            seed_standby_driver(&ctx.db, &area, "Bike").await;
        }
        let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
        sleep(Duration::from_secs(12)).await;
        assert_eq!(
            text(
                &ctx,
                "SELECT string_agg(batch || ':' || outcome || ':' || eligible \
                     || ':' || (SELECT COUNT(*) FROM standby_alerts a \
                                WHERE a.check_id = c.id), ' ' ORDER BY batch) \
                     AS v \
                 FROM standby_checks c WHERE request_id = $1",
                &ride_id
            )
            .await
            .as_deref(),
            Some("1:alerted:3:2 2:alerted:1:1")
        );

        let driver = boda_goes_online(&ctx, pickup).await;
        assert!(offered(&ctx, &driver, Duration::from_secs(10)).await);
        assert_eq!(accept(&ctx, &ride_id, &driver).await, AcceptOutcome::Won);
    })
}

/// A request with a driver at hand is no business of Standby's.
#[test]
fn a_request_that_finds_a_driver_raises_no_shortage() {
    run(async {
        let ctx = context().await;
        let pickup = somewhere();
        let area = seed_standby_area(&ctx.db, pickup.lat.0, pickup.lon.0).await;
        seed_standby_driver(&ctx.db, &area, "Bike").await;
        let driver = boda_goes_online(&ctx, pickup).await;
        let ride_id = request_boda(&ctx, pickup, PILOT_WAIT).await;
        assert!(offered(&ctx, &driver, Duration::from_secs(10)).await);
        assert_eq!(accept(&ctx, &ride_id, &driver).await, AcceptOutcome::Won);
        assert!(search_ends(&ctx, &ride_id, Duration::from_secs(5)).await);
        assert_eq!(
            text(
                &ctx,
                "SELECT MIN(outcome) AS v FROM standby_checks \
                 WHERE request_id = $1",
                &ride_id
            )
            .await,
            None
        );
    })
}
