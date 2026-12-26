use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::{StatusCode, header::HeaderMap},
};
use chrono::Utc;
use futures::future::join_all;
use geo::{Bearing, Distance, Haversine, Point};
use num_traits::ToPrimitive;
use redis_store::{
    events::{
        DRIVER_LOCATION_CHANGE_CHANNEL, DriverArrivedEvent,
        DriverArrivedEventPayload, DriverArrivedPayload, EventPayload,
        GeoLocation, RIDE_EVENTS_STREAM, RideCancelPayload, RideCanceledEvent,
        RideEndEvent, RideEndEventPayload, RideEndPayload, RideStartEvent,
        RideStartEventPayload, RideStartPayload, RoutePoint, StopAddedEvent,
        StopAddedEventPayload, StopAddedPayload,
    },
    r_types::{GeoPoint, LocationEvent},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, pin::Pin, sync::Arc};
use time::OffsetDateTime;
use tokio::time::Duration;
use tracing::{error_span, info, info_span, warn_span};
use utils::{
    Result, convert_seconds,
    gen_strings::{self, ulid_string},
    hashing_algo::{
        DecryptingRecord, decrypt_data, deserialize_data_from_slice,
        extract_contact_info,
    },
    meters_to_km, round_to_nearest_ten, seconds_to_minutes,
};

use crate::online_time::{Activity, RideOutcome, track};
use crate::queries::standby_alerts::alertable_categories;
use crate::ride_funnel::{self, SearchOutcome};
use crate::standby::alerts::Limits;
use crate::{
    APIContext,
    api::ride_request::{self, RequestDriver, RequestRideData, RiderDataInfo},
    api_responses::responces::Response,
    cache::{
        keys::{
            driver_location_info_key, ride_path_key_id,
            saving_driver_location_record_key,
        },
        read_writer::{
            get_and_delete_on_going_ride_loactions, get_driver_location_info,
            get_llen, get_on_going_ride_coordinates, get_ride_info,
            ride_clean_up, set_driver_location_info,
            set_on_going_ride_coordinates, set_ride_info,
            with_redis_lock_waiting,
        },
    },
    dispatch::state_machine::{
        AcceptOutcome, AcceptReply, DispatchEvent, DriverResponse,
        RideSearchResult, find_nearest_driver,
        transform_ride_request_location_data,
    },
    promotions::{
        DriverFareSplit, RiderFareBreakdown,
        eligibility::RideContext,
        rules::{RejectionReason, normalize_code},
    },
    queries::{
        bussines::SubscriptionsPlans,
        customer::get_customer_profile::GetRiderProfile,
        driver_stats::DriverStatsQueries,
        drivers::DriverQueries,
        get_fair_estimates::{FareEstimate, GetFairEstimates},
        online_tracking::OnlineTrackingQueries,
        promotions::{
            PromotionQueries, ReservationOutcome, ReservationRequest,
            rider_identity_anchors,
        },
        ride::RideQueries,
        ride_fare::RideFareQueries,
    },
    request::RidesApiClient,
    schemas::{
        location, promotion_redemptions::ReleaseReason,
        promotions::PromotionChannel, ride_request::RideRequestStatus,
    },
    simd_json::parse_from_string,
    tracking::route_deviation,
    types::*,
};

#[derive(Debug, Serialize)]
pub struct LocationUpdateResponse {
    pub is_success: i32,
}

#[derive(Debug, Deserialize)]
pub struct PathParams {
    pub ride_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverLocationUpdate {
    pub lat_lng: GeoPoint,
    pub speed: Option<VelocityInMetersPerSec>,
    pub accuracy: Option<AccuracyThreshold>,
    pub distance: Option<Meters>,
    pub timestamp: TimeStamp,
}

/// Direction of travel into `current`, in degrees clockwise from north.
///
/// A bearing between two fixes closer than GPS noise points anywhere, so a
/// driver standing still keeps the heading they arrived with. 10 m is the same
/// jitter floor the in-progress location filter uses.
fn heading_after(
    last: Option<&DriverLocation>,
    current: &GeoPoint,
) -> Option<f64> {
    let last = last?;
    let from = Point::new(last.location.lon.0, last.location.lat.0);
    let to = Point::new(current.lon.0, current.lat.0);
    if Haversine::distance(from, to) >= 10.0 {
        Some(Haversine::bearing(from, to))
    } else {
        last.heading
    }
}

pub async fn update_location_coordinates(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Query(PathParams { ride_id: _ }): Query<PathParams>,
    Json(mut driver_new_locations): Json<Vec<DriverLocationUpdate>>,
) -> Result<Json<LocationUpdateResponse>, AppError> {
    let driver_id = DriverId(driver_id);

    // Categories are sent by the app as a comma-separated string in the "vc" header (e.g., "sedan,SUV")
    let categories: Vec<VehicleCategory> = headers
        .get("vc")
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .filter_map(|part| part.trim().parse::<VehicleCategory>().ok())
                .collect()
        })
        .unwrap_or_default();
    let assigned =
        crate::api::driver::categories::assigned_categories(&ctx, &driver_id.0)
            .await;
    let (categories, permit) =
        crate::api::driver::categories::permit(categories, &assigned);
    if permit == crate::api::driver::categories::Permit::Corrected {
        tracing::warn!(
            tag = "driver_category_corrected",
            driver_id = %driver_id.0,
            claimed = ?headers.get("vc"),
            ?categories,
            "Driver claimed vehicle categories they are not assigned"
        );
    }

    if categories.is_empty() {
        return Err(AppError::NotFound(
            "Driver has no vehicle categories set".to_string(),
        ));
    }

    driver_new_locations.sort_by(|a, b| {
        let TimeStamp(a_time) = a.timestamp;
        let TimeStamp(b_time) = b.timestamp;
        a_time.cmp(&b_time)
    });

    driver_new_locations.dedup_by(|a, b| {
        (a.lat_lng.lat - b.lat_lng.lat).0.abs() < 0.000001
            && (a.lat_lng.lon - b.lat_lng.lon).0.abs() < 0.000001
    });

    let exp = OffsetDateTime::now_utc().hour().to_string();

    // The driver app uploads from two threads and retries every non-2xx, so
    // two batches for one driver often arrive together. The second one waits
    // for the first instead of failing into that retry loop.
    let applied = with_redis_lock_waiting(
        ctx.redis.clone(),
        (
            ctx.clone(),
            driver_id.clone(),
            driver_new_locations,
            categories,
        ),
        apply_location_update,
        &saving_driver_location_record_key(exp, driver_id.clone()),
        60, // 60 seconds lock
        LOCATION_LOCK_WAIT,
    )
    .await
    .map_err(|err| match err {
        // Still busy after the wait: 409, so it isn't counted as a server fault.
        AppError::LockContention => AppError::LockContention,
        err => {
            tracing::error!(
                driver_id = %driver_id.0,
                error = %err,
                "Error updating driver location"
            );
            AppError::InternalError(format!(
                "Failed to update driver location: {:?}",
                err
            ))
        }
    })?;

    Ok(Json(LocationUpdateResponse {
        is_success: i32::from(applied),
    }))
}

/// How long a location update waits for a concurrent update from the same
/// driver. One update holds the lock for a few milliseconds.
const LOCATION_LOCK_WAIT: Duration = Duration::from_secs(2);

type LocationUpdateParams = (
    Arc<APIContext>,
    DriverId,
    Vec<DriverLocationUpdate>,
    Vec<VehicleCategory>,
);

/// Applies one batch of location fixes; runs under the driver's location lock.
///
/// The last stored fix is read here, inside the lock, so a batch that waited
/// behind another one drops the fixes that batch already saved.
/// Returns whether any fix was newer than the stored one.
async fn apply_location_update(
    (ctx, driver_id, driver_new_locations, categories): LocationUpdateParams,
) -> Result<bool, AppError> {
    let driver_location_info =
        get_driver_location_info(&ctx.redis.clone(), driver_id.clone()).await;

    let location_input = filter_loctions(
        driver_new_locations,
        driver_location_info.as_ref(),
        |item, ref_item| {
            let TimeStamp(item_time) = item.timestamp;
            let TimeStamp(ref_item_time) = ref_item.position_info.timestamp;
            item_time > ref_item_time
        },
    );

    let Some(last_knonw_location) = location_input.last().cloned() else {
        warn_span!("Empty Location Update", driver_id = %driver_id.0)
                .in_scope(|| {
                    tracing::warn!(
                        "Driver location update: Location coordinates can't be empty for driver_id: {}",
                        driver_id.0
                    );
                });
        // Nothing newer than what is stored; there is nothing to process.
        return Ok(false);
    };

    info!(
        tag = "Locations Update",
        "Received location update {:?} for driver {:?}, categories {:?}",
        &location_input,
        &driver_id,
        &categories
    );

    process_ride_coordinates((
        ctx,
        driver_id,
        last_knonw_location,
        location_input,
        driver_location_info,
        categories,
    ))
    .await?;

    Ok(true)
}

#[derive(Debug, Deserialize)]
pub struct CreateRideParms {
    pub ride_id: RideId,
}

#[derive(Debug, Serialize)]
pub struct CreateRideResponse {
    pub ride_id: String,
}

/// Surcharge keys the driver app is allowed to send on top of the estimated
/// fare. Adding a new client-supplied fare type means appending one entry here
/// — the summing and JSON storage are fully generic.
///
/// `pickup_fare` is deliberately absent: it is computed server-side from the
/// matched driver's approach leg (see `compute_pickup_fare`) and must never be
/// trusted from the client.
///
/// Longer term this list can move into a DB table maintained by admin
/// (see `validate_surcharge_keys`).
const ALLOWED_SURCHARGES: &[&str] =
    &["waiting_charge", "toll", "extra_dx", "fuel_surcharge"];

#[derive(Debug, Serialize, Deserialize)]
pub struct FareComponent {
    /// Named surcharges on top of the estimated fare, e.g.
    /// `{"waiting_charge": 45, "toll": 80, "fuel_surcharge": 20}`.
    /// `BTreeMap` keeps the stored JSON key order deterministic.
    #[serde(flatten)]
    pub surcharges: BTreeMap<String, i32>,
}

/// Rejects any surcharge key not in `ALLOWED_SURCHARGES`.
/// The driver app's waiting rule (`TimerComponent.tsx`): the first five
/// minutes at the pickup are free, then KES 10 for each further minute.
const FREE_WAITING_SECS: i64 = 5 * 60;
const WAITING_KES_PER_MINUTE: i32 = 10;
/// Allowance for the server recording the arrival a little after the driver
/// tapped it, so an honest charge is never trimmed.
const WAITING_SLACK_SECS: i64 = 60;

/// The most a driver may charge for waiting, `waited_secs` after the server
/// recorded their arrival.
fn waiting_charge_allowance(waited_secs: i64) -> i32 {
    let billable =
        (waited_secs + WAITING_SLACK_SECS - FREE_WAITING_SECS).max(0);
    let minutes = (billable + 59) / 60;
    i32::try_from(minutes)
        .unwrap_or(i32::MAX)
        .saturating_mul(WAITING_KES_PER_MINUTE)
}

/// Clamps each surcharge into `0..=cap` — `waiting_cap` for the waiting
/// charge, `other_cap` for the rest — and reports whether any value moved.
/// Clamped rather than refused: the rider is already in the car, and a ride
/// that will not start is worse than a trimmed surcharge.
fn bound_surcharges(
    surcharges: &mut BTreeMap<String, i32>,
    waiting_cap: i32,
    other_cap: i32,
) -> bool {
    let mut clamped = false;
    for (key, value) in surcharges.iter_mut() {
        let cap = if key == "waiting_charge" {
            waiting_cap
        } else {
            other_cap
        };
        let bounded = (*value).clamp(0, cap.max(0));
        clamped |= bounded != *value;
        *value = bounded;
    }
    clamped
}

fn validate_surcharge_keys(
    surcharges: &BTreeMap<String, i32>,
) -> Result<(), AppError> {
    if let Some(bad) =
        surcharges.keys().find(|k| !ALLOWED_SURCHARGES.contains(&k.as_str()))
    {
        return Err(AppError::ValidationError(format!(
            "unknown fare component: {bad}"
        )));
    }
    Ok(())
}
#[derive(Debug, Deserialize)]
pub struct CreateRideRequest {
    pub start_otp: String,
    pub a: GeoPoint,
    pub b: GeoPoint,
    pub fare_component: Option<FareComponent>,
}

pub async fn create_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(client_id): Extension<String>,
    // Ignored: whether a ride is billable is the server's call. Kept in the
    // route so app builds that send it keep working.
    Path(client_free_trial): Path<bool>,
    Json(mut body): Json<CreateRideRequest>,
) -> Result<StatusCode, AppError> {
    let ride_info =
        get_ride_info(&ctx.redis, DriverId(client_id.to_owned())).await;
    if ride_info.is_none() {
        return Err(AppError::InternalError("Ride info not found".to_string()));
    }
    let ride_info = ride_info.unwrap();

    let ride_request = ctx
        .db
        .get_ride_request_by_id_with_location(&ride_info.ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    if let Some((ride_request, _location_info)) = ride_request {
        if let Some(otp) = ride_request.otp
            && body.start_otp != otp
        {
            // The driver typed the wrong code: their mistake, not ours, so
            // a 400 the app can show rather than a 500.
            tracing::info!(
                tag = "create_ride_wrong_otp",
                status = 400,
                ride_id = %ride_info.ride_id.0,
                driver_id = %client_id,
            );
            return Err(AppError::ValidationError(
                "Invalid OTP provided".to_string(),
            ));
        }

        let is_ride_on_free_trial = ctx
            .db
            .driver_subscription(&client_id)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?
            .is_some_and(|sub| sub.on_free_trial_at(Utc::now().into()));
        if client_free_trial != is_ride_on_free_trial {
            tracing::warn!(
                tag = "create_ride_trial_flag_ignored",
                driver_id = %client_id,
                client_free_trial,
                is_ride_on_free_trial,
                "Client's free-trial flag disagrees with the subscription"
            );
        }

        if let Some(fc) = body.fare_component.as_mut() {
            validate_surcharge_keys(&fc.surcharges)?;
            let arrived = ctx
                .db
                .tracking_arrived_at(&client_id, &ride_info.ride_id.0)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(
                        tag = "create_ride_arrival_lookup_failed",
                        ride_id = %ride_info.ride_id.0,
                        "{err:?}"
                    );
                    None
                });
            let waiting_cap = arrived
                .map_or(ctx.config.max_surcharge_kes, |t| {
                    waiting_charge_allowance((Utc::now() - t).num_seconds())
                });
            let requested = fc.surcharges.clone();
            if bound_surcharges(
                &mut fc.surcharges,
                waiting_cap,
                ctx.config.max_surcharge_kes,
            ) {
                tracing::warn!(
                    tag = "create_ride_surcharge_clamped",
                    ride_id = %ride_info.ride_id.0,
                    driver_id = %client_id,
                    ?requested,
                    bounded = ?fc.surcharges,
                    arrival_recorded = arrived.is_some(),
                    "Driver surcharges exceeded what the server allows"
                );
            }
        }

        let estimated_fare = ride_request.fare.to_f64().unwrap_or(0.0);

        // Pickup fare was computed and locked when the driver accepted (see
        // accept_ride_request); just read it back here.
        let pickup_fare = ride_info.pickup_fare.unwrap_or(0);

        // Intermediate stops persisted at dispatch time; surfaced on the
        // ride-status stream so both apps can render them. Best-effort — a
        // fetch failure must not block the ride from starting.
        let stops = ctx
            .db
            .get_ride_request_stops(&ride_info.ride_id)
            .await
            .unwrap_or_else(|err| {
                tracing::error!(
                    tag = "create_ride",
                    ride_id = %ride_info.ride_id.0,
                    error = %err,
                    "Failed to fetch ride request stops for start event"
                );
                Vec::new()
            })
            .into_iter()
            .map(|s| GeoLocation {
                latitude: s.lat,
                longitude: s.lon,
                address: s.street.unwrap_or_else(|| "null".to_string()),
                place_id: s.place_id.unwrap_or_else(|| "null".to_string()),
            })
            .collect::<Vec<_>>();

        let ride_start_event = RideStartEvent {
            event_id: ulid_string(),
            timestamp: Utc::now().timestamp_millis(),
            event_type: "RideStartEvent".to_string(),
            ride_id: ride_request.id,
            driver_id: ride_request.driver_id,
            rider_id: ride_request.customer_id,
            priority: 1,
            ack_required: true,
            event_payload: RideStartEventPayload {
                ride_start: RideStartPayload {
                    start_location: GeoLocation {
                        latitude: body.a.lat.0,
                        longitude: body.a.lon.0,
                        address: "null".to_string(),
                        place_id: "null".to_string(),
                    },
                    destination: GeoLocation {
                        latitude: body.b.lat.0,
                        longitude: body.b.lon.0,
                        address: "null".to_string(),
                        place_id: "null".to_string(),
                    },
                    stops,
                    estimated_fare,
                    vehicle_type: "null".to_string(),
                    vehicle_number: "null".to_string(),
                    driver_info: None,
                    estimated_duration: ride_request
                        .estimated_duration
                        .unwrap_or(0),
                },
            },
        };
        set_ride_info(
            &ctx.redis,
            &DriverId(client_id.to_owned()),
            &RideInfo {
                ride_status: RideRequestStatus::Inprogress,
                ..ride_info.to_owned()
            },
            &ctx.config.exp_ttl,
        )
        .await?;

        ctx.db
            .update_ride_request_status(
                ride_info.ride_id.to_owned(),
                RideRequestStatus::Inprogress,
            )
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
        track::ride_progressed(
            &ctx,
            &client_id,
            &ride_info.ride_id.0,
            Activity::OnTrip,
        )
        .await;
        crate::chat::lifecycle::trip_started(&ctx, &ride_info.ride_id.0).await;

        ctx.db
            .start_ride(
                &DriverId(client_id.to_owned()),
                &ride_info.ride_id,
                body.start_otp,
                "KES".into(),
                body.a, // current location
                body.b,
                is_ride_on_free_trial,
                &ride_info.vehicle_category.to_string(), // Pass vehicle category to start_ride query
            )
            .await
            .map_err(|err| {
                AppError::InternalError(format!(
                    "Failed to create ride: {:?}",
                    err
                ))
            })?;
        info!(
            tag = "Ride Started",
            "Ride {} started for driver {} with fare's {:#?}",
            ride_info.ride_id.0,
            client_id,
            body.fare_component
        );
        let (mut fare_components_json, base_total) =
            if let Some(fc) = body.fare_component {
                let estimated_fare = ride_request.fare;
                let surcharge_total = rust_decimal::Decimal::from(
                    fc.surcharges.values().sum::<i32>(),
                );

                // Start from the surcharge map, then add the estimate so any
                // new fare type flows into storage without code changes.
                let mut json = serde_json::to_value(&fc.surcharges)
                    .unwrap_or_else(|_| serde_json::json!({}));
                json["estimated_fare"] = serde_json::json!(estimated_fare);

                (json, estimated_fare + surcharge_total)
            } else {
                let estimated = ride_request.fare;
                (
                    serde_json::json!({ "estimated_fare": estimated }),
                    estimated,
                )
            };

        // Merge the server-computed pickup fare into the snapshot once.
        if pickup_fare > 0 {
            fare_components_json["pickup_fare"] =
                serde_json::json!(pickup_fare);
        }
        let fare_total = base_total + rust_decimal::Decimal::from(pickup_fare);

        ctx.db
            .insert_ride_fare(
                &ride_info.ride_id.0,
                fare_components_json,
                fare_total,
                "estimated",
                None,
            )
            .await
            .map_err(|err| {
                AppError::InternalError(format!(
                    "Failed to record fare: {:?}",
                    err
                ))
            })?;

        crate::ride_display::publish::lifecycle(&ctx, &ride_info.ride_id.0);

        ctx.redis
            .xadd_event(RIDE_EVENTS_STREAM, &ride_start_event)
            .await
            .map_err(|err| {
                AppError::InternalError(format!(
                    "Failed to publish ride start event: {:?}",
                    err
                ))
            })?;
        Ok(StatusCode::OK)
    } else {
        Err(AppError::NotFound("Ride request not found".to_string()))
    }
}

/// Maximum intermediate stops allowed per ride request.
/// FOLLOW-UP: raise this cap to enable multi-stop rides — the `stops` array
/// contract, waypoint routing, and the `ride_request_stops` table (keyed by
/// `stop_order`) all support N stops already; only this constant gates it.
pub const MAX_RIDE_STOPS: usize = 1;

/// Flattens the optional `stops` array and enforces `MAX_RIDE_STOPS`.
/// `None`/`[]` both mean a direct ride (backward compatible).
fn validate_stops(
    stops: Option<Vec<RequestRideData>>,
) -> Result<Vec<RequestRideData>, AppError> {
    let stops = stops.unwrap_or_default();
    if stops.len() > MAX_RIDE_STOPS {
        return Err(AppError::ValidationError(format!(
            "at most {} intermediate stop(s) supported, got {}",
            MAX_RIDE_STOPS,
            stops.len()
        )));
    }
    Ok(stops)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RideReq {
    from: RequestRideData,
    to: RequestRideData,
    /// Optional intermediate stops (Pickup → Stop → DropOff), max
    /// `MAX_RIDE_STOPS`. Omitted or empty keeps the direct-ride behavior.
    #[serde(default)]
    stops: Option<Vec<RequestRideData>>,
    /// The deliberate search this estimate belongs to, made once by the app
    /// when the rider confirmed the trip and resent on retries. Counted by
    /// the ride funnel; older builds omit it. See `crate::ride_funnel`.
    #[serde(default)]
    search_id: Option<String>,
    /// The app can explain a category that only drivers on Standby could take
    /// (`standby_only` in the answer). Without it none are offered.
    #[serde(default)]
    accepts_standby: bool,
}
#[derive(Debug, Serialize)]
pub struct FairEstimateResponse {
    line_str: Vec<(f64, f64)>,
    distance: f64,
    search_req_id: String,
    duration: (u64, &'static str),
    estimates: Vec<FareEstimate>,
    /// Categories in `estimates` with no driver online nearby. Drivers on
    /// Standby are alerted if the rider books one, which takes longer and may
    /// find nobody.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    standby_only: Vec<VehicleCategory>,
}

pub async fn ride_fair_estimation(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Json(body): Json<RideReq>,
) -> Result<Json<FairEstimateResponse>, AppError> {
    let RideReq {
        from,
        to,
        stops,
        search_id,
        accepts_standby,
    } = body;
    let stops = validate_stops(stops)?;

    // Counted before the work, so an estimate that fails or never returns is
    // still a search the rider made (its outcome stays `pending`).
    let search = match ride_funnel::countable_search(
        search_id.as_deref(),
        &from.geo_point,
        &to.geo_point,
    ) {
        Some(id) => ride_funnel::begin_search(&ctx, &client_id, id).await,
        None => None,
    };

    let pickup = from.geo_point;
    let result = estimate_fares(&ctx, from, to, stops, accepts_standby).await;

    if let Some(search) = &search {
        let (outcome, options) = match &result {
            // What nobody online could take still counts as unserved.
            Ok(resp) => {
                let served = resp.estimates.len()
                    - resp.standby_only.len().min(resp.estimates.len());
                (SearchOutcome::of_estimates(served), Some(served))
            }
            Err(_) => (SearchOutcome::Error, None),
        };
        ride_funnel::finish_search(
            &ctx, &client_id, search, outcome, options, &pickup,
        )
        .await;
    }
    result.map(Json)
}

async fn estimate_fares(
    ctx: &Arc<APIContext>,
    from: RequestRideData,
    to: RequestRideData,
    stops: Vec<RequestRideData>,
    accepts_standby: bool,
) -> Result<FairEstimateResponse, AppError> {
    #[cfg(feature = "reqwest-middleware")]
    let (line_str, dx, dr) = {
        let base_url = if ctx.config.is_dev() {
            "http://127.0.0.1:5000".to_string()
        } else {
            std::env::var("ROUTES_API_URL").expect("ROUTES_API_URL must be set")
        };
        let route_query = RidesApiClient::new_with_retry(&base_url, None);
        // Route pickup → stops → drop-off; OSRM treats the middle coordinates
        // as via-waypoints and sums distance/duration across the legs.
        let mut coords = Vec::with_capacity(stops.len() + 2);
        coords.push((from.geo_point.lon.0, from.geo_point.lat.0));
        coords.extend(
            stops.iter().map(|s| (s.geo_point.lon.0, s.geo_point.lat.0)),
        );
        coords.push((to.geo_point.lon.0, to.geo_point.lat.0));
        let route = route_query
            .get_ride_path_and_distance(
                &coords,
                "overview=full&steps=true&geometries=geojson",
            )
            .await
            .expect("Failed to get route path");
        let route_path_data = parse_from_string(&route);
        match route_path_data {
            Ok((line_str, distance, duration)) => {
                Ok((line_str, meters_to_km(distance), duration))
            }
            Err(err) => Err(AppError::InternalError(err.to_string())),
        }
    }?;

    let vc = find_nearest_driver(
        ctx.redis.clone(),
        from.geo_point,
        &None,
        &Radius(4000.0),
    )
    .await
    .map_err(|err| {
        AppError::InternalError(format!(
            "Failed to find nearest driver: {:?}",
            err
        ))
    })?
    .into_iter()
    .map(|driver| driver.vehicle_category)
    .collect::<Vec<VehicleCategory>>();
    let standby_only = if accepts_standby {
        standby_only_categories(ctx, from.geo_point, &vc).await
    } else {
        Vec::new()
    };
    let vc = [vc, standby_only.clone()].concat();

    let search_req_id = gen_strings::ulid_string();
    ctx.redis
        .set_key(
            &ride_path_key_id(&search_req_id),
            (line_str.clone(), dx, dr, from.geo_point, to.geo_point),
            ctx.config.default_ttl,
        ) // 36000
        .await
        .map_err(|err| {
            AppError::InternalError(format!(
                "Failed to set ride path: {:?}",
                err
            ))
        })?;

    // log the vehicle categories found
    info_span!("vehicle_categories", ?vc).in_scope(|| {
        tracing::info!("Vehicle categories found: {:?}", vc);
    });

    let mut fair_estimate = ctx
        .db
        .get_fair_estimate(
            &vc,
            dx as f32,
            0,
            false,
            seconds_to_minutes(dr) as i32,
        )
        .await
        .map_err(|err| {
            AppError::InternalError(format!(
                "Failed to get fare estimate: {:?}",
                err
            ))
        })?;

    // The app preselects the first.
    fair_estimate.sort_by_key(|e| {
        standby_only.iter().any(|c| c.to_string() == e.category)
    });

    Ok(FairEstimateResponse {
        line_str,
        distance: dx,
        search_req_id,
        duration: convert_seconds(dr),
        estimates: fair_estimate,
        standby_only,
    })
}

/// Categories nobody online can take, but that drivers on Standby around the
/// pickup could be alerted for now. A failure only means they aren't offered.
async fn standby_only_categories(
    ctx: &APIContext,
    pickup: GeoPoint,
    online: &[VehicleCategory],
) -> Vec<VehicleCategory> {
    let config = &ctx.config;
    if !config.driver_standby_booking_enabled
        || config.dispatch_supply_wait().is_zero()
    {
        return Vec::new();
    }
    let Some(limits) = Limits::from_config(config) else {
        return Vec::new();
    };
    match alertable_categories(
        &ctx.db,
        pickup.lat.0,
        pickup.lon.0,
        &limits,
        Utc::now(),
    )
    .await
    {
        Ok(found) => {
            found.into_iter().filter(|c| !online.contains(c)).collect()
        }
        Err(err) => {
            tracing::error!(tag = "standby_only_estimate", error = ?err);
            Vec::new()
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SendRideReqQr {
    pub q: String,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SendRideRequestData {
    from: RequestRideData,
    to: RequestRideData,
    /// Must match the stops sent to /ride-fair-estimation for this
    /// `search_req_id` — dx/duration/fare were estimated through them.
    #[serde(default)]
    stops: Option<Vec<RequestRideData>>,
    fare: i32,
    dx: f64,
    duration: i32,
    vehicle_type: Option<Vec<VehicleCategory>>,
    radius: Radius,
    /// Optional promotion code. The discount is reserved as part of THIS
    /// request rather than through a separate "apply discount" call, so the
    /// booking and the reservation cannot diverge. Older clients omit it.
    #[serde(default)]
    promotion_code: Option<String>,
    /// The search this booking came from (the same id sent to
    /// /ride-fair-estimation). Linked only when the search is this rider's;
    /// older clients omit it and book exactly as before.
    #[serde(default)]
    search_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RideRequsetResponse {
    pub resp: Option<(String, String)>,
    /// Present only when a promotion was reserved for this booking. The
    /// rider app renders the discounted fare from this; absent means the
    /// ride is at full price, whether or not a code was supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion: Option<AppliedPromotion>,
    /// Why the code the rider typed was refused, when one was typed and
    /// refused. Absent otherwise — including when no code was sent at all.
    ///
    /// Without this the app cannot tell "you booked at full price because you
    /// entered no code" from "the code you entered was refused", and neither
    /// can the rider: the booking simply came back at full price. Masked the
    /// same way `/api/promotions/validate` masks it, so booking does not
    /// become the code-existence oracle that endpoint is rate-limited to
    /// prevent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion_rejection: Option<RejectionReason>,
}

/// What the rider app needs to show a discount — on the booking screen, and
/// again on every surface that shows the fare while the ride is in flight.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppliedPromotion {
    pub promotion_id: String,
    pub discount_amount: i64,
    pub discounted_fare: i64,
}
pub async fn send_ride_request(
    Extension(client_id): Extension<String>,
    Extension(ctx): Extension<Arc<APIContext>>,
    Query(q): Query<SendRideReqQr>,
    Json(data): Json<SendRideRequestData>,
) -> Result<Json<RideRequsetResponse>, AppError> {
    // Get Rider profile data
    let rider_profile = ctx
        .db
        .get_rider_small_profile(&client_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let rider_data_info = if let Some(rider_profile) = rider_profile {
        let (email, phone_number) = extract_contact_info(
            &rider_profile.contact_data,
            &rider_profile.nonce,
            &rider_profile.encrypted_key,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

        RiderDataInfo {
            id: rider_profile.id,
            first_name: rider_profile.first_name,
            last_name: rider_profile.last_name,
            rating: rider_profile.rating,
            total_rating_score: rider_profile.total_rating_score,
            email,
            phone_number,
            mobile_country_code: rider_profile.mobile_country_code,
        }
    } else {
        return Err(AppError::NotFound("Rider profile not found".to_string()));
    };

    let stops = validate_stops(data.stops)?;
    let search_id = data.search_id;

    // The fare, distance and duration are the server's, priced from the
    // route it cached for this search — never the client's numbers, which
    // the rider could set to anything (and which a percentage promotion then
    // discounts against). An honest app sends exactly these values.
    let ride: RideSearchResult = ctx
        .redis
        .get_key(&ride_path_key_id(&q.q))
        .await
        .map_err(|er| AppError::InternalError(er.to_string()))?;
    let Some((_, dx, dr, _, _)) = ride.as_ref() else {
        return Err(AppError::ValidationError(
            "This fare estimate has expired; please search again".to_string(),
        ));
    };
    let (dx, dr) = (*dx, *dr);
    let category = data
        .vehicle_type
        .as_deref()
        .and_then(<[VehicleCategory]>::first)
        .copied()
        .ok_or_else(|| {
            AppError::ValidationError("vehicle_type is required".to_string())
        })?;
    let estimate = ctx
        .db
        .get_fair_estimate(
            &[category],
            dx as f32,
            0,
            false,
            seconds_to_minutes(dr) as i32,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .into_iter()
        .next()
        .ok_or_else(|| {
            AppError::ValidationError(format!("{category} is not offered"))
        })?;
    let fare = round_to_nearest_ten(estimate.final_fare as f64) as i32;
    if round_to_nearest_ten(data.fare as f64) as i32 != fare {
        tracing::warn!(
            tag = "send_ride_request_fare_overridden",
            ride_req_id = %q.q,
            client_fare = data.fare,
            fare,
            "Client fare differs from the server estimate; using the estimate"
        );
    }

    let mut request = RequestDriver {
        from: data.from,
        to: data.to,
        stops,
        fare,
        dx,
        duration: convert_seconds(dr).0 as i32,
        vehicle_type: data.vehicle_type,
        radius: data.radius,
        rider_profile: rider_data_info,
        // Filled in below, once we know whether a discount was reserved.
        promotion: None,
    };

    //Register ride request and get back response channel
    let ride_req_id = q.q.clone();
    let response_rx = ctx
        .dispatch_api_manager
        .register_ride_request(ride_req_id.to_string(), client_id.to_string())
        .map_err(|err| {
            tracing::warn!(
                tag = "send_ride_request",
                ride_req_id = %ride_req_id,
                error = %err,
                "Duplicate ride request registration rejected"
            );
            AppError::LockContention
        })?;

    // A rider who abandoned a search can search again under the same id, and an
    // offer won't overwrite a closed row. Registering first means the earlier
    // dispatch has finished, so it can't close this one.
    if let Err(err) =
        ctx.db.reopen_cancelled_search(&RideId(q.q.clone()), &client_id).await
    {
        tracing::error!(
            tag = "send_ride_request",
            ride_req_id = %ride_req_id,
            error = ?err,
            "Failed to reopen a cancelled search"
        );
    }

    // The funnel's "requested": recorded once the id is ours, so a resend
    // refused above records nothing, and before dispatch can accept.
    let funnel_attempt = ride_funnel::record_booking(
        &ctx,
        &q.q,
        &client_id,
        search_id.as_deref(),
        Some(category.to_string().as_str()),
    )
    .await;

    // Reserve the discount here — after the request is registered (so the id
    // is ours) and before dispatch is enqueued. A promotion that cannot be
    // reserved must never silently downgrade the ride to full price without
    // the rider knowing, so the response says whether one was applied.
    let BookingPromotion {
        applied: promotion,
        rejected,
    } = reserve_booking_promotion(
        &ctx,
        &client_id,
        &q.q,
        data.promotion_code.as_deref(),
        &request,
    )
    .await;

    // Carry the split into dispatch so the offer a driver sees says what the
    // rider will actually hand over. `request.fare` stays the full fare — it is
    // the driver's earnings — and the split names the gap as the platform's.
    // Attaching it here costs nothing: the numbers are already in hand from the
    // reservation above, so the offer path needs no extra database read.
    request.promotion = promotion.as_ref().map(|applied| {
        DriverFareSplit::new(
            i64::from(request.fare),
            applied.discount_amount,
            Some(applied.promotion_id.clone()),
            false,
        )
    });

    // Create a dispatch Job
    let dispatch_job = ride_request::DispatchJob {
        request_id: ride_req_id,
        rider_id: client_id.to_string(),
        response_rx,
        request,
        ride_search_result: ride,
        supply_wait: ctx.config.dispatch_supply_wait(),
    };

    // Enqueue the dispatch job for processing
    if let Err(err) = ctx.dispatcher_queue.enqueue_dispatch(dispatch_job).await
    {
        // The booking never started, so the hold this request took must not
        // outlive it. The reaper would eventually free it anyway, but leaving
        // budget stranded for the TTL on an error path is avoidable.
        if promotion.is_some()
            && let Err(release_err) = ctx
                .db
                .release_redemption(&q.q, ReleaseReason::NoDriverFound)
                .await
        {
            tracing::error!(
                tag = "send_ride_request",
                ride_req_id = %q.q,
                error = ?release_err,
                "Failed to release promotion after dispatch enqueue failed"
            );
        }
        ride_funnel::discard_booking(&ctx, funnel_attempt).await;
        return Err(AppError::InternalError(format!(
            "Failed to enqueue dispatch job: {:?}",
            err
        )));
    }

    Ok(Json(RideRequsetResponse {
        promotion,
        promotion_rejection: rejected,
        resp: Some((q.q, " ".to_string())),
    }))
}

/// What happened to the discount on this booking.
#[derive(Debug, Default)]
struct BookingPromotion {
    /// The reserved discount, if one was.
    applied: Option<AppliedPromotion>,
    /// Why the code the rider TYPED was refused. Only ever set when they typed
    /// one: an auto-apply pass with nothing eligible is not a rejection to
    /// report, because the rider asked for nothing.
    ///
    /// Never set for a fault on our side either — a lookup or reservation that
    /// errored is not the rider's code being wrong, and telling them it was
    /// would send them off chasing a code that is perfectly good.
    rejected: Option<RejectionReason>,
}

impl BookingPromotion {
    fn applied(promotion: AppliedPromotion) -> Self {
        Self {
            applied: Some(promotion),
            ..Self::default()
        }
    }

    /// A refusal the rider is entitled to hear about, masked exactly as
    /// `/api/promotions/validate` masks it so that booking cannot be used to
    /// discover which codes exist.
    fn rejected(reason: RejectionReason) -> Self {
        let surfaced = if reason.is_code_existence_leak() {
            RejectionReason::InvalidCode
        } else {
            reason
        };
        Self {
            applied: None,
            rejected: Some(surfaced),
        }
    }
}

/// Reserves a discount for a booking, if the rider supplied a code and the
/// subsystem is enabled.
///
/// Never fails the booking — for every failure mode (no code, feature off,
/// unknown code, ineligible, caps reached, a database fault) the ride goes
/// ahead at full price. That is deliberate. A promotion is a marketing nicety;
/// a booking is the product. Refusing to dispatch a ride because a discount
/// could not be applied would trade a real ride for a discount, which is the
/// wrong way round.
///
/// What it does do is say WHY, when the rider typed a code and it was refused.
/// A silent downgrade to full price is indistinguishable from having entered
/// no code at all, which leaves the rider staring at a price they did not
/// expect with nothing to act on.
async fn reserve_booking_promotion(
    ctx: &Arc<APIContext>,
    rider_id: &str,
    ride_id: &str,
    code: Option<&str>,
    request: &RequestDriver,
) -> BookingPromotion {
    if !ctx.config.promotions_enabled {
        // A code typed while the subsystem is off is refused as unknown —
        // the same answer `/api/promotions/validate` gives, so the two cannot
        // tell the rider different stories about the same code.
        return match code {
            Some(_) => BookingPromotion::rejected(RejectionReason::InvalidCode),
            None => BookingPromotion::default(),
        };
    }

    // The category the rider actually booked. `vehicle_type` carries the
    // requested set; the first entry is what the fare was quoted against.
    let ride_type = request
        .vehicle_type
        .as_ref()
        .and_then(|v| v.first())
        .map(|vc| vc.to_string())
        .unwrap_or_default();
    let ride = RideContext {
        ride_type,
        estimated_fare: i64::from(request.fare),
        channel: PromotionChannel::SitwegoApp,
        // Recomputed against PostGIS inside the reservation transaction.
        geo_ok: true,
    };
    let pickup = (request.from.geo_point.lat.0, request.from.geo_point.lon.0);

    let code = code.map(normalize_code).filter(|c| !c.is_empty());

    let promotion = match &code {
        Some(code) => match ctx.db.find_promotion_by_code(code).await {
            Ok(Some(promotion)) => promotion,
            Ok(None) => {
                tracing::info!(
                    tag = "promotion_rejected",
                    rider_id = %rider_id,
                    ride_id = %ride_id,
                    code = %code,
                    ride_type = %ride.ride_type,
                    estimated_fare = ride.estimated_fare,
                    reason = RejectionReason::InvalidCode.as_str(),
                    "Unknown promotion code at booking"
                );
                return BookingPromotion::rejected(
                    RejectionReason::InvalidCode,
                );
            }
            Err(err) => {
                tracing::error!(
                    tag = "promotion_rejected",
                    rider_id = %rider_id,
                    ride_id = %ride_id,
                    error = ?err,
                    "Failed to look up promotion; booking continues at full price"
                );
                return BookingPromotion::default();
            }
        },
        // No code supplied: fall back to the best auto-apply campaign this
        // rider qualifies for. `eligible_promotions` returns best-value first
        // and only includes campaigns that pass the full eligibility check, so
        // the head is the right pick. A rider who entered a code gets THAT
        // code or nothing — silently substituting a different promotion for
        // the one they typed would be worse than applying none.
        None => {
            match ctx
                .db
                .eligible_promotions(rider_id, &ride, pickup, true)
                .await
            {
                Ok(mut eligible) if !eligible.is_empty() => {
                    eligible.remove(0).promotion
                }
                Ok(_) => return BookingPromotion::default(),
                Err(err) => {
                    tracing::error!(
                        tag = "promotion_rejected",
                        rider_id = %rider_id,
                        ride_id = %ride_id,
                        error = ?err,
                        "Failed to select an auto-apply promotion; booking continues at full price"
                    );
                    return BookingPromotion::default();
                }
            }
        }
    };

    // Snapshotted onto the redemption so a first-ride offer can still be
    // matched to this person after the account is deleted and recreated.
    let (phone_hash, device_id) =
        rider_identity_anchors(&ctx.db, rider_id).await;

    // Kept out of the request so the rejection log below can still name what
    // the decision was made against, after `ride` has moved into it.
    let promotion_id = promotion.id.clone();
    let ride_type = ride.ride_type.clone();
    let estimated_fare = ride.estimated_fare;

    let reservation_request = ReservationRequest {
        promotion_id: promotion.id.clone(),
        rider_id: rider_id.to_string(),
        ride_id: ride_id.to_string(),
        ride,
        pickup,
        phone_hash,
        device_id,
    };

    // "(auto)" distinguishes a codeless auto-apply pick from a code the rider
    // typed, which matters when reading rejection logs.
    let logged_code = code.as_deref().unwrap_or("(auto)");

    match ctx.db.reserve_promotion(reservation_request).await {
        Ok(ReservationOutcome::Reserved(reservation)) => {
            tracing::info!(
                tag = "promotion_reserved",
                rider_id = %rider_id,
                ride_id = %ride_id,
                promotion_id = %reservation.promotion_id,
                code = %logged_code,
                discount = reservation.discount,
                "Promotion reserved for booking"
            );
            BookingPromotion::applied(AppliedPromotion {
                promotion_id: reservation.promotion_id,
                discount_amount: reservation.discount,
                discounted_fare: reservation.discounted_fare,
            })
        }
        Ok(ReservationOutcome::Rejected(reason)) => {
            // The UNMASKED reason, and the inputs it was judged against — this
            // log is the only place that can answer "why did my campaign not
            // apply", and the answer is usually in the fare or the category
            // rather than in the code itself.
            tracing::info!(
                tag = "promotion_rejected",
                rider_id = %rider_id,
                ride_id = %ride_id,
                promotion_id = %promotion_id,
                code = %logged_code,
                ride_type = %ride_type,
                estimated_fare = estimated_fare,
                reason = reason.as_str(),
                "Promotion refused at booking"
            );
            // An auto-apply pick the rider never asked for is not their
            // problem to hear about; a code they typed is.
            match code {
                Some(_) => BookingPromotion::rejected(reason),
                None => BookingPromotion::default(),
            }
        }
        Err(err) => {
            tracing::error!(
                tag = "promotion_rejected",
                rider_id = %rider_id,
                ride_id = %ride_id,
                error = ?err,
                "Failed to reserve promotion; booking continues at full price"
            );
            BookingPromotion::default()
        }
    }
}

/// One line per cancel answer, so a cancel/accept race can be checked from
/// the API log alone. The HTTP trace layer only logs 5xx.
fn log_cancel_outcome(
    route: &'static str,
    ride_id: &RideId,
    caller: &str,
    status: u16,
    why: &'static str,
) {
    tracing::info!(
        tag = "ride_cancel_outcome",
        route,
        ride_id = %ride_id.0,
        caller = %caller,
        status,
        why,
    );
}

pub async fn rider_cancel_ride_request(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(client_id): Extension<String>,
    Path(ride_id): Path<RideId>,
) -> Result<StatusCode, AppError> {
    tracing::warn!(
        tag = "rider_cancel_ride_request",
        rider_id = %client_id,
        ride_id = %ride_id.0,
        "Rider is cancelling dispatch request"
    );

    // Before the first offer there is no row yet, so ownership comes from the
    // running dispatch.
    let row = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let owner = ctx
        .dispatch_api_manager
        .rider_of(&ride_id.0)
        .or_else(|| row.as_ref().map(|r| r.customer_id.clone()));
    let Some(owner) = owner else {
        log_cancel_outcome(
            "rider_cancel_ride_request",
            &ride_id,
            &client_id,
            200,
            "no running search or ride row",
        );
        return Ok(StatusCode::OK);
    };
    if owner != client_id {
        log_cancel_outcome(
            "rider_cancel_ride_request",
            &ride_id,
            &client_id,
            403,
            "not this rider's request",
        );
        // 403, not 401: the app must be able to tell this apart from an
        // expired login, which the auth layer answers with 401.
        return Err(AppError::Forbidden(
            "Not the rider on this request".to_string(),
        ));
    }

    // This write is what the race with a driver's accept turns on. If it finds
    // the request already claimed, the rider must hear that: answering OK would
    // leave them believing they cancelled a ride a driver is now driving to.
    let closed = ctx
        .db
        .cancel_search_request(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    if !closed
        && let Some(status) = ctx
            .db
            .get_ride_request_by_id(&ride_id)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?
            .map(|r| r.request_status)
        && status != RideRequestStatus::Canceled
    {
        log_cancel_outcome(
            "rider_cancel_ride_request",
            &ride_id,
            &client_id,
            409,
            "a driver accepted first",
        );
        return Err(AppError::Conflict(
            "A driver has already accepted this ride".to_string(),
        ));
    }

    // Nothing downstream will ever settle this booking's discount. Release it
    // here rather than making the campaign wait out the reaper's TTL.
    // Idempotent, so a retried cancel cannot double-refund.
    if ctx.config.promotions_enabled
        && let Err(err) = ctx
            .db
            .release_redemption(&ride_id.0, ReleaseReason::RideCancelledRider)
            .await
    {
        tracing::error!(
            tag = "rider_cancel_ride_request",
            ride_id = %ride_id.0,
            error = ?err,
            "Failed to release promotion on rider cancel; reaper will retry"
        );
    }

    // No channel just means dispatch already ended, and the row is settled.
    if let Err(e) = ctx
        .dispatch_api_manager
        .send_driver_response(&ride_id.0, DispatchEvent::CancelRequest)
    {
        tracing::info!(
            tag = "rider_cancel_ride_request",
            ride_id = %ride_id.0,
            error = %e,
            "No running dispatch to signal"
        );
    }
    ride_funnel::record_search_cancelled(&ctx, &ride_id.0).await;
    log_cancel_outcome(
        "rider_cancel_ride_request",
        &ride_id,
        &client_id,
        200,
        if closed {
            "search cancelled"
        } else {
            "already cancelled"
        },
    );
    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
pub struct AddRideStopBody {
    pub stop: RequestRideData,
}

#[derive(Debug, Serialize)]
pub struct AddRideStopResponse {
    pub old_fare: f64,
    pub new_fare: f64,
    pub fare_delta: i32,
    /// New remaining route (origin → stop → drop-off), `(lon, lat)` pairs
    /// like the estimate's `line_str`.
    pub line_str: Vec<(f64, f64)>,
    pub added_distance_km: f64,
    pub added_duration_seconds: i64,
}

/// Detour surcharge for a mid-ride stop. Both estimates share the same
/// origin, so the base fare cancels and only the extra distance/time is
/// priced. Never negative — a shorter reroute doesn't discount a fare the
/// rider already agreed to. Rounded like the fare at request time.
fn stop_fare_delta(old_final_fare: f32, new_final_fare: f32) -> i32 {
    round_to_nearest_ten((new_final_fare - old_final_fare).max(0.0) as f64)
        as i32
}

/// Rider adds one intermediate stop to a ride that is already matched or
/// under way. Reprices the ride by the detour delta (two OSRM routes from
/// the same origin), persists stop + fares atomically, refreshes the cached
/// trip polyline, and publishes a `StopAddedEvent` so both apps update live.
pub async fn add_ride_stop(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(client_id): Extension<String>,
    Path(ride_id): Path<RideId>,
    Json(body): Json<AddRideStopBody>,
) -> Result<Json<AddRideStopResponse>, AppError> {
    let ride_request = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .ok_or_else(|| {
            AppError::NotFound("Ride request not found".to_string())
        })?;

    if ride_request.customer_id != client_id {
        return Err(AppError::Unauthorized(
            "Only the rider on this ride can add a stop".to_string(),
        ));
    }

    if !matches!(
        ride_request.request_status,
        RideRequestStatus::Accepted
            | RideRequestStatus::Arrived
            | RideRequestStatus::Waitingforrider
            | RideRequestStatus::Inprogress
    ) {
        return Err(AppError::ValidationError(format!(
            "stops can only be added to an active ride, status is {}",
            ride_request.request_status
        )));
    }

    // Cheap pre-check before any routing; add_ride_request_stop re-checks
    // the cap inside its transaction, so concurrent adds can't slip through.
    let existing_stops = ctx
        .db
        .get_ride_request_stops(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    if existing_stops.len() >= MAX_RIDE_STOPS {
        return Err(AppError::ValidationError(format!(
            "at most {} intermediate stop(s) supported, ride already has {}",
            MAX_RIDE_STOPS,
            existing_stops.len()
        )));
    }

    let (from, to) = ctx
        .db
        .get_ride_request_endpoints(
            &ride_request.from_location_id,
            &ride_request.to_location_id,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let (from, to) = from.zip(to).ok_or_else(|| {
        AppError::InternalError(
            "Ride request from/to locations missing".to_string(),
        )
    })?;

    let driver_id = DriverId(ride_request.driver_id.clone());
    let driver_location =
        get_driver_location_info(&ctx.redis, driver_id.to_owned()).await;
    let ride_info = get_ride_info(&ctx.redis, driver_id.to_owned()).await;

    // Remaining-route origin: the driver's live position once the trip is
    // under way, else the pickup (pre-pickup the trip route still starts
    // there). Both routes share this origin, so the fare delta prices only
    // the detour.
    let pickup_point = GeoPoint {
        lat: Latitude(from.lat),
        lon: Longitude(from.lon),
    };
    let origin = if ride_request.request_status == RideRequestStatus::Inprogress
    {
        match driver_location.as_ref() {
            Some(info) => info.position_info.location.to_owned(),
            None => {
                tracing::warn!(
                    tag = "add_ride_stop",
                    ride_id = %ride_id.0,
                    "No live driver position cached — routing detour from pickup"
                );
                pickup_point
            }
        }
    } else {
        pickup_point
    };

    #[cfg(feature = "reqwest-middleware")]
    let ((old_dx_m, old_dr_s), (new_line, new_dx_m, new_dr_s)) = {
        let base_url = if ctx.config.is_dev() {
            "http://127.0.0.1:5000".to_string()
        } else {
            std::env::var("ROUTES_API_URL").expect("ROUTES_API_URL must be set")
        };
        let route_query = RidesApiClient::new_with_retry(&base_url, None);
        let query = "overview=full&steps=true&geometries=geojson";
        let direct_coords = [(origin.lon.0, origin.lat.0), (to.lon, to.lat)];
        let detour_coords = [
            (origin.lon.0, origin.lat.0),
            (body.stop.geo_point.lon.0, body.stop.geo_point.lat.0),
            (to.lon, to.lat),
        ];
        let fetch = |coords: Vec<(f64, f64)>| {
            let route_query = &route_query;
            async move {
                let raw = route_query
                    .get_ride_path_and_distance(&coords, query)
                    .await
                    .map_err(|err| {
                        AppError::InternalError(format!(
                            "Failed to route stop detour: {:?}",
                            err
                        ))
                    })?;
                parse_from_string(&raw)
                    .map_err(|err| AppError::InternalError(err.to_string()))
            }
        };
        let (direct, detour) = tokio::try_join!(
            fetch(direct_coords.to_vec()),
            fetch(detour_coords.to_vec())
        )?;
        ((direct.1, direct.2), detour)
    };

    let vehicle_category = ride_info
        .as_ref()
        .map(|info| info.vehicle_category.to_owned())
        .or_else(|| {
            driver_location
                .as_ref()
                .map(|info| info.position_info.vehicle_category.to_owned())
        })
        .ok_or_else(|| {
            AppError::InternalError(
                "Vehicle category unavailable for repricing".to_string(),
            )
        })?;
    let vc = [vehicle_category];

    let (old_estimates, new_estimates) = tokio::try_join!(
        ctx.db.get_fair_estimate(
            &vc,
            meters_to_km(old_dx_m) as f32,
            0,
            false,
            seconds_to_minutes(old_dr_s) as i32,
        ),
        ctx.db.get_fair_estimate(
            &vc,
            meters_to_km(new_dx_m) as f32,
            0,
            false,
            seconds_to_minutes(new_dr_s) as i32,
        ),
    )
    .map_err(|err| {
        AppError::InternalError(format!(
            "Failed to reprice ride for stop: {:?}",
            err
        ))
    })?;
    let (old_estimate, new_estimate) =
        old_estimates.first().zip(new_estimates.first()).ok_or_else(|| {
            AppError::InternalError(
                "No pricing found for vehicle category".to_string(),
            )
        })?;
    let fare_delta =
        stop_fare_delta(old_estimate.final_fare, new_estimate.final_fare);

    let old_fare_dec = ride_request.fare;
    let new_fare_dec = old_fare_dec + rust_decimal::Decimal::from(fare_delta);
    let old_fare = old_fare_dec.to_f64().unwrap_or(0.0);
    let new_fare = new_fare_dec.to_f64().unwrap_or(old_fare);

    // Stop row + repriced ride_requests.fare/ride.fare in one transaction —
    // end_ride reports final_fare from ride.fare, so this must not be
    // partial. The inner Result carries the cap violation as a 400.
    let stop_order = ctx
        .db
        .add_ride_request_stop(
            &ride_id,
            transform_ride_request_location_data(body.stop.clone()),
            MAX_RIDE_STOPS,
            new_fare_dec,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))??;

    // ride_fare.ride_id FKs the ride row, which only exists once the trip
    // started. Pre-start adds skip the snapshot — the repriced
    // ride_requests.fare flows into create_ride's "estimated" one.
    if ride_request.request_status == RideRequestStatus::Inprogress {
        let (components, total) =
            match ctx.db.get_current_fare(&ride_id.0).await {
                Ok(Some(latest)) => {
                    let mut components = latest.components.clone();
                    if let Some(obj) = components.as_object_mut() {
                        // FOLLOW-UP: when MAX_RIDE_STOPS > 1, accumulate
                        // successive detours instead of overwriting.
                        obj.insert(
                            "stop_detour".to_string(),
                            serde_json::json!(fare_delta),
                        );
                    }
                    (
                        components,
                        latest.total + rust_decimal::Decimal::from(fare_delta),
                    )
                }
                _ => (
                    serde_json::json!({
                        "estimated_fare": old_fare_dec,
                        "stop_detour": fare_delta,
                    }),
                    new_fare_dec,
                ),
            };
        // Best-effort: the authoritative fare is already committed on the
        // ride rows; a missing history snapshot must not fail the add.
        if let Err(err) = ctx
            .db
            .insert_ride_fare(
                &ride_id.0,
                components,
                total,
                "updated",
                Some("stop_added".to_string()),
            )
            .await
        {
            tracing::error!(
                tag = "add_ride_stop",
                ride_id = %ride_id.0,
                error = %err,
                "Failed to record stop_added fare snapshot"
            );
        }
    }

    // Swap the cached trip polyline so route-deviation checks and the
    // driver app's `p1` refetch follow the detour instead of flagging it.
    if let Some(mut info) = ride_info {
        if let Some(RideData::Taxi { polyline, .. }) = info.ride_data.as_mut() {
            *polyline = Some(new_line.clone());
        }
        if let Err(err) =
            set_ride_info(&ctx.redis, &driver_id, &info, &ctx.config.exp_ttl)
                .await
        {
            tracing::error!(
                tag = "add_ride_stop",
                ride_id = %ride_id.0,
                error = %err,
                "Failed to refresh cached ride polyline after stop add"
            );
        }
    }

    crate::ride_display::publish::lifecycle(&ctx, &ride_id.0);

    let added_distance_km =
        (meters_to_km(new_dx_m) - meters_to_km(old_dx_m)).max(0.0);
    let added_duration_seconds = (new_dr_s as i64 - old_dr_s as i64).max(0);

    let stop_added_event = StopAddedEvent {
        event_id: ulid_string(),
        timestamp: Utc::now().timestamp_millis(),
        event_type: "StopAddedEvent".to_string(),
        ride_id: ride_id.0.clone(),
        driver_id: ride_request.driver_id.clone(),
        rider_id: ride_request.customer_id.clone(),
        priority: 1,
        ack_required: true,
        event_payload: StopAddedEventPayload {
            stop_added: StopAddedPayload {
                stop: GeoLocation {
                    latitude: body.stop.geo_point.lat.0,
                    longitude: body.stop.geo_point.lon.0,
                    address: body
                        .stop
                        .street
                        .clone()
                        .unwrap_or_else(|| "null".to_string()),
                    place_id: body
                        .stop
                        .place_id
                        .clone()
                        .unwrap_or_else(|| "null".to_string()),
                },
                old_fare,
                new_fare,
                new_route: new_line
                    .iter()
                    .map(|&(lon, lat)| RoutePoint {
                        longitude: lon,
                        latitude: lat,
                    })
                    .collect(),
                added_distance_km,
                added_duration_seconds,
            },
        },
    };
    redis_store::events::EventsManger::new(RIDE_EVENTS_STREAM)
        .publish_event(Some(&stop_added_event), &ctx.redis)
        .await
        .map_err(|err| {
            AppError::InternalError(format!(
                "Failed to publish stop added event: {:?}",
                err
            ))
        })?;

    info!(
        tag = "Stop Added",
        "Stop {} added to ride {} — fare {} → {} (delta {})",
        stop_order,
        ride_id.0,
        old_fare,
        new_fare,
        fare_delta
    );

    Ok(Json(AddRideStopResponse {
        old_fare,
        new_fare,
        fare_delta,
        line_str: new_line,
        added_distance_km,
        added_duration_seconds,
    }))
}

#[derive(Debug, Deserialize)]
pub struct CancellRideBody {
    pub ride_path_id: String,
    pub reason: String,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CancelRideParams {
    /// The side of the ride the caller is cancelling as: `customer` or
    /// `driver`. `admin` is refused here; see `cancel_ride`.
    pub account_type: AccountType,
}

/// Whether `caller` may cancel this ride, as `role`, through the public
/// route: only as the ride's own rider or its own driver.
///
/// `Admin` is never allowed. The query string is the caller's own claim, and
/// this route only knows the caller's id, not whether they are staff. Trusting
/// `account_type=admin` used to let any signed-in rider or driver cancel any
/// ride and have it recorded and announced as Sitwego's.
fn may_cancel_as(
    role: &AccountType,
    caller: &str,
    customer_id: &str,
    driver_id: &str,
) -> bool {
    match role {
        AccountType::Customer => customer_id == caller,
        AccountType::Driver => driver_id == caller,
        AccountType::Admin => false,
    }
}

const MAX_CANCEL_REASON_LEN: usize = 255;
const MAX_CANCEL_NOTE_LEN: usize = 1000;

pub async fn cancel_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(id): Extension<String>,
    Path(ride_id): Path<RideId>,
    Query(by): Query<CancelRideParams>,
    Json(body): Json<CancellRideBody>,
) -> Result<StatusCode, AppError> {
    // Refused before the ride is read, so the answer is the same whether or
    // not the ride exists. Staff cancel through the private admin plane
    // (`POST /admin/rides/{ride_id}/cancel`), where the BFF has authenticated
    // the admin and checked their permission.
    if by.account_type == AccountType::Admin {
        log_cancel_outcome(
            "cancel_ride",
            &ride_id,
            &id,
            403,
            "admin cancel on the public route",
        );
        return Err(AppError::Forbidden(
            "Not a participant of this ride".to_string(),
        ));
    }

    let (reason, note) =
        validate_cancel_text(&body.reason, body.note.as_deref())?;

    let Some(ride_request) = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
    else {
        return Err(AppError::NotFound("Ride request not found".to_string()));
    };

    let is_participant = may_cancel_as(
        &by.account_type,
        &id,
        &ride_request.customer_id,
        &ride_request.driver_id,
    );
    // 403, not 401: the apps treat 401 as an expired login and retry after
    // signing in again, which can't help here.
    if !is_participant {
        log_cancel_outcome(
            "cancel_ride",
            &ride_id,
            &id,
            403,
            "not a participant",
        );
        return Err(AppError::Forbidden(
            "Not a participant of this ride".to_string(),
        ));
    }

    cancel_ride_as(
        &ctx,
        CancelBy {
            route: "cancel_ride",
            role: by.account_type,
            caller: &id,
        },
        &ride_id,
        ride_request,
        reason,
        note,
        &body.ride_path_id,
    )
    .await?;
    Ok(StatusCode::OK)
}

/// Trims the reason and note and checks their lengths. A blank note becomes
/// no note, so the row stores NULL.
pub(crate) fn validate_cancel_text(
    reason: &str,
    note: Option<&str>,
) -> Result<(String, Option<String>), AppError> {
    let reason = reason.trim().to_owned();
    let note = note.map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned);
    if reason.is_empty() {
        return Err(AppError::ValidationError(
            "Cancellation reason is required".to_string(),
        ));
    }
    if reason.len() > MAX_CANCEL_REASON_LEN
        || note.as_deref().is_some_and(|n| n.len() > MAX_CANCEL_NOTE_LEN)
    {
        return Err(AppError::ValidationError(
            "Cancellation reason or note is too long".to_string(),
        ));
    }
    Ok((reason, note))
}

/// Who is cancelling, once the route has decided they may.
pub(crate) struct CancelBy<'a> {
    /// Route name for the `ride_cancel_outcome` log line.
    pub route: &'static str,
    pub role: AccountType,
    /// The rider, driver or admin id, for the log.
    pub caller: &'a str,
}

/// What a permitted cancel did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    Cancelled,
    /// It was already cancelled. Not an error: the apps retry cancels.
    AlreadyCancelled,
}

/// Cancels `ride_request` and runs everything that follows: stops dispatch,
/// releases the discount, updates driver stats, clears the ride cache, ends
/// the driver's trip time and chat, tells the other side and publishes
/// `RideCancelEvent`.
///
/// Does no authorization. Each route checks the caller first: the public
/// route allows only the ride's own rider or driver, and the admin plane is
/// reached only through the BFF.
///
/// A completed ride, or one another request closed first, is `410 Gone`.
pub(crate) async fn cancel_ride_as(
    ctx: &Arc<APIContext>,
    by: CancelBy<'_>,
    ride_id: &RideId,
    ride_request: crate::schemas::ride_request::Model,
    reason: String,
    note: Option<String>,
    ride_path_id: &str,
) -> Result<CancelOutcome, AppError> {
    let CancelBy {
        route,
        role,
        caller,
    } = by;

    // Idempotent: the rider app retries failed cancels (react-query
    // `retry: 3`), so a repeat of an already-applied cancel must succeed
    // quietly instead of surfacing an error for a ride that IS cancelled.
    match ride_request.request_status {
        RideRequestStatus::Canceled => {
            log_cancel_outcome(
                route,
                ride_id,
                caller,
                200,
                "already cancelled",
            );
            return Ok(CancelOutcome::AlreadyCancelled);
        }
        RideRequestStatus::Completed => {
            log_cancel_outcome(route, ride_id, caller, 410, "ride completed");
            return Err(AppError::Gone("Ride already completed".to_string()));
        }
        _ => {}
    }

    // Atomic flip to Canceled with reason/note persisted on the row; an
    // already closed request skips all side effects below.
    let cancelled = ctx
        .db
        .cancel_ride_request(
            ride_id,
            &reason,
            note.as_deref(),
            &role.to_string(),
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    if !cancelled {
        log_cancel_outcome(
            route,
            ride_id,
            caller,
            410,
            "closed by another request first",
        );
        return Err(AppError::Gone(
            "Ride already canceled or completed".to_string(),
        ));
    }
    log_cancel_outcome(route, ride_id, caller, 200, "ride cancelled");

    // From here the cancellation is durable — the remaining steps are
    // best-effort and must not fail the request.

    // The row alone doesn't stop a dispatch that is still running, which would
    // go on to offer this ride to the next driver. No channel means it ended.
    let _ = ctx
        .dispatch_api_manager
        .send_driver_response(&ride_id.0, DispatchEvent::CancelRequest);

    // Return any reserved discount to its campaign. Attributing the release to
    // the side that cancelled keeps the campaign report honest about why
    // budget came back. A cancellation FEE, if one is charged, is unaffected:
    // discounts never apply to it.
    if ctx.config.promotions_enabled {
        let release_reason = match role {
            AccountType::Driver => ReleaseReason::RideCancelledDriver,
            AccountType::Customer => ReleaseReason::RideCancelledRider,
            AccountType::Admin => ReleaseReason::AdminReversal,
        };
        if let Err(err) =
            ctx.db.release_redemption(&ride_id.0, release_reason).await
        {
            tracing::error!(
                tag = "cancel_ride",
                ride_id = %ride_id.0,
                error = ?err,
                "Failed to release promotion on cancel; reaper will retry"
            );
        }
    }

    if role == AccountType::Driver
        && let Err(err) = ctx
            .db
            .update_driver_stats_rides_cancelled(
                ride_request.driver_id.clone(),
                &1,
            )
            .await
    {
        tracing::error!(
            tag = "cancel_ride",
            ride_id = %ride_id.0,
            error = ?err,
            "Failed to update driver cancel stats"
        );
    }

    if let Err(err) = ride_clean_up(
        &ctx.redis,
        &DriverId(ride_request.driver_id.clone()),
        ride_id,
        ride_path_id,
    )
    .await
    {
        tracing::error!(
            tag = "cancel_ride",
            ride_id = %ride_id.0,
            error = ?err,
            "Failed to clean up ride cache"
        );
    }

    let on_trip =
        RideRequestStatus::ON_TRIP.contains(&ride_request.request_status);

    // A driver who held the ride goes back into the pool (or offline, if
    // they asked to during it). Before acceptance the row's driver is only
    // the current offer candidate, whom dispatch releases itself.
    if on_trip {
        track::ride_ended(
            ctx,
            &ride_request.driver_id,
            &ride_id.0,
            RideOutcome::Canceled,
        )
        .await;
    }
    crate::chat::lifecycle::ride_ended(ctx, &ride_id.0).await;
    crate::ride_display::publish::lifecycle(ctx, &ride_id.0);

    // Tell whoever didn't cancel. Before acceptance a driver who cancels has
    // nothing to cancel, a rider knows already, and dispatch tells the driver
    // holding the offer when it handles the cancel above. Only an admin
    // cancel of a live search leaves someone uninformed: the rider, who is
    // still waiting for a driver. A search that already expired or failed
    // has told them so; a late "support cancelled" push would only confuse.
    let pushes = if on_trip {
        crate::notif::ride_cancel::ride_cancelled(
            &ride_id.0,
            &ride_request.driver_id,
            &ride_request.customer_id,
            role.clone(),
        )
    } else if role == AccountType::Admin
        && ride_request.request_status == RideRequestStatus::New
    {
        vec![crate::notif::ride_cancel::search_cancelled_by_support(
            &ride_id.0,
            &ride_request.customer_id,
        )]
    } else {
        Vec::new()
    };
    for push in pushes {
        crate::notif::ride_cancel::send(
            ctx.db.clone(),
            ctx.notif.clone(),
            push,
        );
    }

    let ride_cancel_event = RideCanceledEvent {
        event_id: ulid_string(),
        correlation_id: Some(ulid_string()),
        timestamp: Utc::now().timestamp_millis(),
        event_type: "RideCancelEvent".to_string(),
        ride_id: ride_id.0.to_string(),
        driver_id: ride_request.driver_id,
        rider_id: ride_request.customer_id,
        priority: 1,
        ack_required: false,
        event_payload: EventPayload {
            ride_cancel: RideCancelPayload {
                reason,
                canceled_by: match role {
                    AccountType::Driver => 0,
                    AccountType::Customer => 1,
                    AccountType::Admin => 2,
                },
                refund_amount: 0.00,
                cancellation_fee: "0".to_string(),
                note: note.unwrap_or_default(),
            },
        },
    };
    if let Err(err) = redis_store::events::EventsManger::new(RIDE_EVENTS_STREAM)
        .publish_event(Some(&ride_cancel_event), &ctx.redis)
        .await
    {
        tracing::error!(
            tag = "cancel_ride",
            ride_id = %ride_id.0,
            error = ?err,
            "Failed to publish ride canceled event"
        );
    }

    Ok(CancelOutcome::Cancelled)
}

#[derive(Debug, Serialize)]
pub struct AcceptedRideResp {
    pub pickup_location: Point,
    pub polyline: Option<Vec<(f64, f64)>>,
    /// Pickup fare (KES) locked for this driver's approach leg. 0 when the
    /// approach is under the free threshold or pricing was unavailable.
    pub pickup_fare: i32,
    /// Present when the platform is funding part of this ride. Repeated here
    /// rather than left to the offer payload because a driver may accept from
    /// a notification that arrived before the discount was attached, or from a
    /// build that ignores it — this is the last point before they start
    /// driving toward a rider who is expecting to pay less.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion: Option<DriverFareSplit>,
    /// Whether this ride offers in-ride chat (see `chat::availability`).
    pub chat_available: bool,
}
// #[axum_macros::debug_handler]
pub async fn accept_ride_request(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path((ride_id, vc)): Path<(RideId, VehicleCategory)>,
) -> Result<Json<AcceptedRideResp>, AppError> {
    // The second door to earning, and the one that actually matters: eviction
    // from the dispatch pool is best-effort (Redis may be down, or the driver
    // may have gone online before an admin acted), so this is what makes a
    // deactivation real. A ride already in progress is untouched — the block
    // stops new work, it does not strand a rider mid-trip.
    if let Some(block) = crate::queries::work_eligibility::work_block_for(
        &ctx.db,
        &driver_id,
        ctx.config.driver_eligibility_enforced,
        "accept_ride",
    )
    .await
    .map_err(|e| AppError::DatabaseError(e.to_string()))?
    {
        return Err(AppError::Forbidden(block.message().to_string()));
    }

    // `vc` prices the pickup leg and is carried into the trip, so it must be
    // a category this driver's vehicle is assigned.
    let assigned =
        crate::api::driver::categories::assigned_categories(&ctx, &driver_id)
            .await;
    if !assigned.is_empty() && !assigned.contains(&vc) {
        tracing::warn!(
            tag = "accept_unassigned_category",
            driver_id = %driver_id,
            ride_id = %ride_id.0,
            claimed = %vc,
            "Driver accepted under a category they are not assigned"
        );
        return Err(AppError::Forbidden(
            "Vehicle category not assigned to this driver".to_string(),
        ));
    }

    // Mobile clients drop connections, and that drops this handler's future.
    // Once the dispatcher may have committed the accept, the rest has to run to
    // the end regardless, or the ride is left half set up.
    tokio::spawn(claim_and_set_up_ride(ctx, driver_id, ride_id, vc))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
}

/// How long an accept waits for the dispatcher's answer. It only takes long if
/// dispatch is busy preparing an offer to someone else, in which case the
/// answer is no anyway.
const ACCEPT_DECISION_TIMEOUT: Duration = Duration::from_secs(10);

/// Ask the dispatcher whether this driver gets the ride. Its answer is the only
/// thing that makes an accept count: the channel being open proves nothing.
async fn request_accept_decision(
    ctx: &APIContext,
    driver_id: &str,
    ride_id: &RideId,
) -> Result<AcceptOutcome, String> {
    let (reply, decision) = AcceptReply::channel();
    let response = DriverResponse {
        driver_id: driver_id.to_owned(),
        accepted: true,
        // Calculate actual response time
        response_time_ms: (Utc::now().timestamp_millis()).max(0) as u64,
        reply,
    };
    ctx.dispatch_api_manager.send_driver_response(
        &ride_id.0,
        DispatchEvent::DriverResponse(response),
    )?;
    match tokio::time::timeout(ACCEPT_DECISION_TIMEOUT, decision).await {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(_)) => Err("Dispatch ended before answering".to_string()),
        Err(_) => Err("Timed out waiting for dispatch".to_string()),
    }
}

async fn claim_and_set_up_ride(
    ctx: Arc<APIContext>,
    driver_id: String,
    ride_id: RideId,
    vc: VehicleCategory,
) -> Result<Json<AcceptedRideResp>, AppError> {
    match request_accept_decision(&ctx, &driver_id, &ride_id).await {
        Ok(AcceptOutcome::Failed) => Err(AppError::InternalError(
            "Could not record the accept, please retry".to_string(),
        )),
        Ok(AcceptOutcome::Won) => {
            info!(
                tag = "Ride Accepted",
                "✅✅Driver {} accepted ride request {}", driver_id, ride_id.0
            );
            // get requestedride from db
            let requested_ride =
                ctx.db.get_ride_request_by_id(&ride_id).await.map_err(
                    |err| {
                        tracing::error!(
                            tag = "accept_ride_request",
                            driver_id = %driver_id,
                            ride_id = %ride_id.0,
                            error = %err,
                            "DB error fetching ride request"
                        );
                        AppError::InternalError(err.to_string())
                    },
                )?;

            // check if ride request exist
            if requested_ride.is_none() {
                tracing::error!(
                    tag = "accept_ride_request",
                    driver_id = %driver_id,
                    ride_id = %ride_id.0,
                    "Ride request not found in DB"
                );
                return Err(AppError::NotFound(
                    "Ride request not found".to_string(),
                ));
            }

            let requested_ride = requested_ride.unwrap();

            let ride_search_result: RideSearchResult = ctx
                .redis
                .get_key(&ride_path_key_id(&ride_id.0))
                .await
                .map_err(|er| {
                    tracing::error!(
                        tag = "accept_ride_request",
                        driver_id = %driver_id,
                        ride_id = %ride_id.0,
                        error = %er,
                        "Redis error fetching ride search result"
                    );
                    AppError::InternalError(er.to_string())
                })?;

            // Extract (from -> to), polyline data from ride_search_result
            let (p, _dt, _dr, from, _) = match ride_search_result {
                Some(result) => result,
                None => {
                    tracing::error!(
                        tag = "accept_ride_request",
                        driver_id = %driver_id,
                        ride_id = %ride_id.0,
                        "Ride search result not found in Redis (key may have expired)"
                    );
                    return Err(AppError::InternalError(
                        "Ride search result not found in cache".to_string(),
                    ));
                }
            };

            // Driver->pickup leg persisted at offer time (see state_machine
            // get_eta ~L460), keyed by this driver so we read back THIS
            // driver's leg. Stored pickup->driver; reverse to driver->pickup so
            // the line ends at the pickup, matching p1's "ends at destination"
            // convention. Exposed to the customer as p2 for the approach-phase
            // marker; absence just omits the leg.
            let driver_to_pickup_polyline = ctx
                .redis
                .get_key::<Vec<(f64, f64)>>(
                    &crate::cache::keys::driver_to_pickup_path_key(
                        &ride_id,
                        &DriverId(driver_id.to_owned()),
                    ),
                )
                .await
                .ok()
                .flatten()
                .map(|mut line| {
                    line.reverse();
                    line
                });

            // Lock the pickup fare now that the matched driver is committed,
            // priced from this driver's approach leg. Carried on RideInfo and
            // read back at ride start, so it can also be surfaced to the rider.
            let pickup_fare = ctx
                .db
                .resolve_pickup_fare(
                    &vc,
                    requested_ride.estimated_distance_to_pickup,
                    requested_ride.estimated_duration_to_pickup,
                )
                .await;

            let ride_info = RideInfo {
                vehicle_category: vc,
                ride_id: ride_id.to_owned(),
                ride_status: RideRequestStatus::Accepted,
                ride_data: Some(RideData::Taxi {
                    pickup_location: (from.lat.0, from.lon.0).into(),
                    polyline: Some(p),
                    polyline_2: driver_to_pickup_polyline,
                }),
                estimated_pickup_time: Some(
                    requested_ride.estimated_duration_to_pickup.unwrap_or(0)
                        as f64,
                ),
                estimated_pickup_distance: Some(Meters(
                    requested_ride.estimated_distance_to_pickup.unwrap_or(0.0),
                )),
                created_at: TimeStamp(Utc::now()),
                pickup_fare: Some(pickup_fare),
            };
            set_ride_info(
                &ctx.redis,
                &DriverId(driver_id.to_owned()),
                &ride_info,
                &ctx.config.exp_ttl,
            )
            .await
            .map_err(|err| {
                tracing::error!(
                    tag = "accept_ride_request",
                    driver_id = %driver_id,
                    ride_id = %ride_id.0,
                    error = ?err,
                    "Failed to set ride info in Redis"
                );
                err
            })?;

            let (pickup_location, polyline, _polyline_2) = ride_info
                .ride_data
                .as_ref()
                .and_then(|ride_data| match ride_data {
                    RideData::Taxi {
                        pickup_location,
                        polyline,
                        polyline_2,
                    } => Some((
                        pickup_location.to_owned(),
                        polyline.clone(),
                        polyline_2.clone(),
                    )),
                    _ => None,
                })
                .ok_or_else(|| {
                    tracing::error!(
                        tag = "accept_ride_request",
                        driver_id = %driver_id,
                        ride_id = %ride_id.0,
                        "pickup_location or polyline missing from ride_data"
                    );
                    AppError::InternalError(
                        "pickup_location and polyline should not be empty"
                            .to_string(),
                    )
                })?;
            //TODO:: notify customer driver on the way

            track::ride_progressed(
                &ctx,
                &driver_id,
                &ride_id.0,
                Activity::ToPickup,
            )
            .await;
            crate::chat::lifecycle::ride_accepted(
                &ctx,
                &ride_id.0,
                &driver_id,
                &requested_ride.customer_id,
            )
            .await;

            crate::ride_display::publish::lifecycle(&ctx, &ride_id.0);

            let promotion = discount_on_accepted_ride(
                &ctx,
                &ride_id.0,
                requested_ride.fare,
            )
            .await;
            let chat_available = crate::chat::availability::chat_available(
                &ctx,
                &ride_id.0,
                crate::chat::availability::Counterpart::Rider,
                &requested_ride.customer_id,
            )
            .await;

            Ok(Json(AcceptedRideResp {
                pickup_location,
                polyline,
                pickup_fare,
                promotion,
                chat_available,
            }))
        }
        outcome => {
            // Refused, or dispatch has finished. Check whether THIS driver's
            // accept was already processed (idempotent retry due to mobile
            // network drop) vs a stale offer from a prior dispatch.
            let existing =
                ctx.db.get_ride_request_by_id(&ride_id).await.ok().flatten();

            if let Some(ride) = existing
                && ride.driver_id == driver_id
                && ride.request_status == RideRequestStatus::Accepted
            {
                tracing::info!(
                    tag = "accept_ride_request",
                    driver_id = %driver_id,
                    ride_id = %ride_id.0,
                    "Idempotent accept: ride already accepted by this driver"
                );
                // A no-op unless the first attempt's hook was lost.
                crate::chat::lifecycle::ride_accepted(
                    &ctx,
                    &ride_id.0,
                    &driver_id,
                    &ride.customer_id,
                )
                .await;
                return accepted_ride_from_cache(&ctx, &driver_id, &ride)
                    .await
                    .map(Json)
                    .ok_or_else(|| {
                        AppError::InternalError(
                            "Ride info not in cache for idempotent accept"
                                .to_string(),
                        )
                    });
            }

            tracing::warn!(
                tag = "accept_ride_request",
                driver_id = %driver_id,
                ride_id = %ride_id.0,
                outcome = ?outcome,
                status = 410,
                "Ride offer no longer active (timed out, cancelled, or already accepted)"
            );
            Err(AppError::Gone(
                "Ride offer is no longer available".to_string(),
            ))
        }
    }
}

/// What a driver's app needs to drive to a pickup it has already won, rebuilt
/// from the ride info cached at accept time. `None` when the cache has expired
/// or holds a different ride.
async fn accepted_ride_from_cache(
    ctx: &Arc<APIContext>,
    driver_id: &str,
    ride: &crate::schemas::ride_request::Model,
) -> Option<AcceptedRideResp> {
    let ride_info =
        get_ride_info(&ctx.redis, DriverId(driver_id.to_owned())).await?;
    if ride_info.ride_id.0 != ride.id {
        return None;
    }
    let pickup_fare = ride_info.pickup_fare.unwrap_or(0);
    let (pickup_location, polyline) = match ride_info.ride_data? {
        RideData::Taxi {
            pickup_location,
            polyline,
            ..
        } => (pickup_location, polyline),
        _ => return None,
    };
    let promotion = discount_on_accepted_ride(ctx, &ride.id, ride.fare).await;
    let chat_available = crate::chat::availability::chat_available(
        ctx,
        &ride.id,
        crate::chat::availability::Counterpart::Rider,
        &ride.customer_id,
    )
    .await;
    Some(AcceptedRideResp {
        pickup_location,
        polyline,
        pickup_fare,
        promotion,
        chat_available,
    })
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ActiveRideRole {
    Driver,
    Rider,
}

#[derive(Debug, Serialize)]
pub struct ActiveRide {
    pub ride_id: String,
    pub role: ActiveRideRole,
    /// `Searching` while dispatch is still looking for a driver, otherwise the
    /// ride's status (`Accepted`, `Arrived`, `Waitingforrider`, `Inprogress`).
    pub status: String,
    /// Absent while searching. With `ride_id` it is what the ride-details
    /// endpoint takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_id: Option<String>,
    /// For the driver, the same data the accept returns, so a driver whose
    /// accept response was lost can still drive to the pickup. Absent for
    /// riders, and when the cached ride info has expired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepted: Option<AcceptedRideResp>,
}

#[derive(Debug, Serialize)]
pub struct ActiveRideResp {
    /// `null` when the caller has no ride in progress.
    pub ride: Option<ActiveRide>,
}

/// `GET /api/rides/active`: the caller's current ride, for an app that lost
/// track of it (a lost accept response, a rider who closed the screen after a
/// 409, an app restart). Works for drivers and riders alike, and needs no ride
/// id, since a lost ride id is the problem being solved.
pub async fn get_active_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
) -> Result<Json<ActiveRideResp>, AppError> {
    let ride = ctx
        .db
        .find_active_ride(&caller_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    let Some(ride) = ride else {
        let searching = ctx.dispatch_api_manager.search_of_rider(&caller_id);
        return Ok(Json(ActiveRideResp {
            ride: searching.map(|ride_id| ActiveRide {
                ride_id,
                role: ActiveRideRole::Rider,
                status: "Searching".to_string(),
                driver_id: None,
                accepted: None,
            }),
        }));
    };

    let role = if ride.driver_id == caller_id {
        ActiveRideRole::Driver
    } else {
        ActiveRideRole::Rider
    };
    let accepted = if role == ActiveRideRole::Driver {
        accepted_ride_from_cache(&ctx, &caller_id, &ride).await
    } else {
        None
    };
    Ok(Json(ActiveRideResp {
        ride: Some(ActiveRide {
            ride_id: ride.id.clone(),
            role,
            status: ride.request_status.to_string(),
            driver_id: Some(ride.driver_id.clone()),
            accepted,
        }),
    }))
}

/// A ride's status as `GET /api/rides/{ride_id}/status` reports it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct RideStatusResp {
    pub ride_id: String,
    /// The caller's part in this ride.
    pub role: ActiveRideRole,
    /// `Searching` while dispatch is looking for a driver, `SearchEnded` when
    /// it stopped without one. Otherwise the stored status: `Accepted`,
    /// `Arrived`, `Waitingforrider`, `Inprogress`, `Completed` or `Canceled`
    /// (`Expired` and `Failed` exist in the schema but nothing writes them).
    pub status: String,
    /// For `Canceled`: `customer`, `driver` or `admin`. `null` otherwise.
    pub canceled_by: Option<String>,
}

/// `GET /api/rides/{ride_id}/status`: how a ride stands or how it ended, for
/// either participant. 404 means no driver was ever offered the ride and the
/// search is over (or the id is wrong): there was never a ride to end. An app that missed events while it was away calls this
/// for the ride it had on screen to tell a finished trip (rating screen) from
/// a cancel. Ride-details can't: it only finds `Accepted` rides.
pub async fn get_ride_status(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
    Path(ride_id): Path<RideId>,
) -> Result<Json<RideStatusResp>, AppError> {
    let searcher = ctx.dispatch_api_manager.rider_of(&ride_id.0);
    let Some(ride) = ctx.db.get_ride_request_by_id(&ride_id).await? else {
        // Dispatch writes the row when it first offers the ride to a driver,
        // so a search that hasn't reached anyone yet has none.
        return match searcher {
            Some(rider) if rider == caller_id => Ok(Json(RideStatusResp {
                ride_id: ride_id.0,
                role: ActiveRideRole::Rider,
                status: "Searching".to_string(),
                canceled_by: None,
            })),
            _ => Err(AppError::NotFound("No such ride".to_string())),
        };
    };
    let searching = searcher.is_some();
    let status = ride_status_of(&caller_id, &ride, searching);
    if status.is_none() {
        tracing::warn!(
            tag = "ride_status_forbidden",
            caller_id = %caller_id,
            ride_id = %ride.id,
            "Ride status requested by someone not on the ride"
        );
    }
    status.map(Json).ok_or_else(|| {
        AppError::Forbidden("Not a participant of this ride".to_string())
    })
}

/// `None` when the caller isn't on the ride. `searching` is whether dispatch
/// still holds the search, which is what tells a live `New` row from one
/// whose search ended without a driver.
fn ride_status_of(
    caller_id: &str,
    ride: &crate::schemas::ride_request::Model,
    searching: bool,
) -> Option<RideStatusResp> {
    if !is_ride_participant(caller_id, ride) {
        return None;
    }
    let role = if caller_id == ride.driver_id {
        ActiveRideRole::Driver
    } else {
        ActiveRideRole::Rider
    };
    let status = match ride.request_status {
        RideRequestStatus::New if searching => "Searching".to_string(),
        RideRequestStatus::New => "SearchEnded".to_string(),
        ref other => other.to_string(),
    };
    let canceled_by = (ride.request_status == RideRequestStatus::Canceled)
        .then(|| ride.canceled_by.clone())
        .flatten();
    Some(RideStatusResp {
        ride_id: ride.id.clone(),
        role,
        status,
        canceled_by,
    })
}

/// The discount on a ride a driver has just accepted, or `None` for the
/// ordinary full-price ride.
///
/// Never returns an error. A driver has already committed to this trip by the
/// time this runs, and failing the accept because a discount could not be
/// priced would cost a real ride to protect a marketing figure. On failure the
/// driver simply sees no discount, which is the safe direction: they collect
/// the full fare and the settlement still credits them correctly.
async fn discount_on_accepted_ride(
    ctx: &Arc<APIContext>,
    ride_id: &str,
    agreed_fare: rust_decimal::Decimal,
) -> Option<DriverFareSplit> {
    if !ctx.config.promotions_enabled {
        return None;
    }

    ctx.db
        .driver_fare_split(
            ride_id,
            agreed_fare.trunc().to_i64().unwrap_or_default(),
            true,
            ctx.config.promotion_variance_tolerance_percent,
        )
        .await
        .inspect_err(|err| {
            tracing::error!(
                tag = "driver_fare_split",
                ride_id = %ride_id,
                error = ?err,
                "Could not price the discount for an accepted ride"
            );
        })
        .ok()
        // Only attach it when it says something the fare alone does not.
        .filter(DriverFareSplit::is_discounted)
}

/// GET /api/rides/{ride_id}/driver-fare-breakdown
///
/// What the driver should collect in cash and what they will earn. This is the
/// authority for the "collect cash" screen: the offer payload can be stale by
/// the time the trip ends, because adding a stop reprices the ride and moves
/// both numbers.
///
/// Answers for every ride, discounted or not, so the driver app renders one
/// layout and never has to decide what a missing discount means.
pub async fn get_driver_fare_breakdown(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
    Path(ride_id): Path<RideId>,
) -> Result<Json<DriverFareSplit>, AppError> {
    let ride_request = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .ok_or_else(|| {
            AppError::NotFound("Ride request not found".to_string())
        })?;

    // Driver-only, not merely participant-only: `you_earn` is the driver's
    // income and the rider has no business reading it. The rider's view of the
    // same discount is on their own ride-details endpoint.
    if ride_request.driver_id != caller_id {
        return Err(AppError::Unauthorized(
            "Only the driver on this ride can read its fare breakdown"
                .to_string(),
        ));
    }

    let split = ctx
        .db
        .driver_fare_split(
            &ride_id.0,
            ride_request.fare.trunc().to_i64().unwrap_or_default(),
            ctx.config.promotions_enabled,
            ctx.config.promotion_variance_tolerance_percent,
        )
        .await?;

    Ok(Json(split))
}

/// GET /api/rides/{ride_id}/rider-fare-breakdown
///
/// What the rider owes, and the discount that got them there. The rider's
/// counterpart to `driver-fare-breakdown`, and deliberately backed by the same
/// query: the fare snapshots behind `/fare` and `/fare/history` describe how
/// the fare was *computed* and settlement never writes to them, so they cannot
/// answer who pays it.
///
/// This is what the rating screen reads. It is the last number a rider sees
/// for the ride, it is the one they hand cash against, and the driver is now
/// reading the same arithmetic from the endpoint above.
///
/// Answers for every ride, discounted or not, so the app renders one layout.
pub async fn get_rider_fare_breakdown(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
    Path(ride_id): Path<RideId>,
) -> Result<Json<RiderFareBreakdown>, AppError> {
    let ride_request = ctx
        .db
        .get_ride_request_by_id(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .ok_or_else(|| {
            AppError::NotFound("Ride request not found".to_string())
        })?;

    // Rider-only, mirroring the driver route. Their own fare is theirs to
    // read; the driver's earnings are not, and the two are different fields on
    // the same underlying split.
    if ride_request.customer_id != caller_id {
        return Err(AppError::Unauthorized(
            "Only the rider on this ride can read its fare breakdown"
                .to_string(),
        ));
    }

    let split = ctx
        .db
        .driver_fare_split(
            &ride_id.0,
            ride_request.fare.trunc().to_i64().unwrap_or_default(),
            ctx.config.promotions_enabled,
            ctx.config.promotion_variance_tolerance_percent,
        )
        .await?;

    Ok(Json(RiderFareBreakdown::from(split)))
}

#[derive(Debug, Deserialize)]
pub struct AcceptedRideData {
    pub ride_id: RideId,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct GetAcceptedRideByDriverResp {
    pub id: String,
    pub driver_id: DriverId,
    pub customer_id: String,
    /// The FULL, undiscounted fare, and it stays that way: the driver app
    /// reads this same field, and D1 says a promotion never reduces what the
    /// driver is paid. Rider-facing surfaces must render `promotion`
    /// (below) when it is present rather than this.
    pub fare: sea_orm::prelude::Decimal,
    /// Present only while a promotion is reserved (or settled) against this
    /// ride. `discounted_fare` is what the RIDER pays; the gap is funded by
    /// the platform, not taken off the driver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promotion: Option<AppliedPromotion>,
    pub request_status: RideRequestStatus,
    pub estimated_distance_to_pickup: Option<f64>,
    pub estimated_duration_to_pickup: Option<i32>,
    pub estimated_distance: Option<f64>,
    pub estimated_duration: Option<i32>,
    pub search_request_valid_till: Option<chrono::DateTime<Utc>>,
    pub start_time: Option<OffsetDateTime>,
    pub created_at: chrono::DateTime<Utc>,
    pub message: Option<String>,
    pub otp: Option<String>,
    pub from: Option<location::Model>,
    pub to: Option<location::Model>,
    /// Intermediate stops in visit order; empty for direct rides.
    #[serde(default)]
    pub stops: Vec<location::Model>,
    // From profile
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub face_image_id: Option<String>,
    pub email: String,
    pub phone: String,
    pub verified: Option<bool>,
    pub is_new: Option<bool>,
    // From vehicle
    pub plate_number: Option<String>,
    pub vehicle_type: Option<String>,
    pub color: Option<String>,
    pub rating: Option<f64>,
    pub total_ratings: Option<i32>,
    pub p1: Option<Vec<(f64, f64)>>,
    pub p2: Option<Vec<(f64, f64)>>,
    /// Whether the CALLER is offered in-ride chat on this ride: the other
    /// participant's app must support it (see `chat::availability`).
    pub chat_available: bool,
}
/// Whether `caller_id` is the rider or the driver on `ride`.
fn is_ride_participant(
    caller_id: &str,
    ride: &crate::schemas::ride_request::Model,
) -> bool {
    caller_id == ride.customer_id || caller_id == ride.driver_id
}

pub async fn get_accepted_ride_by_driver(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(caller_id): Extension<String>,
    Path((ride_id, _driver_id)): Path<(RideId, DriverId)>,
) -> Result<Response<GetAcceptedRideByDriverResp>, AppError> {
    let ride_data_resp =
        ctx.db.get_current_ride_info(ride_id).await.map_err(|err| {
            AppError::InternalError(format!(
                "Error geting Ride info data: {:?}",
                err
            ))
        })?;
    // If ride_data is Some, get driver info
    if let Some(ride_data) = ride_data_resp? {
        // This response carries the driver's decrypted phone and email, so it
        // is only for the two people on the ride. Checked before anything is
        // looked up or decrypted.
        if !is_ride_participant(&caller_id, &ride_data.0) {
            tracing::warn!(
                tag = "ride_details_forbidden",
                caller_id = %caller_id,
                ride_id = %ride_data.0.id,
                "Ride details requested by someone not on the ride"
            );
            return Err(AppError::Forbidden(
                "Not a participant of this ride".to_string(),
            ));
        }
        let driver_id = DriverId(ride_data.0.driver_id.to_owned());
        let driver_info = ctx
            .db
            .get_driver_profile_and_rating(driver_id.to_owned())
            .await
            .map_err(|err| {
                AppError::InternalError(format!(
                    "Error geting Driver info data: {:?}",
                    err
                ))
            })?;

        info!(
            tag = "Accepted Ride Data",
            "Ride data: {:?}, Driver info: {:?}", ride_data, driver_info
        );

        //get ride_info and driver info from redis
        let ride_info_redis =
            get_ride_info(&ctx.redis, driver_id).await.ok_or_else(|| {
                AppError::InternalError(
                    "Failed to get ride info from redis".to_string(),
                )
            })?;

        let (ride_model, from, to, stops, driver_bundle) =
            match (Some(ride_data), driver_info) {
                (Some((ride_model, from, to, stops)), Some(driver_bundle)) => {
                    (ride_model, from, to, stops, driver_bundle)
                }
                _ => {
                    return Err(AppError::NotFound(
                        "Ride or driver data not found".to_string(),
                    ));
                }
            };

        // Use the per-record encrypted_key blob (stored at registration time)
        // so kms:Decrypt recovers the correct data key after any restart.
        let buffer = decrypt_data(&DecryptingRecord {
            ciphertext: &driver_bundle.contact_data,
            nonce: &driver_bundle.nonce,
            key_id: String::new(),
            encrypted_key: &driver_bundle.encrypted_key,
        })
        .await
        .map_err(|error| AppError::InternalError(error.to_string()))?;

        let contact = deserialize_data_from_slice(&buffer)
            .map_err(|error| AppError::InternalError(error.to_string()))?;

        // A discount reserved at booking has to keep showing for the whole
        // ride, not just on the booking sheet. `ride_requests.fare` above is
        // the full price (the driver reads it), and the `ride` row does not
        // carry the discount until settlement at completion — so mid-ride the
        // reservation is the only place the rider's real fare can come from.
        let promotion = if ctx.config.promotions_enabled {
            ctx.db
                .find_reservation_for_ride(&ride_model.id)
                .await
                .unwrap_or_else(|err| {
                    // A discount is not worth failing the ride screen over;
                    // the rider sees full price, which is the safe direction.
                    tracing::error!(
                        tag = "promotion_lookup_failed",
                        ride_id = %ride_model.id,
                        error = ?err,
                        "Could not load the reservation for an accepted ride"
                    );
                    None
                })
                .map(|redemption| {
                    // Settled rides carry the final figure; in-flight ones
                    // only have the estimate reserved at booking.
                    let discount = redemption
                        .final_discount
                        .unwrap_or(redemption.estimated_discount);
                    AppliedPromotion {
                        promotion_id: redemption.promotion_id,
                        discount_amount: discount,
                        discounted_fare: (ride_model.fare
                            - rust_decimal::Decimal::from(discount))
                        .trunc()
                        .to_i64()
                        .unwrap_or_default(),
                    }
                })
        } else {
            None
        };

        // Relative to the caller: the rider is offered chat when the driver's
        // app supports it, and the other way round. Only until pickup.
        let counterpart = if !RideRequestStatus::BEFORE_PICKUP
            .contains(&ride_model.request_status)
        {
            None
        } else if caller_id == ride_model.customer_id {
            Some((
                crate::chat::availability::Counterpart::Driver,
                ride_model.driver_id.clone(),
            ))
        } else if caller_id == ride_model.driver_id {
            Some((
                crate::chat::availability::Counterpart::Rider,
                ride_model.customer_id.clone(),
            ))
        } else {
            None
        };
        let chat_available = match counterpart {
            Some((side, id)) => {
                crate::chat::availability::chat_available(
                    &ctx,
                    &ride_model.id,
                    side,
                    &id,
                )
                .await
            }
            None => false,
        };

        let res = GetAcceptedRideByDriverResp {
            id: ride_model.id,
            driver_id: DriverId(ride_model.driver_id),
            customer_id: ride_model.customer_id,
            fare: ride_model.fare,
            promotion,
            request_status: ride_model.request_status,
            estimated_distance_to_pickup: ride_model
                .estimated_distance_to_pickup,
            estimated_duration_to_pickup: ride_model
                .estimated_duration_to_pickup,
            estimated_distance: ride_model.estimated_distance,
            estimated_duration: ride_model.estimated_duration,
            search_request_valid_till: ride_model.search_request_valid_till,
            start_time: ride_model.start_time,
            created_at: ride_model.created_at,
            message: ride_model.message,
            otp: ride_model.otp,
            from,
            to,
            stops,
            first_name: driver_bundle.first_name,
            last_name: driver_bundle.last_name,
            face_image_id: driver_bundle.face_image_id,
            verified: driver_bundle.verified,
            is_new: driver_bundle.is_new,
            email: contact.email,
            phone: contact.phone,
            plate_number: driver_bundle.plate_number,
            vehicle_type: driver_bundle.vehicle_type,
            color: driver_bundle.color,
            rating: driver_bundle.rating,
            total_ratings: driver_bundle.total_ratings,
            p1: ride_info_redis.ride_data.as_ref().and_then(|ride_data| {
                match ride_data {
                    RideData::Taxi { polyline, .. } => polyline.clone(),
                    _ => None,
                }
            }),
            p2: ride_info_redis.ride_data.as_ref().and_then(|ride_data| {
                match ride_data {
                    RideData::Taxi { polyline_2, .. } => polyline_2.clone(),
                    _ => None,
                }
            }),
            chat_available,
        };
        Ok(Response::OK(res))
    } else {
        Err(AppError::NotFound("Ride not found".to_string()))
    }
}

#[derive(Debug, Deserialize)]
pub struct DriverArrived {
    pub msg: Option<String>,
    pub ride_id: RideId,
    pub at_location: GeoPoint,
    pub arrived_at: i64,
}

//When driver arrives at pickup location
//Notify Customer driver arrived.
pub async fn driver_arrived_at_pickup_location(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(body): Json<DriverArrived>,
) -> Result<Response<serde_json::Value>, (StatusCode, AppError)> {
    let now = Utc::now().timestamp_millis();
    let ride =
        ctx.db.get_ride_request_by_id(&body.ride_id).await.map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                AppError::InternalError(err.to_string()),
            )
        })?;
    if let Some(ride) = ride {
        if body.arrived_at > now + 1000 {
            return Err((
                StatusCode::BAD_REQUEST,
                AppError::InternalError(
                    "Invalid arrived_at: future timestamp".to_string(),
                ),
            ));
        }
        if ride.driver_id != driver_id {
            return Err((
                StatusCode::FORBIDDEN,
                AppError::Forbidden("Not this ride's driver".to_string()),
            ));
        }
        // Server time, not `arrived_at`: the device clock decides nothing.
        if RideRequestStatus::ON_TRIP.contains(&ride.request_status) {
            track::ride_progressed(
                &ctx,
                &driver_id,
                &ride.id,
                Activity::WaitingAtPickup,
            )
            .await;
        }

        crate::ride_display::publish::driver_arrived(&ctx, &ride.id).await;

        let ride_arrived_event = DriverArrivedEvent {
            event_id: ulid_string(),
            timestamp: now,
            event_type: "DriverArrivedEvent".to_string(),
            ride_id: ride.id.to_string(),
            driver_id: driver_id.to_owned(),
            rider_id: ride.customer_id.to_owned(),
            priority: 1,
            ack_required: false,
            event_payload: DriverArrivedEventPayload {
                driver_arrived: DriverArrivedPayload {
                    arrival_location: GeoLocation {
                        latitude: body.at_location.lat.0,
                        longitude: body.at_location.lon.0,
                        address: "null".to_string(),
                        place_id: "null".to_string(),
                    },
                    actual_arrival_time: body.arrived_at,
                    wait_time_seconds: 0,
                },
            },
        };
        let events_manager =
            redis_store::events::EventsManger::new(RIDE_EVENTS_STREAM);
        events_manager
            .publish_event(Some(&ride_arrived_event), &ctx.redis)
            .await
            .map_err(|err| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    AppError::InternalError(format!(
                        "Failed to publish driver arrived event: {:?}",
                        err
                    )),
                )
            })?;

        let driver_display_name =
            ctx.db.get_driver_display_name(&driver_id).await;

        // Notify the rider that their driver has arrived
        let customer_id = ride.customer_id.clone();
        crate::notif::spawn_notify(
            ctx.db.clone(),
            ctx.notif.clone(),
            customer_id.clone(),
            move |b| {
                b.title("Your driver has arrived! 🚗")
                    .message(format!(
                        "{} is waiting at your pickup location.",
                        driver_display_name
                    ))
                    .android_channel("on-driver-arrival")
                    .android_color("#ed1380")
                    .android_tag(format!("driver-arrival-{}", customer_id))
                    .click_action("OPEN_RIDE_TRACKING")
                    .high_priority()
                    .content_available()
            },
        );

        Ok(Response::OK(
            serde_json::json!({ "arrived_at": body.arrived_at }),
        ))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            AppError::NotFound("Ride not found".to_string()),
        ))
    }
}

#[derive(Debug, Deserialize)]
pub struct EndRideBody {
    pub ride_path_id: String,
    pub geo_point: GeoPoint,
}

pub async fn end_ride(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(ride_id): Path<RideId>,
    Json(body): Json<EndRideBody>,
) -> Result<StatusCode, AppError> {
    // get ride data from database
    let ride = ctx
        .db
        .ride_exist(&ride_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    if let Some(ride) = ride {
        if ride.driver_id != driver_id {
            return Err(AppError::Forbidden(
                "Not this ride's driver".to_string(),
            ));
        }
        let first_completion = ctx
            .db
            .complete_ride(&ride_id, &driver_id)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
        // A retry of a ride this driver already completed still answers 200
        // and re-runs the idempotent clean-up below, in case the first attempt
        // died part-way. Anything that counts or bills only runs once.
        if !first_completion && ride.status != "Completed" {
            return Err(AppError::Conflict(
                "Ride is not in progress".to_string(),
            ));
        }

        // Settle any discount before anything reads the fare. This splits
        // `ride.fare` into what the rider pays and what the driver earns, and
        // books the difference as a credit against the driver's subscription.
        // Idempotent, so an app retry of end_ride cannot credit twice.
        //
        // Best-effort: a settlement failure must not block the driver from
        // ending a completed trip. The reaper retries, and until it succeeds
        // the ride simply stays at full price — which errs toward the driver,
        // never against them.
        let settlement = if ctx.config.promotions_enabled {
            match ctx
                .db
                .settle_redemption(
                    &ride_id.0,
                    ctx.config.promotion_variance_tolerance_percent,
                )
                .await
            {
                Ok(settlement) => settlement,
                Err(err) => {
                    tracing::error!(
                        tag = "promotion_settlement",
                        ride_id = %ride_id.0,
                        error = ?err,
                        "Failed to settle promotion; reaper will retry"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(settlement) = &settlement {
            tracing::info!(
                tag = "promotion_settled",
                ride_id = %ride_id.0,
                promotion_id = %settlement.promotion_id,
                redemption_id = %settlement.redemption_id,
                original_fare = settlement.original_fare,
                final_fare = settlement.final_fare,
                discount = settlement.discount,
                variance_clamped = settlement.variance_clamped,
                "Promotion settled"
            );
            if settlement.variance_clamped {
                // The fare moved further after booking than the tolerance
                // allows. Worth looking at: it is either a genuine long detour
                // or a fare bug, and the second kind drains campaign budgets.
                tracing::warn!(
                    tag = "promotion_variance_clamped",
                    ride_id = %ride_id.0,
                    promotion_id = %settlement.promotion_id,
                    "Discount clamped to reserved estimate after fare moved"
                );
            }
            // F5: the offer reached past what this fare could absorb. The
            // campaign is only charged what it actually gave, so the budget is
            // right — but a campaign that keeps landing here is priced for
            // rides it is not getting, and that is invisible from spend alone.
            if settlement.fare_clamped_remainder > 0 {
                tracing::warn!(
                    tag = "promotion_fare_clamped",
                    ride_id = %ride_id.0,
                    promotion_id = %settlement.promotion_id,
                    subtotal = settlement.original_fare,
                    discount_given = settlement.discount,
                    remainder = settlement.fare_clamped_remainder,
                    "Discount exceeded the fare; the excess was not spendable"
                );
            }
        }

        if first_completion {
            ctx.db
                .update_driver_stats_total_rides(driver_id.to_owned(), &1)
                .await
                .map_err(|err| AppError::InternalError(err.to_string()))?;
        }
        let mut location_points_for_rides = get_on_going_ride_coordinates(
            &ctx.redis,
            &DriverId(driver_id.to_owned()),
            &ride_id,
            &20,
        )
        .await
        .map_err(|err| {
            AppError::InternalError(format!(
                "Failed to get ride coordinates: {:?}",
                err
            ))
        })?;

        ride_clean_up(
            &ctx.redis,
            &DriverId(driver_id.to_owned()),
            &ride_id,
            &body.ride_path_id,
        )
        .await?;

        // Back into the dispatch pool (confirm_driver took them out at
        // acceptance), unless they asked to go offline during the ride.
        track::ride_ended(
            &ctx,
            &ride.driver_id,
            &ride_id.0,
            RideOutcome::Completed,
        )
        .await;
        crate::chat::lifecycle::ride_ended(&ctx, &ride_id.0).await;
        crate::ride_display::publish::lifecycle(&ctx, &ride_id.0);

        // On a retry the recorded route was already written and its points
        // cleared, so sending again would overwrite it with the end point
        // alone — unless the first attempt died before getting this far.
        if first_completion || !location_points_for_rides.is_empty() {
            location_points_for_rides.push(body.geo_point);
            ctx.r_tx
            .send((
                ride_id.to_owned(),
                DriverId(driver_id),
                location_points_for_rides,
            ))
            .await
            .map_err(|err| {
                AppError::InternalError(format!(
                    "Failed to send ride coordinates to process_on_going_ride_coordinates: {:?}",
                    err
                ))
            })?;
        }
        let ride_end_event = RideEndEvent {
            event_id: ulid_string(),
            timestamp: Utc::now().timestamp_millis(),
            event_type: "RideEndEvent".to_string(),
            ride_id: ride.id,
            driver_id: ride.driver_id,
            rider_id: ride.customer_id,
            priority: 1,
            ack_required: true,
            event_payload: RideEndEventPayload {
                ride_end: RideEndPayload {
                    end_location: GeoLocation {
                        latitude: body.geo_point.lat.0,
                        longitude: body.geo_point.lon.0,
                        address: "null".to_string(),
                        place_id: "null".to_string(),
                    },
                    distance_km: ride.traveled_distance,
                    duration_seconds: 0, //TODO: calculate duration
                    // `ride` was loaded BEFORE settlement rewrote the fare
                    // columns, so take the split from the settlement result
                    // when there was one. Rider sees final, driver sees
                    // original — the notification service fans this out to
                    // both apps, so both numbers have to travel with it.
                    final_fare: settlement
                        .as_ref()
                        .map(|s| s.final_fare as f64)
                        .unwrap_or_else(|| {
                            ride.fare
                                .map(|f| f.to_f64().unwrap_or(0.0))
                                .unwrap_or(0.0)
                        }),
                    original_fare: settlement
                        .as_ref()
                        .map(|s| s.original_fare as f64)
                        .unwrap_or_else(|| {
                            ride.fare
                                .map(|f| f.to_f64().unwrap_or(0.0))
                                .unwrap_or(0.0)
                        }),
                    discount_amount: settlement
                        .as_ref()
                        .map(|s| s.discount as f64)
                        .unwrap_or(0.0),
                    rider_rating: None,
                    driver_rating: None,
                },
            },
        };
        let events_manager =
            redis_store::events::EventsManger::new(RIDE_EVENTS_STREAM);
        events_manager
            .publish_event(Some(&ride_end_event), &ctx.redis)
            .await
            .map_err(|err| {
            AppError::InternalError(format!(
                "Failed to publish ride end event: {:?}",
                err
            ))
        })?;
        Ok(StatusCode::OK)
    } else {
        Ok(StatusCode::NOT_FOUND)
    }
}

type RideParams = (
    Arc<APIContext>,
    DriverId,
    DriverLocationUpdate,
    Vec<DriverLocationUpdate>,
    Option<DriverLocationIfo>,
    Vec<VehicleCategory>,
);

/// Distance-to-pickup thresholds (meters) for customer proximity notifications.
const PICKUP_ARRIVED_THRESHOLD_M: f64 = 50.0;
const PICKUP_ARRIVING_THRESHOLD_M: f64 = 300.0;
/// Fixes with a worse (larger) accuracy radius than this can't advance the
/// notification state — it's a forward-only ratchet, so one noisy fix would
/// otherwise fire a false "driver arrived" push for good.
const PICKUP_NOTIFICATION_MAX_ACCURACY_M: f64 = 50.0;

fn next_notification_state(
    ride_status: Option<&RideRequestStatus>,
    current: Option<RideNotificationState>,
    distance_to_pickup: Option<Meters>,
) -> (Option<f64>, Option<RideNotificationState>) {
    let Some(RideRequestStatus::Accepted) = ride_status else {
        return (None, None);
    };
    let current = current.unwrap_or(RideNotificationState::Idle);
    let Some(distance) = distance_to_pickup else {
        return (None, Some(current));
    };

    let target = match distance.0 {
        d if d <= PICKUP_ARRIVED_THRESHOLD_M => {
            RideNotificationState::DriverArrived
        }
        d if d <= PICKUP_ARRIVING_THRESHOLD_M => {
            RideNotificationState::DriverArriving
        }
        _ => RideNotificationState::DriverOnTheWay,
    };

    // Notification state only moves forward.
    (Some(distance.0), Some(target.max(current)))
}

/// Processes the ride coordinates and updates the driver location info in Redis.
async fn process_ride_coordinates(params: RideParams) -> Result<(), AppError> {
    let (
        ctx,
        driver_id,
        current_driver_location,
        driver_new_locations,
        driver_location_info,
        categories,
    ) = params;
    let vehicle_category = *categories.first().ok_or_else(|| {
        AppError::NotFound("Driver has no vehicle categories set".to_string())
    })?;
    // get ride info
    let ride_info = get_ride_info(&ctx.redis, driver_id.clone()).await;

    let ride_id = ride_info.as_ref().map(|info| info.ride_id.clone());

    let ride_status = ride_info.as_ref().map(|info| info.ride_status);

    let ride_data =
        ride_info.as_ref().map(|info| info.ride_data.clone()).and_then(|r| r);

    let distance_notification_status = driver_location_info
        .as_ref()
        .map(|info| info.ride_notification_state)
        .and_then(|r| r);

    let ride_polyline =
        ride_data.as_ref().and_then(|ride_data| match ride_data {
            RideData::Taxi { polyline, .. } => polyline.clone(),
            _ => None,
        });

    let pickup_location = ride_data.as_ref().map(|ride_data| match ride_data {
        RideData::Taxi {
            pickup_location, ..
        }
        | RideData::Ridepooling {
            pickup_location, ..
        } => *pickup_location,
    });

    let driver_last_recorded_location =
        driver_location_info.as_ref().map(|info| info.position_info.clone());

    // Every fix of a trip in progress, before the map filter drops the ones
    // standing still: a driver stopped off the route is what matters most.
    let deviation_fixes: Vec<route_deviation::Fix> =
        if let Some(RideRequestStatus::Inprogress) = ride_status.as_ref() {
            let fixes = if driver_new_locations.is_empty() {
                std::slice::from_ref(&current_driver_location)
            } else {
                driver_new_locations.as_slice()
            };
            fixes
                .iter()
                .map(|l| route_deviation::Fix {
                    at: l.timestamp.0,
                    pos: (l.lat_lng.lon.0, l.lat_lng.lat.0),
                    accuracy_m: l.accuracy.map(|a| a.0),
                })
                .collect()
        } else {
            Vec::new()
        };

    let location =
        if let Some(RideRequestStatus::Inprogress) = ride_status.as_ref() {
            filter_locations_based_on_accuracy(
                LocationFilterConfig {
                    min_accuracy: AccuracyThreshold(50.0),
                    min_distance: 10.0,
                },
                driver_new_locations,
                driver_last_recorded_location.as_ref(),
            )
        } else {
            driver_new_locations
        };

    let heading = heading_after(
        driver_last_recorded_location.as_ref(),
        &current_driver_location.lat_lng,
    );

    let position_info = DriverLocation {
        timestamp: current_driver_location.timestamp,
        location: current_driver_location.lat_lng,
        driver_id: driver_id.clone(),
        vehicle_category,
        distance: current_driver_location.distance,
        received_at: Some(Utc::now()),
        accuracy_m: current_driver_location.accuracy.map(|a| a.0),
        heading,
    };

    let accuracy_ok = current_driver_location
        .accuracy
        .map(|a| a.0 <= PICKUP_NOTIFICATION_MAX_ACCURACY_M)
        .unwrap_or(true);

    let distance_to_pickup = if accuracy_ok {
        pickup_location
            .map(|pickup| {
                // pickup_location is stored as Point::new(lat, lon), while
                // Haversine expects (x = lon, y = lat) — swap on both sides.
                Meters(Haversine::distance(
                    Point::new(
                        current_driver_location.lat_lng.lon.0,
                        current_driver_location.lat_lng.lat.0,
                    ),
                    Point::new(pickup.y(), pickup.x()),
                ))
            })
            // Fall back to the app-reported distance only when no pickup
            // location is cached for the ride.
            .or(current_driver_location.distance)
    } else {
        None
    };

    let (dst, r_status) = next_notification_state(
        ride_status.as_ref(),
        distance_notification_status,
        distance_to_pickup,
    );

    #[allow(clippy::type_complexity)]
    let mut job_tasks: Vec<
        Pin<Box<dyn Future<Output = Result<(), AppError>> + Send>>,
    > = Vec::new();

    // If there's no ongoing ride or ride_status === RequestStatus::New, just update the location and return
    if ride_id.is_none() || ride_status == Some(RideRequestStatus::New) {
        // Fan-out location to any additional categories the driver is registered for.
        for &cat in categories.iter() {
            ctx.tx
                .send(DriverLocationEvent {
                    location_profile: LocationProfile {
                        vehicle_category: cat,
                        created_at: TimeStamp(Utc::now()),
                    },
                    latitude: current_driver_location.lat_lng.lat,
                    longitude: current_driver_location.lat_lng.lon,
                    timestamp: current_driver_location.timestamp,
                    driver_id: driver_id.clone(),
                })
                .await
                .map_err(|err| {
                    AppError::InternalError(format!(
                        "Sending category location to drainer failed: {:?}",
                        err
                    ))
                })?;
        }
        let async_job = async {
            set_driver_location_info(
                &ctx.redis,
                driver_location_info_key(driver_id.to_owned()),
                &position_info,
                &None,
                &None,
                &None,
                &ctx.config.exp_ttl,
            )
            .await?;
            Ok::<(), AppError>(())
        };
        job_tasks.push(Box::pin(async_job));

        join_all(job_tasks)
            .await
            .into_iter()
            .try_for_each(Result::from)
            .map_err(|err| {
                error_span!("Error processing job tasks", error = %err);
                AppError::InternalError(format!(
                    "Failed to process job tasks: {:?}",
                    err
                ))
            })?;

        return Ok(());
    }

    tracing::info_span!(
        "INPROGESS RIDE STATUS",
        location = ?location,
        driver_id = %driver_id.0,
        ride_id = ?ride_id,
        ride_status = ?ride_status,
        distance_notification_state = ?distance_notification_status,
        vehicle_category = ?vehicle_category,
    )
    .in_scope(|| {
        tracing::info!("RIDE STATUS: {:?}", ride_status);
    });

    let update_driver_location_info = async {
        set_driver_location_info(
            &ctx.redis,
            driver_location_info_key(driver_id.to_owned()),
            &position_info,
            &ride_status.clone(),
            &r_status,
            &dst.map(Meters),
            &ctx.config.exp_ttl,
        )
        .await?;
        Ok::<(), AppError>(())
    };

    job_tasks.push(Box::pin(update_driver_location_info));

    if let Some(info) = ride_info.as_ref() {
        crate::ride_display::publish::tracking_tick(&ctx, info, &position_info)
            .await;
    }

    // Notify the customer as the driver closes in on the pickup point. The
    // state is a forward-only ratchet, so a strict increase fires each
    // proximity push at most once per ride; Idle -> DriverOnTheWay stays
    // silent (the customer already knows the ride was accepted).
    let prev_notification_state =
        distance_notification_status.unwrap_or(RideNotificationState::Idle);
    if let (Some(ride_id), Some(new_state)) = (ride_id.as_ref(), r_status)
        && new_state > prev_notification_state
        && new_state >= RideNotificationState::DriverArriving
    {
        let ctx_clone = ctx.clone();
        let driver_id_clone = driver_id.clone();
        let ride_id_clone = ride_id.clone();
        let notify_customer = async move {
            let ride = match ctx_clone
                .db
                .get_ride_request_by_id(&ride_id_clone)
                .await
            {
                Ok(Some(ride)) => ride,
                Ok(None) => return Ok(()),
                // A failed push must not fail the location update.
                Err(err) => {
                    tracing::warn!(
                        "Failed to load ride {} for proximity notification: {:?}",
                        ride_id_clone.0,
                        err
                    );
                    return Ok(());
                }
            };
            let driver_display_name =
                ctx_clone.db.get_driver_display_name(&driver_id_clone.0).await;
            let customer_id = ride.customer_id.clone();
            crate::notif::spawn_notify(
                ctx_clone.db.clone(),
                ctx_clone.notif.clone(),
                customer_id.clone(),
                move |b| {
                    let b = if new_state == RideNotificationState::DriverArrived
                    {
                        b.title("Your driver has arrived! 🚗").message(format!(
                            "{} is waiting at your pickup location.",
                            driver_display_name
                        ))
                    } else {
                        b.title("Your driver is almost there! 🚗").message(
                            format!(
                                "{} is arriving at your pickup location.",
                                driver_display_name
                            ),
                        )
                    };
                    // Same tag as the manual arrived endpoint so a later
                    // "arrived" push replaces this one on the device.
                    b.android_channel("on-driver-arrival")
                        .android_color("#ed1380")
                        .android_tag(format!("driver-arrival-{}", customer_id))
                        .click_action("OPEN_RIDE_TRACKING")
                        .high_priority()
                        .content_available()
                },
            );
            Ok::<(), AppError>(())
        };
        job_tasks.push(Box::pin(notify_customer));
    }

    // Stream the newest fix to rider app for map ui: the notification
    // service subscribes to this channel and fans it out to the rider's
    // WatchDriverLocationChanges gRPC stream by ride_id.
    if let (Some(ride_id), Some(status)) =
        (ride_id.as_ref(), ride_status.as_ref())
        && matches!(
            status,
            RideRequestStatus::Accepted
                | RideRequestStatus::Arrived
                | RideRequestStatus::Inprogress
        )
    {
        let bearing = driver_last_recorded_location
            .as_ref()
            .map(|last| {
                Haversine::bearing(
                    Point::new(last.location.lon.0, last.location.lat.0),
                    Point::new(
                        current_driver_location.lat_lng.lon.0,
                        current_driver_location.lat_lng.lat.0,
                    ),
                )
            })
            .unwrap_or(0.0);

        let location_event = LocationEvent {
            entity_id: driver_id.0.clone(),
            ride_id: ride_id.0.clone(),
            latitude: current_driver_location.lat_lng.lat.0,
            longitude: current_driver_location.lat_lng.lon.0,
            timestamp: current_driver_location.timestamp.0.timestamp_millis(),
            accuracy: current_driver_location
                .accuracy
                .map(|a| a.0 as f32)
                .unwrap_or(0.0),
            speed: current_driver_location
                .speed
                .map(|s| s.0 as i32)
                .unwrap_or(0),
            bearing: bearing as f32,
        };
        let ctx_clone = ctx.clone();
        info_span!(
            "Publishing driver location change",
            driver_id = %driver_id.0,
            ride_id = %ride_id.0,
            vehicle_category = ?vehicle_category,
        );
        let publish_location = async move {
            // Best-effort: a lost fix is superseded by the next one ~2s
            // later, so never fail the driver's location update over it.
            if let Err(err) = ctx_clone
                .redis
                .publish_message(
                    DRIVER_LOCATION_CHANGE_CHANNEL,
                    &location_event,
                )
                .await
            {
                tracing::warn!(
                    "Failed to publish driver location change: {:?}",
                    err
                );
            }
            Ok::<(), AppError>(())
        };
        job_tasks.push(Box::pin(publish_location));
    }

    if let (Some(ride_id), Some(RideRequestStatus::Inprogress)) =
        (ride_id.as_ref(), ride_status.as_ref())
    {
        let geopoints = location
            .iter()
            .map(|data| GeoPoint {
                lat: data.lat_lng.lat,
                lon: data.lat_lng.lon,
            })
            .collect::<Vec<GeoPoint>>();
        let llen = get_llen(&ctx.redis, &driver_id, ride_id).await?;
        if llen + geopoints.len() as i64 > 10 {
            let mut on_ride_data = get_and_delete_on_going_ride_loactions(
                &ctx.redis, &driver_id, ride_id, &llen,
            )
            .await?;

            on_ride_data.extend(geopoints.clone());

            info!(
                tag = "Draining Location",
                "draining location to database, {}, geo_point {:?}",
                geopoints.len() as i64 + llen,
                on_ride_data
            );

            let driver_id_clone = driver_id.clone();
            let ctx_clone = ctx.clone();
            let sync_ride_coordinates_ftr = async move {
                ctx_clone
                    .r_tx
                    .send((ride_id.clone(), driver_id_clone, on_ride_data))
                    .await
                    .map_err(|err| {
                        AppError::InternalError(format!(
                            "Sendig Jobs Task to process_on_going_ride_coordinates failed: {:?}",
                            err
                        ))
                    })?;
                Ok::<(), AppError>(())
            };
            job_tasks.push(Box::pin(sync_ride_coordinates_ftr));
        } else {
            let save_ongoing_ride_coords = async {
                set_on_going_ride_coordinates(
                    &ctx.redis,
                    &ctx.config.exp_ttl,
                    &driver_id,
                    ride_id,
                    geopoints,
                )
                .await?;
                Ok::<(), AppError>(())
            };

            job_tasks.push(Box::pin(save_ongoing_ride_coords));
        }
    }

    // Off the planned route: measured against the trip line, which follows
    // an added stop. Never fails the location update.
    if let (Some(ride_id), Some(line)) = (ride_id.as_ref(), ride_polyline)
        && !deviation_fixes.is_empty()
    {
        let observe = route_deviation::observe_trip(
            ctx.clone(),
            ride_id.0.clone(),
            driver_id.0.clone(),
            line,
            deviation_fixes,
        );
        job_tasks.push(Box::pin(async move {
            observe.await;
            Ok::<(), AppError>(())
        }));
    }

    join_all(job_tasks).await.into_iter().try_for_each(Result::from).map_err(
        |err| {
            error_span!("Error processing job tasks", error = %err);
            AppError::InternalError(format!(
                "Failed to process job tasks: {:?}",
                err
            ))
        },
    )?;

    Ok(())
}

fn filter_loctions<T, R, F>(
    input: Vec<T>,
    reference: Option<&R>,
    is_newer: F,
) -> Vec<T>
where
    F: Fn(&T, &R) -> bool,
{
    input
        .into_iter()
        .filter(|item| {
            reference.map(|ref_item| is_newer(item, ref_item)).unwrap_or(true)
        })
        .collect()
}

fn calculate_distance(
    last: &DriverLocation,
    current: &DriverLocationUpdate,
) -> f64 {
    let Latitude(last_lat) = last.location.lat;
    let Longitude(last_lon) = last.location.lon;
    let Latitude(current_lat) = current.lat_lng.lat;
    let Longitude(current_lon) = current.lat_lng.lon;
    let point_a = Point::new(last_lat, last_lon);
    let point_b = Point::new(current_lat, current_lon);
    Haversine::distance(point_a, point_b)
}

struct LocationFilterConfig {
    min_accuracy: AccuracyThreshold,
    min_distance: f64,
}

/// Filters driver location updates based on accuracy and distance from the last recorded location.
fn filter_locations_based_on_accuracy(
    config: LocationFilterConfig,
    mut driver_new_locations: Vec<DriverLocationUpdate>,
    driver_last_recorded_location: Option<&DriverLocation>,
) -> Vec<DriverLocationUpdate> {
    driver_new_locations.dedup_by(|a, b| {
        a.lat_lng.lat == b.lat_lng.lat && a.lat_lng.lon == b.lat_lng.lon
    });
    driver_new_locations
        .into_iter()
        .filter(|location| {
            let accuracy = location.accuracy.unwrap_or(AccuracyThreshold(0.0));
            if accuracy.0 < 0.0 {
                return false;
            }
            let is_within_accuracy = accuracy.0 <= config.min_accuracy.0;
            let is_far_enough = driver_last_recorded_location
                .map(|last| {
                    let distance = calculate_distance(last, location);
                    #[cfg(debug_assertions)]
                    info!(
                        tag = "Locations Distance Between",
                        "Distance between is: {:?}m", distance
                    );
                    distance > config.min_distance
                })
                .unwrap_or(true);
            is_within_accuracy && is_far_enough
        })
        .collect()
}

#[cfg(test)]
mod stops_contract_tests {
    use super::*;

    /// Minimal location as the rider app sends it.
    fn loc() -> RequestRideData {
        serde_json::from_value(serde_json::json!({
            "geo_point": { "lat": -1.2921, "lon": 36.8219 }
        }))
        .expect("minimal RequestRideData")
    }

    #[test]
    fn validate_stops_allows_absent_empty_and_single() {
        assert!(validate_stops(None).unwrap().is_empty());
        assert!(validate_stops(Some(vec![])).unwrap().is_empty());
        assert_eq!(validate_stops(Some(vec![loc()])).unwrap().len(), 1);
    }

    #[test]
    fn validate_stops_rejects_more_than_cap() {
        let err = validate_stops(Some(vec![loc(), loc()]));
        assert!(matches!(err, Err(AppError::ValidationError(_))));
    }

    /// Bodies from app versions that predate the stop feature must keep
    /// deserializing unchanged (stops is optional on both endpoints).
    #[test]
    fn legacy_bodies_without_stops_still_deserialize() {
        let ride_req: RideReq = serde_json::from_value(serde_json::json!({
            "from": { "geo_point": { "lat": -1.29, "lon": 36.82 } },
            "to": { "geo_point": { "lat": -1.30, "lon": 36.83 } }
        }))
        .expect("legacy RideReq");
        assert!(ride_req.stops.is_none());

        let send_req: SendRideRequestData =
            serde_json::from_value(serde_json::json!({
                "from": { "geo_point": { "lat": -1.29, "lon": 36.82 } },
                "to": { "geo_point": { "lat": -1.30, "lon": 36.83 } },
                "fare": 250,
                "dx": 4.2,
                "duration": 780,
                "radius": 2000.0
            }))
            .expect("legacy SendRideRequestData");
        assert!(send_req.stops.is_none());
    }

    #[test]
    fn stop_fare_delta_prices_only_the_detour() {
        // 450 → 523 remaining-fare estimates: 73 extra, rounded to 70.
        assert_eq!(stop_fare_delta(450.0, 523.0), 70);
    }

    /// A reroute that comes out shorter must not discount the agreed fare.
    #[test]
    fn stop_fare_delta_never_negative() {
        assert_eq!(stop_fare_delta(450.0, 430.0), 0);
        assert_eq!(stop_fare_delta(450.0, 450.0), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_is_free_for_five_minutes() {
        assert_eq!(waiting_charge_allowance(0), 0);
        assert_eq!(waiting_charge_allowance(3 * 60), 0);
        assert_eq!(waiting_charge_allowance(4 * 60), 0);
    }

    /// The app charges per started minute past five; the server allows that
    /// plus a minute of slack for recording the arrival late.
    #[test]
    fn waiting_past_five_minutes_allows_ten_shillings_a_minute() {
        assert_eq!(waiting_charge_allowance(5 * 60), 10);
        assert_eq!(waiting_charge_allowance(8 * 60), 40);
        assert_eq!(waiting_charge_allowance(8 * 60 + 1), 50);
        assert_eq!(waiting_charge_allowance(-30), 0);
    }

    fn surcharges(pairs: &[(&str, i32)]) -> BTreeMap<String, i32> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    #[test]
    fn surcharges_within_bounds_are_untouched() {
        let mut s = surcharges(&[("waiting_charge", 30), ("toll", 0)]);
        assert!(!bound_surcharges(&mut s, 40, 500));
        assert_eq!(s, surcharges(&[("waiting_charge", 30), ("toll", 0)]));
    }

    #[test]
    fn an_inflated_waiting_charge_is_cut_to_what_was_waited() {
        let mut s = surcharges(&[("waiting_charge", 100_000)]);
        assert!(bound_surcharges(&mut s, 40, 500));
        assert_eq!(s["waiting_charge"], 40);
    }

    #[test]
    fn other_surcharges_are_capped_separately() {
        let mut s = surcharges(&[("toll", 9_999), ("extra_dx", 200)]);
        assert!(bound_surcharges(&mut s, 0, 500));
        assert_eq!(s, surcharges(&[("toll", 500), ("extra_dx", 200)]));
    }

    /// A negative surcharge would lower the rider's fare below the estimate.
    #[test]
    fn negative_surcharges_become_zero() {
        let mut s = surcharges(&[("waiting_charge", -500), ("toll", -1)]);
        assert!(bound_surcharges(&mut s, 40, 500));
        assert_eq!(s, surcharges(&[("waiting_charge", 0), ("toll", 0)]));
    }

    fn accepted() -> Option<RideRequestStatus> {
        Some(RideRequestStatus::Accepted)
    }

    #[test]
    fn no_state_unless_ride_is_accepted() {
        assert_eq!(
            next_notification_state(
                Some(&RideRequestStatus::Inprogress),
                Some(RideNotificationState::DriverArriving),
                Some(Meters(10.0)),
            ),
            (None, None)
        );
        assert_eq!(
            next_notification_state(None, None, Some(Meters(10.0))),
            (None, None)
        );
    }

    #[test]
    fn missing_distance_keeps_current_state() {
        assert_eq!(
            next_notification_state(
                accepted().as_ref(),
                Some(RideNotificationState::DriverArriving),
                None,
            ),
            (None, Some(RideNotificationState::DriverArriving))
        );
        // No prior state seeds Idle rather than staying unset.
        assert_eq!(
            next_notification_state(accepted().as_ref(), None, None),
            (None, Some(RideNotificationState::Idle))
        );
    }

    #[test]
    fn distance_buckets_map_to_states() {
        let cases = [
            (
                PICKUP_ARRIVED_THRESHOLD_M,
                RideNotificationState::DriverArrived,
            ),
            (
                PICKUP_ARRIVING_THRESHOLD_M,
                RideNotificationState::DriverArriving,
            ),
            (
                PICKUP_ARRIVING_THRESHOLD_M + 1.0,
                RideNotificationState::DriverOnTheWay,
            ),
        ];
        for (distance, expected) in cases {
            assert_eq!(
                next_notification_state(
                    accepted().as_ref(),
                    Some(RideNotificationState::Idle),
                    Some(Meters(distance)),
                ),
                (Some(distance), Some(expected))
            );
        }
    }

    #[test]
    fn state_never_moves_backward() {
        assert_eq!(
            next_notification_state(
                accepted().as_ref(),
                Some(RideNotificationState::DriverArriving),
                Some(Meters(5_000.0)),
            ),
            (Some(5_000.0), Some(RideNotificationState::DriverArriving))
        );
    }

    #[test]
    fn first_update_can_jump_straight_to_arrived() {
        assert_eq!(
            next_notification_state(
                accepted().as_ref(),
                None,
                Some(Meters(10.0)),
            ),
            (Some(10.0), Some(RideNotificationState::DriverArrived))
        );
    }

    /// A rider whose code was refused for something they can act on is told
    /// what it was. Covers the masking rule only — that the booking path
    /// reaches this for a typed code and not for an auto-apply pick is
    /// wiring, and is not exercised here.
    #[test]
    fn a_reason_the_rider_can_act_on_reaches_them() {
        let refused = BookingPromotion::rejected(RejectionReason::BelowMinFare);
        assert_eq!(refused.rejected, Some(RejectionReason::BelowMinFare));
        assert!(refused.applied.is_none());

        let refused =
            BookingPromotion::rejected(RejectionReason::RiderLimitReached);
        assert_eq!(refused.rejected, Some(RejectionReason::RiderLimitReached));
    }

    /// A reason that would confirm a guessed code names a real campaign is
    /// flattened to INVALID_CODE, exactly as `/api/promotions/validate` does
    /// it. Booking is not rate-limited the way that endpoint is, so if it
    /// answered honestly here it would be the cheaper oracle of the two.
    #[test]
    fn a_reason_that_would_confirm_a_guess_is_flattened() {
        for leaky in [
            RejectionReason::NotActive,
            RejectionReason::NotStarted,
            RejectionReason::Expired,
            RejectionReason::Exhausted,
        ] {
            assert_eq!(
                BookingPromotion::rejected(leaky).rejected,
                Some(RejectionReason::InvalidCode),
                "{leaky:?} names a campaign that exists"
            );
        }
    }

    /// The two silent cases stay silent: a booking that got its discount, and
    /// one where the rider asked for nothing.
    #[test]
    fn nothing_to_report_reports_nothing() {
        let applied = BookingPromotion::applied(AppliedPromotion {
            promotion_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            discount_amount: 50,
            discounted_fare: 350,
        });
        assert!(applied.rejected.is_none());
        assert!(applied.applied.is_some());

        let untouched = BookingPromotion::default();
        assert!(untouched.rejected.is_none());
        assert!(untouched.applied.is_none());
    }
}

#[cfg(test)]
mod heading_tests {
    use super::*;

    fn at(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint {
            lat: Latitude(lat),
            lon: Longitude(lon),
        }
    }

    fn fix(lat: f64, lon: f64, heading: Option<f64>) -> DriverLocation {
        DriverLocation {
            timestamp: TimeStamp(Utc::now()),
            location: at(lat, lon),
            distance: None,
            driver_id: DriverId("d".to_string()),
            vehicle_category: VehicleCategory::Swift,
            received_at: None,
            accuracy_m: None,
            heading,
        }
    }

    #[test]
    fn a_first_fix_has_no_heading() {
        assert_eq!(heading_after(None, &at(-1.28, 36.81)), None);
    }

    #[test]
    fn moving_north_heads_north() {
        let h = heading_after(
            Some(&fix(-1.2800, 36.81, None)),
            &at(-1.2790, 36.81),
        )
        .expect("moved ~110 m");
        assert!(h.abs() < 1.0 || (h - 360.0).abs() < 1.0, "got {h}");
    }

    #[test]
    fn jitter_keeps_the_heading_it_arrived_with() {
        let last = fix(-1.28, 36.81, Some(90.0));
        assert_eq!(
            heading_after(Some(&last), &at(-1.28002, 36.81)),
            Some(90.0)
        );
    }
}

#[cfg(test)]
mod ride_details_access_tests {
    use super::is_ride_participant;
    use crate::schemas::ride_request;

    fn ride() -> ride_request::Model {
        ride_request::Model {
            id: "ride-1".to_string(),
            customer_id: "rider-1".to_string(),
            driver_id: "driver-1".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn the_rider_and_the_driver_can_see_their_ride() {
        assert!(is_ride_participant("rider-1", &ride()));
        assert!(is_ride_participant("driver-1", &ride()));
    }

    #[test]
    fn nobody_else_can() {
        assert!(!is_ride_participant("someone-else", &ride()));
        assert!(!is_ride_participant("", &ride()));
    }
}

#[cfg(test)]
mod ride_status_tests {
    use super::{ActiveRideRole, ride_status_of};
    use crate::schemas::ride_request::{self, RideRequestStatus};

    fn ride(status: RideRequestStatus) -> ride_request::Model {
        ride_request::Model {
            id: "ride-1".to_string(),
            customer_id: "rider-1".to_string(),
            driver_id: "driver-1".to_string(),
            request_status: status,
            ..Default::default()
        }
    }

    fn status(ride: &ride_request::Model, searching: bool) -> String {
        ride_status_of("rider-1", ride, searching).unwrap().status
    }

    #[test]
    fn a_finished_trip_and_a_cancel_are_told_apart() {
        assert_eq!(
            status(&ride(RideRequestStatus::Completed), false),
            "Completed"
        );

        let mut cancelled = ride(RideRequestStatus::Canceled);
        cancelled.canceled_by = Some("driver".to_string());
        let resp = ride_status_of("rider-1", &cancelled, false).unwrap();
        assert_eq!(resp.status, "Canceled");
        assert_eq!(resp.canceled_by.as_deref(), Some("driver"));
    }

    #[test]
    fn a_new_ride_is_searching_only_while_dispatch_holds_it() {
        assert_eq!(status(&ride(RideRequestStatus::New), true), "Searching");
        assert_eq!(status(&ride(RideRequestStatus::New), false), "SearchEnded");
    }

    #[test]
    fn canceled_by_is_only_reported_for_a_cancel() {
        let mut reopened = ride(RideRequestStatus::Accepted);
        reopened.canceled_by = Some("customer".to_string());
        let resp = ride_status_of("rider-1", &reopened, false).unwrap();
        assert_eq!(resp.canceled_by, None);
    }

    #[test]
    fn each_side_sees_its_role_and_nobody_else_sees_anything() {
        let r = ride(RideRequestStatus::Inprogress);
        assert_eq!(
            ride_status_of("rider-1", &r, false).unwrap().role,
            ActiveRideRole::Rider
        );
        assert_eq!(
            ride_status_of("driver-1", &r, false).unwrap().role,
            ActiveRideRole::Driver
        );
        assert!(ride_status_of("someone-else", &r, false).is_none());
    }
}

#[cfg(test)]
mod cancel_permission_tests {
    use super::{AccountType, CancelRideParams, may_cancel_as};

    const RIDER: &str = "01RIDER0000000000000000000";
    const DRIVER: &str = "01DRIVER000000000000000000";
    const STRANGER: &str = "01STRANGER0000000000000000";

    #[test]
    fn only_the_rides_own_rider_and_driver_may_cancel() {
        let ok = |role, caller| may_cancel_as(&role, caller, RIDER, DRIVER);
        assert!(ok(AccountType::Customer, RIDER));
        assert!(ok(AccountType::Driver, DRIVER));

        // Claiming the other side does not work.
        assert!(!ok(AccountType::Driver, RIDER));
        assert!(!ok(AccountType::Customer, DRIVER));
        assert!(!ok(AccountType::Customer, STRANGER));
        assert!(!ok(AccountType::Driver, STRANGER));
    }

    #[test]
    fn claiming_admin_never_grants_a_cancel() {
        for caller in [RIDER, DRIVER, STRANGER] {
            assert!(
                !may_cancel_as(&AccountType::Admin, caller, RIDER, DRIVER),
                "{caller} cancelled as admin"
            );
        }
    }

    #[test]
    fn the_admin_claim_parses_so_the_handler_can_refuse_it() {
        // If `admin` failed to parse, axum would answer 400 before the
        // handler, which hides the refusal from the cancel-outcome log.
        let parse = |uri: &str| {
            axum::extract::Query::<CancelRideParams>::try_from_uri(
                &uri.parse().unwrap(),
            )
            .unwrap()
            .0
            .account_type
        };
        assert_eq!(
            parse("/api/cancel-ride/x?account_type=admin"),
            AccountType::Admin
        );
        assert_eq!(
            parse("/api/cancel-ride/x?account_type=customer"),
            AccountType::Customer
        );
    }
}
