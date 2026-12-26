use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
};
use chrono_tz::Africa::Nairobi;
use redis_store::r_types::AppError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{str::FromStr, sync::Arc};
use tracing::{error, info};
use utils::{Result, gen_strings::ulid_string, round_kes_to_nearest_ten};

use crate::api::driver_standby;
use crate::online_time::{SessionEnd, track};
use crate::{
    APIContext,
    api_responses::responces::Response,
    queries::{
        driver_earnings::{DailyEarningsReport, DriverEarnings},
        driver_stats::DriverStatsQueries,
        ride::RideQueries,
        ride_fare::ride_subtotal,
    },
    schemas::driver_earning,
    types::{DriverId, RideId, VehicleCategory},
};
pub mod categories;
pub mod payment;

#[derive(Debug, Serialize, Deserialize)]
pub struct DriverStats {
    pub score: f64,
    pub latitude: f64,
    pub longitude: f64,
    pub timestamp: String,
}

pub async fn go_online(
    headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(stats): Json<DriverStats>,
) -> Result<Response<u32>, StatusCode> {
    let vehicle_category = headers
        .get("vc")
        .and_then(|header_value| header_value.to_str().ok())
        .and_then(|vt_str| VehicleCategory::from_str(vt_str).ok())
        .ok_or(StatusCode::BAD_REQUEST)?;

    // Going online is one of the two doors to earning, and until this check
    // existed a valid token was the only thing behind either of them: a
    // deactivated or suspended driver could simply carry on working. Read-only
    // endpoints stay open deliberately, so a blocked driver can still see why.
    if crate::queries::work_eligibility::work_block_for(
        &ctx.db,
        &driver_id,
        ctx.config.driver_eligibility_enforced,
        "go_online",
    )
    .await
    .map_err(|e| {
        error!("failed to check work eligibility for {driver_id}: {e:?}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .is_some()
    {
        return Err(StatusCode::FORBIDDEN);
    }

    info!(
        "Driver {} going online with vehicle category {:?}",
        driver_id, vehicle_category
    );
    ctx.driver_pool_manager
        .add_driver(&driver_id, stats.score)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    track::went_online(&ctx, &driver_id).await;
    // After the session opens: see `queries::standby::save`.
    driver_standby::went_online(&ctx, &driver_id).await;

    Ok(Response::OK(0))
}

#[derive(Debug, Default, Deserialize)]
pub struct GoOfflineQuery {
    /// The driver chose Standby rather than Go Offline. Absent from builds
    /// without Standby, whose only choice is offline.
    #[serde(default)]
    standby: bool,
}

pub async fn go_offline(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Query(query): Query<GoOfflineQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response<u32>, StatusCode> {
    info!("Driver {} going offline", driver_id);
    if ctx.config.driver_standby_enabled {
        driver_standby::record_accepted(&ctx, &driver_id, &headers).await;
    }
    ctx.driver_pool_manager
        .remove_driver(&driver_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    track::went_offline(&ctx, &driver_id, SessionEnd::DriverOffline).await;
    // The driver is offline by now, and trying again is harmless.
    driver_standby::went_offline(&ctx, &driver_id, query.standby)
        .await
        .map_err(|e| {
            error!("failed to settle Standby for {driver_id}: {e:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    Ok(Response::OK(0))
}

pub async fn confirm_collected_cash(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path((ride_id, is_discounted, discount)): Path<(RideId, bool, i32)>,
) -> Result<Response<u32>, AppError> {
    // check if ride exists
    let ride = ctx.db.ride_exist(&ride_id).await?;
    if let Some(r) = ride {
        // INVARIANT D1 + F3: the driver earns the whole post-surcharge
        // subtotal, undiminished by any rider-facing discount.
        //
        // This used to read `driver_fare()` directly, which is D1-correct but
        // F3-wrong: it resolves to `ride.fare` on an undiscounted ride, and
        // `ride.fare` is the bare estimate with no surcharge in it. A driver who
        // waited 8 minutes at the pickup was credited the fare without the
        // waiting charge they had earned — on EVERY ride, discounted or not,
        // because nothing outside `ride_fare` ever knew the surcharge existed.
        //
        // `ride_subtotal` is the same function settlement and both fare
        // breakdowns use, so the earnings row cannot disagree with the figure
        // the driver was shown at the roadside.
        let subtotal = ride_subtotal(ctx.db.conn(), &r).await?;

        // F7: one rounding, at the end, on the finished subtotal — never per
        // line item. Integer throughout: this is money owed to a person and has
        // no business passing through `f64`.
        let amount = round_kes_to_nearest_ten(subtotal);

        // `is_discounted`/`discount` are the DRIVER's own discount — money they
        // chose to knock off — and stay separate from a platform-funded
        // promotion. They must never carry a promotion: the daily earnings
        // report sums this column, and marketing spend appearing there would
        // read as the driver having given the money away themselves.
        //
        // The two overlapping is worth seeing, though. It is either a generous
        // driver or a driver app double-counting the promotion, and the second
        // kind is exactly how a rider ends up charged twice for one discount.
        if is_discounted && r.discount_amount > Decimal::ZERO {
            tracing::warn!(
                tag = "double_discount",
                ride_id = %ride_id.0,
                driver_id = %driver_id,
                driver_discount = %discount,
                platform_discount = %r.discount_amount,
                "Driver reported a discount on a ride the platform is already \
                 discounting"
            );
        }

        let dr_e_mdl = driver_earning::Model {
            id: ulid_string(),
            driver_id: driver_id.to_owned(),
            amount: Decimal::from(amount),
            is_discounted,
            discount: Decimal::from(discount),
            payment_status: "completed".to_string(),
            currency: "KES".to_string(),
            ride_id: ride_id.0,
            created_at: chrono::Utc::now()
                .with_timezone(&Nairobi)
                .fixed_offset(),
            updated_at: chrono::Utc::now()
                .with_timezone(&Nairobi)
                .fixed_offset(),
            ..Default::default()
        };

        ctx.db.insert_driver_earning_for_ride(&dr_e_mdl).await?;
        ctx.db
            .update_driver_total_earnings(
                &DriverId(driver_id),
                &i32::try_from(amount).unwrap_or(i32::MAX),
            )
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;

        Ok(Response::OK(0))
    } else {
        Err(AppError::NotFound(format!(
            "Ride for ride id {:?} not found",
            ride_id.inner()
        )))
    }
}

pub async fn get_driver_daily_earnings(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(date): Path<String>,
) -> Result<Response<DailyEarningsReport>, AppError> {
    let report =
        ctx.db.get_daily_earnings_for_driver(&driver_id, &date).await?;
    Ok(Response::OK(report))
}

pub async fn get_driver_weekly_earnings(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Path(date): Path<String>,
) -> Result<
    Response<crate::queries::driver_earnings::WeeklyEarningsReport>,
    AppError,
> {
    let earnings =
        ctx.db.get_weekly_earnings_for_driver(&driver_id, &date).await?;

    info!("Weekly earnings for driver {}: {:?}", driver_id, earnings);

    Ok(Response::OK(earnings))
}
