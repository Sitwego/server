pub mod admin;
pub mod beckn_internal;
pub mod bs_plans;
pub mod captain;
pub mod customer;
pub mod docs;
pub mod driver;
pub mod driver_safety;
pub mod driver_standby;
pub mod nearby_drivers;
pub mod online_time;
pub mod payouts;
pub mod preferences;
pub mod profile;
pub mod promotions;
pub mod provider;
pub mod rating;
pub mod referral;
pub mod ride_fare;
pub mod ride_request;
pub mod rides;
pub mod safety;
pub mod trip_share;
pub mod two_factor;
pub mod wallet;

use std::sync::Arc;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    handler::Handler,
    middleware as axum_mw,
    routing::{delete, get, post, put},
};
use nearby_drivers::get_nearby_drivers;
use profile::{create_profile, update_device_info, update_personal_details};
use provider::create_driver;
use redis_store::rate_limit::Policy;
use rides::{
    accept_ride_request, cancel_ride, create_ride, end_ride,
    ride_fair_estimation, send_ride_request, update_location_coordinates,
};

use crate::{
    APIContext,
    api::driver::payment,
    middleware::rate_limit::{RateLimitState, rate_limit},
};

pub fn handlers(ctx: Arc<APIContext>) -> Router {
    // Parse the trusted-proxy list once; reuse across every rate-limit state.
    let proxies = ctx.config.parsed_trusted_proxies();

    // Pre-build the rate-limit states once so the same `Arc<APIContext>` and
    // `Policy` are reused across requests rather than reconstructed per call.
    let rl_user = RateLimitState::new(ctx.clone(), Policy::user_default())
        .with_trusted_proxies(proxies.clone());
    let rl_expensive = RateLimitState::new(ctx.clone(), Policy::expensive())
        .with_trusted_proxies(proxies.clone());
    let rl_high_freq =
        RateLimitState::new(ctx.clone(), Policy::high_frequency())
            .with_trusted_proxies(proxies);

    // Wrap each state in an axum middleware layer once so the per-route
    // `.layer()` calls below stay short.
    let user_layer = axum_mw::from_fn_with_state(rl_user.clone(), rate_limit);
    let expensive_layer =
        axum_mw::from_fn_with_state(rl_expensive.clone(), rate_limit);
    let high_freq_layer =
        axum_mw::from_fn_with_state(rl_high_freq.clone(), rate_limit);
    // Promotion code validation gets its own tight limiter — see
    // Policy::promo_validation for why it is stricter than `expensive`.
    let promo_layer = axum_mw::from_fn_with_state(
        RateLimitState::new(ctx.clone(), Policy::promo_validation())
            .with_trusted_proxies(ctx.config.parsed_trusted_proxies()),
        rate_limit,
    );

    Router::new()
        .route(
            "/create-driver",
            post(create_driver).layer(user_layer.clone()),
        )
        .route(
            "/logout-driver",
            put(captain::logout_driver).layer(user_layer.clone()),
        )
        .route(
            "/update-location-coordinates",
            post(update_location_coordinates).layer(high_freq_layer.clone()),
        )
        .route(
            "/go-online",
            post(driver::go_online).layer(user_layer.clone()),
        )
        .route(
            "/go-offline",
            post(driver::go_offline).layer(user_layer.clone()),
        )
        .route(
            "/create-ride/{is_ride_on_free_trial}",
            post(create_ride).layer(user_layer.clone()),
        )
        // .route("/get-ride-details", get(get_ride_details))
        // .route("/get-driver-details", get(get_driver_details))
        .route(
            "/end-ride/{ride_id}/end",
            delete(end_ride).layer(user_layer.clone()),
        )
        .route(
            "/search-for-nearby-drivers/{region}",
            get(get_nearby_drivers).layer(expensive_layer.clone()),
        )
        .route(
            "/ride-fair-estimation",
            post(ride_fair_estimation).layer(expensive_layer.clone()),
        )
        .route(
            "/send-ride-request",
            post(send_ride_request).layer(user_layer.clone()),
        )
        .route(
            "/api/cancel-ride/{ride_id}",
            post(cancel_ride).layer(user_layer.clone()),
        )
        .route(
            "/api/rider-cancel-ride-request/{ride_id}",
            post(rides::rider_cancel_ride_request).layer(user_layer.clone()),
        )
        // Two OSRM routes per call — rate-limit like the fare estimation.
        .route(
            "/api/ride/{ride_id}/add-stop",
            post(rides::add_ride_stop).layer(expensive_layer.clone()),
        )
        .route(
            "/accept-ride-request/{ride_id}/{vc}/accept",
            post(accept_ride_request).layer(user_layer.clone()),
        )
        .route(
            "/get-accepted-ride-by-driver/{ride_id}/{driver_id}/ride-details",
            get(rides::get_accepted_ride_by_driver).layer(user_layer.clone()),
        )
        .route(
            "/driver/arrived-at-pickup-location",
            post(rides::driver_arrived_at_pickup_location)
                .layer(user_layer.clone()),
        )
        .route(
            "/create-subscriptions-plan/{plan_id}",
            post(bs_plans::create_bs_plan).layer(user_layer.clone()),
        )
        .route(
            "/get-bs-subscription",
            get(bs_plans::get_bs_subscription).layer(user_layer.clone()),
        )
        .route(
            "/rate-driver/{driver_id}/{ride_id}",
            post(rating::rate_driver).layer(user_layer.clone()),
        )
        .route(
            "/rate-rider/{ride_id}",
            post(rating::rate_rider).layer(user_layer.clone()),
        )
        // Driver documents routes — large body uploads, treat as expensive.
        // DefaultBodyLimit must remain on the route definition (route-level
        // request extension), so it stacks with the rate-limit layer.
        .route(
            "/driver/upload-documents",
            post(docs::handle_docs_upload)
                .options(options)
                .layer(DefaultBodyLimit::max(10 * 1024 * 1024))
                .layer(expensive_layer.clone()),
        )
        .route(
            "/get-driver-documents/{path_id}",
            get(docs::get_driver_document).layer(user_layer.clone()),
        )
        // Driver-facing document state. Until these existed the app had no way
        // to show a driver that a document had been rejected, or why.
        .route(
            "/driver/documents",
            get(docs::get_driver_documents).layer(user_layer.clone()),
        )
        .route(
            "/driver/documents/{document_type}/history",
            get(docs::get_driver_document_history).layer(user_layer.clone()),
        )
        // Thumbnails for the documents screen. Placed after the history route
        // so the literal `image` segment cannot be swallowed by
        // `{document_type}`.
        .route(
            "/driver/documents/{kind}/{doc_id}/image",
            get(docs::get_driver_document_image).layer(user_layer.clone()),
        )
        .route(
            "/save-driver-identity-documents/{id_type}",
            post(docs::save_driver_identity_documents)
                .layer(expensive_layer.clone()),
        )
        .route(
            "/save-driver-documents/{document_type}",
            post(docs::save_driver_documents).layer(expensive_layer.clone()),
        )
        .route(
            "/save-vehicle-info/v-details",
            post(docs::save_vehicle_info).layer(user_layer.clone()),
        )
        .route(
            "/set-driver-photo",
            post(captain::set_driver_photo).layer(expensive_layer.clone()),
        )
        .route(
            "/get-driver-simple-profile",
            get(captain::get_driver_simple_profile).layer(user_layer.clone()),
        )
        .route(
            "/driver/subscription-status",
            get(captain::get_driver_subscription_status)
                .layer(user_layer.clone()),
        )
        .route(
            "/set-driver-has-completed-onboarding",
            post(captain::set_driver_has_completed_onboarding)
                .layer(user_layer.clone()),
        )
        .route(
            "/driver/categories",
            get(captain::get_driver_categories)
                .put(captain::set_driver_categories)
                .layer(user_layer.clone()),
        )
        // .route("/track-driver-on-ride-location/:ride_id", get(track_driver_on_ride_location))
        // Payment endpoints — touch external M-Pesa; treat as expensive to
        // bound both our outbound load AND user-side abuse of expensive paths.
        .route(
            "/payment/charge-phone-number/{sub_id}",
            post(payment::charge_phone_number).layer(expensive_layer.clone()),
        )
        .route(
            "/payment/confirm-payment/{chekout_req_id}",
            get(payment::confirm_payment).layer(user_layer.clone()),
        )
        .route(
            "/confirm-collected-cash/{ride_id}/{is_discounted}/{discount}",
            post(driver::confirm_collected_cash).layer(user_layer.clone()),
        )
        .route(
            "/api/get-driver-daily-earnings/{date}",
            get(driver::get_driver_daily_earnings).layer(user_layer.clone()),
        )
        .route(
            "/api/get-driver-weekly-earnings-report/{date}",
            get(driver::get_driver_weekly_earnings).layer(user_layer.clone()),
        )
        .route(
            "/api/get-driver-vehicle-categories",
            get(captain::get_driver_vehicle_and_categories)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/driver/{driver_id}/preferences",
            get(preferences::get_preferences)
                .put(preferences::update_preferences)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/profile/bio",
            axum::routing::put(preferences::save_bio).layer(user_layer.clone()),
        )
        .route(
            "/api/profile/personal-details",
            axum::routing::put(update_personal_details)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/profile/device-info",
            axum::routing::put(update_device_info).layer(user_layer.clone()),
        )
        .route(
            "/api/v1/driver/{driver_id}/rating-summary",
            get(rating::get_rating_summary).layer(user_layer.clone()),
        )
        .route(
            "/driver/performance",
            get(rating::get_driver_performance).layer(user_layer.clone()),
        )
        .route(
            "/driver/reviews",
            get(rating::get_driver_reviews).layer(user_layer.clone()),
        )
        .route(
            "/api/customer/profile",
            get(customer::get_customer_profile)
                .patch(customer::patch_customer_profile)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/customer/profile/address",
            axum::routing::put(customer::upsert_customer_address)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/customer/ride-history",
            get(customer::get_ride_history).layer(user_layer.clone()),
        )
        .route(
            "/api/customer/rides/{ride_id}",
            get(customer::get_ride_detail).layer(user_layer.clone()),
        )
        .route(
            "/api/customer/link-google",
            axum::routing::put(customer::link_google).layer(user_layer.clone()),
        )
        // The caller's current ride, for apps that lost track of it.
        .route(
            "/api/rides/active",
            get(rides::get_active_ride).layer(user_layer.clone()),
        )
        // How a ride stands or ended, for an app that missed events.
        .route(
            "/api/rides/{ride_id}/status",
            get(rides::get_ride_status).layer(user_layer.clone()),
        )
        .route(
            "/api/rides/display",
            get(crate::ride_display::http::get_display)
                .layer(user_layer.clone()),
        )
        .route(
            "/api/rides/{ride_id}/fare",
            get(ride_fare::get_current_fare).layer(user_layer.clone()),
        )
        // What the driver collects vs what they earn. Driver-only — the rider
        // reads their own fare from the routes above.
        .route(
            "/api/rides/{ride_id}/driver-fare-breakdown",
            get(rides::get_driver_fare_breakdown).layer(user_layer.clone()),
        )
        // What the rider owes and the discount behind it. Rider-only, and the
        // same underlying split as the driver route above so the two apps
        // cannot quote different numbers for one ride.
        .route(
            "/api/rides/{ride_id}/rider-fare-breakdown",
            get(rides::get_rider_fare_breakdown).layer(user_layer.clone()),
        )
        .route(
            "/api/rides/{ride_id}/fare/history",
            get(ride_fare::get_fare_history).layer(user_layer.clone()),
        )
        .route(
            "/api/rides/{ride_id}/fare/components/{key}",
            get(ride_fare::get_fare_component).layer(user_layer.clone()),
        )
        // Rider promotions. Validation is advisory only — the discount is
        // actually reserved by /send-ride-request.
        .route(
            "/api/promotions/validate",
            post(promotions::validate_promotion).layer(promo_layer),
        )
        // The Offers screen. Not code-guessable — it only ever returns
        // campaigns this rider is already entitled to — so the ordinary user
        // limiter is enough here.
        .route(
            "/api/promotions/available",
            get(promotions::available_promotions).layer(user_layer.clone()),
        )
        // Safety incidents (each handler 404s unless enabled). Raising an
        // alert is deliberately NOT rate-limited: it must never refuse a
        // rider with a live ride, and it is idempotent per ride.
        // Ride chat history. The chat socket itself is public (it
        // authenticates after the upgrade; see `chat::ws`).
        .route(
            "/api/rides/{ride_id}/chat/messages",
            get(crate::chat::http::list_messages).layer(user_layer.clone()),
        )
        .route("/api/safety/incidents", post(safety::create_incident))
        .route(
            "/api/safety/incidents/{id}",
            get(safety::get_incident).layer(user_layer.clone()),
        )
        .route(
            "/api/safety/incidents/{id}/location",
            post(safety::add_location).layer(high_freq_layer.clone()),
        )
        .route(
            "/api/safety/incidents/{id}/safe",
            post(safety::mark_safe).layer(user_layer.clone()),
        )
        .route(
            "/api/safety/config",
            get(safety::rider_config).layer(user_layer.clone()),
        )
        // Driver safety cases. Send SOS is NOT rate-limited, as above.
        .route("/api/driver/safety/sos", post(driver_safety::send_sos))
        .route(
            "/api/driver/safety/reports",
            post(driver_safety::send_report).layer(expensive_layer.clone()),
        )
        .route(
            "/api/driver/safety/cases",
            get(driver_safety::my_cases).layer(user_layer.clone()),
        )
        .route(
            "/api/driver/safety/cases/{id}",
            get(driver_safety::my_case).layer(user_layer.clone()),
        )
        .route(
            "/api/driver/safety/cases/{id}/details",
            post(driver_safety::add_details).layer(expensive_layer.clone()),
        )
        .route(
            "/api/driver/safety/cases/{id}/location",
            post(driver_safety::add_location).layer(high_freq_layer.clone()),
        )
        .route(
            "/api/driver/safety/cases/{id}/safe",
            post(driver_safety::mark_safe).layer(user_layer.clone()),
        )
        .route(
            "/api/driver/safety/trips",
            get(driver_safety::my_trips).layer(user_layer.clone()),
        )
        .route(
            "/api/driver/safety/config",
            get(driver_safety::driver_config).layer(user_layer.clone()),
        )
        // Share my trip: the driver's side.
        .route(
            "/api/driver/safety/shares",
            // Each method its own limiter: `MethodRouter::layer` would wrap
            // both.
            post(trip_share::create.layer(expensive_layer.clone()))
                .get(trip_share::list.layer(user_layer.clone())),
        )
        .route(
            "/api/driver/safety/shares/{id}",
            delete(trip_share::stop).layer(user_layer.clone()),
        )
        // Driver referral programme + the wallet cash rewards land in.
        .route(
            "/driver/referral/code",
            get(referral::get_referral_code).layer(user_layer.clone()),
        )
        .route(
            "/driver/referral/stats",
            get(referral::get_referral_stats).layer(user_layer.clone()),
        )
        .route(
            "/driver/referral/history",
            get(referral::get_referral_history).layer(user_layer.clone()),
        )
        .route(
            "/driver/wallet",
            get(wallet::get_wallet).layer(user_layer.clone()),
        )
        .route(
            "/driver/standby",
            get(driver_standby::get)
                .put(driver_standby::save)
                .layer(user_layer.clone()),
        )
        .route(
            "/driver/standby/dismiss-intro",
            post(driver_standby::dismiss_intro).layer(user_layer.clone()),
        )
        .route(
            "/driver/standby/categories",
            put(driver_standby::report_categories).layer(user_layer.clone()),
        )
        .route(
            "/driver/standby/alerts/{alert_id}",
            get(driver_standby::alert).layer(user_layer.clone()),
        )
        .route(
            "/driver/standby/alerts/{alert_id}/open",
            post(driver_standby::open_alert).layer(user_layer.clone()),
        )
        .route(
            "/driver/online-session",
            get(online_time::get_online_session).layer(user_layer.clone()),
        )
        .route(
            "/driver/time-summary",
            get(online_time::get_time_summary).layer(user_layer.clone()),
        )
        .route(
            "/driver/wallet/transactions",
            get(wallet::get_wallet_transactions).layer(user_layer.clone()),
        )
        // What the balance is made of: the discounted rides behind it, and
        // which of them the driver has actually been paid for.
        .route(
            "/driver/wallet/discounted-rides",
            get(wallet::get_discounted_rides).layer(user_layer.clone()),
        )
        // Moving wallet money out to M-Pesa. Note the withdraw route takes no
        // phone number — the recipient is derived from the driver's own
        // encrypted profile, because a caller-supplied payout number is a
        // redirect-funds bug.
        .route(
            "/driver/wallet/withdraw",
            post(payouts::withdraw).layer(user_layer.clone()),
        )
        .route(
            "/driver/wallet/payouts",
            get(payouts::payout_history).layer(user_layer),
        )
}

pub fn auth_handlers(ctx: Arc<APIContext>) -> Router {
    // Auth endpoints share one strict per-IP, fail-CLOSED policy. A Redis
    // outage must not let brute-force attempts through these routes.
    let proxies = ctx.config.parsed_trusted_proxies();
    let rl_auth = RateLimitState::new(ctx, Policy::auth_strict())
        .with_trusted_proxies(proxies);
    let auth_layer = axum_mw::from_fn_with_state(rl_auth, rate_limit);

    Router::new()
        .route(
            "/create-profile/{type}",
            post(create_profile).layer(auth_layer.clone()),
        )
        .route(
            "/login-customer",
            post(customer::login_customer).layer(auth_layer.clone()),
        )
        .route(
            "/login-driver",
            post(captain::login_driver).layer(auth_layer.clone()),
        )
        .route(
            "/api/2fa/send",
            post(two_factor::send_otp).layer(auth_layer.clone()),
        )
        .route(
            "/api/2fa/verify",
            post(two_factor::verify_otp).layer(auth_layer),
        )
}

/// Share my trip: the public viewer. No sign-in; the token is in the body,
/// never the URL. One per-IP limiter for the page and its polling.
pub fn share_handlers(ctx: Arc<APIContext>) -> Router {
    let proxies = ctx.config.parsed_trusted_proxies();
    let layer = axum_mw::from_fn_with_state(
        RateLimitState::new(ctx, Policy::share_view())
            .with_trusted_proxies(proxies),
        rate_limit,
    );
    Router::new()
        .route("/share", get(trip_share::page))
        .route("/share/page.js", get(trip_share::script))
        .route("/share/page.css", get(trip_share::style))
        .route("/api/share/view", post(trip_share::view))
        .layer(layer)
}

/// Empty handler for OPTIONS routes
async fn options() {}
