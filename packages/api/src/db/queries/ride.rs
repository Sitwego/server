use anyhow::Context;
use chrono::Utc;
use db_store::Database;
use sea_orm::sea_query::{Expr, OnConflict};
use std::pin::Pin;

use crate::schemas::ride_request::RideRequestStatus;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, Condition, ConnectionTrait,
    DbBackend, EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, Statement, TransactionTrait, Value,
};
use tokio::try_join;
use tracing::info_span;
// use time::OffsetDateTime;
use super::driver_stats::increment_driver_stats;
use super::ride_funnel;
use crate::schemas::{driver_stats, location, ride_request, ride_request_stop};
use crate::types::*;
use crate::{schemas::ride, types::DriverId};
// use tracing::{info, warn};

/// A ride whose row hasn't changed in this long is treated as abandoned rather
/// than active. Every ride changes status at least at pickup and at the end.
pub const ACTIVE_RIDE_MAX_IDLE_HOURS: i64 = 12;

/// `cancel_reason` on a request the rider abandoned during dispatch. It also
/// marks the row as safe to reopen if the rider searches again.
pub const SEARCH_CANCEL_REASON: &str = "rider_cancelled_search";

/// One exploded point of a ride's stored linestring (PostGIS X = lon, Y = lat).
#[derive(Debug, FromQueryResult)]
struct RideLineStringPoint {
    lat: f64,
    lon: f64,
}

type RideData = Result<
    Option<(
        ride_request::Model,
        Option<location::Model>,
        Option<location::Model>,
        // Intermediate stops in visit order (empty for direct rides).
        Vec<location::Model>,
    )>,
    AppError,
>;

pub trait RideQueries {
    fn ride_exist(
        &self,
        ride_id: &RideId,
    ) -> impl std::future::Future<
        Output = utils::Result<Option<ride::Model>, AppError>,
    > + Send;
    fn process_ride_coordinates(
        &self,
        driver_id: &DriverId,
        ride_id: &RideId,
        geopoints: &[GeoPoint],
    ) -> impl std::future::Future<Output = utils::Result<()>> + Send;
    /// Fetch the recorded route for a ride as an ordered list of points.
    /// Returns an empty vec when the ride has no recorded coordinates.
    fn get_ride_line_string(
        &self,
        ride_id: &RideId,
    ) -> impl std::future::Future<Output = utils::Result<Vec<GeoPoint>>> + Send;
    /// Inserts from/to plus any intermediate stop locations in one
    /// transaction; returns their ids with stop ids in visit order.
    fn create_locations(
        &self,
        from: location::ActiveModel,
        to: location::ActiveModel,
        stops: Vec<location::ActiveModel>,
    ) -> impl std::future::Future<
        Output = utils::Result<(String, String, Vec<String>)>,
    > + Send;
    fn create_ride_request(
        &self,
        rq_model: ride_request::Model,
        from: String,
        to: String,
        end_otp: String,
        stop_location_ids: Vec<String>,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    /// Intermediate stop locations of a ride request, ordered by
    /// `stop_order`. Empty for direct rides.
    fn get_ride_request_stops(
        &self,
        ride_request_id: &RideId,
    ) -> impl std::future::Future<
        Output = utils::Result<Vec<location::Model>, AppError>,
    > + Send;
    /// From/to location rows of a ride request, fetched by the ids on its
    /// model (`find_also_related` can't disambiguate the two location FKs).
    fn get_ride_request_endpoints(
        &self,
        from_location_id: &str,
        to_location_id: &str,
    ) -> impl std::future::Future<
        Output = utils::Result<
            (Option<location::Model>, Option<location::Model>),
            AppError,
        >,
    > + Send;
    /// Append one intermediate stop to an active ride request and reprice
    /// it, atomically: cap check → location insert → join row at the next
    /// `stop_order` → `ride_requests.fare`, plus `ride.fare` when the ride
    /// row already exists (`end_ride` reports `final_fare` from there;
    /// before ride start, `start_ride` copies the updated fare across).
    /// The inner `Result` carries user-facing failures (cap exceeded) so
    /// they surface as 400s, mirroring `get_current_ride_info`'s shape.
    /// Returns the appended stop's `stop_order`.
    fn add_ride_request_stop(
        &self,
        ride_request_id: &RideId,
        stop: location::ActiveModel,
        max_stops: usize,
        new_fare: sea_orm::prelude::Decimal,
    ) -> impl std::future::Future<Output = utils::Result<Result<i32, AppError>>> + Send;
    fn update_ride_request_status(
        &self,
        ride_id: RideId,
        new_status: RideRequestStatus,
    ) -> impl std::future::Future<Output = utils::Result<()>> + Send;
    /// Atomically cancel an open ride request, persisting `reason`, the
    /// optional `note` (`None` stores NULL) and `canceled_by`
    /// ("driver" | "customer" | "admin") on the row. Returns `Ok(false)`
    /// when the request was already `Canceled` or `Completed` (or doesn't
    /// exist) so callers can skip cancellation side effects.
    fn cancel_ride_request(
        &self,
        ride_id: &RideId,
        reason: &str,
        note: Option<&str>,
        canceled_by: &str,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    /// Claim a request for the driver currently holding its offer. Only the
    /// dispatcher calls this, so accept and cancel have one place to race:
    /// `Ok(false)` means the request is no longer an open offer to this driver.
    fn accept_ride_request(
        &self,
        ride_id: &RideId,
        driver_id: &str,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    /// Close a request the rider abandoned while dispatch was still searching.
    /// Unlike `cancel_ride_request` this never touches a ride a driver has
    /// already claimed: `Ok(false)` means the request isn't open, or has no row
    /// yet because no offer has gone out.
    fn cancel_search_request(
        &self,
        ride_id: &RideId,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    /// Let a rider search again with the same request id after abandoning a
    /// search. Rides cancelled any other way stay closed.
    fn reopen_cancelled_search(
        &self,
        ride_id: &RideId,
        rider_id: &str,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    /// The ride `user_id` is on right now, as driver or rider: the most
    /// recently updated one that is accepted but not finished. Rows not
    /// touched for `ACTIVE_RIDE_MAX_IDLE_HOURS` are ignored, so a ride left
    /// open by a crash or an old bug can't trap an app on a dead trip.
    fn find_active_ride(
        &self,
        user_id: &str,
    ) -> impl std::future::Future<
        Output = utils::Result<Option<ride_request::Model>>,
    > + Send;
    /// Atomically complete an in-progress ride for its own driver. Returns
    /// `Ok(false)` when nothing moved — another driver's ride, or one that is
    /// not `Inprogress` (including already `Completed`) — so a repeat cannot
    /// push `trip_end_time` past the billing watermark and bill it again.
    fn complete_ride(
        &self,
        ride_id: &RideId,
        driver_id: &str,
    ) -> impl std::future::Future<Output = utils::Result<bool>> + Send;
    fn get_current_ride_info(
        &self,
        ride_id: RideId,
    ) -> impl std::future::Future<Output = utils::Result<RideData>> + Send;
    #[allow(clippy::too_many_arguments)]
    fn start_ride(
        &self,
        driver_id: &DriverId,
        ride_id: &RideId,
        start_otp: String,
        currency: String,
        a: GeoPoint,
        b: GeoPoint,
        is_ride_during_free_trial: bool,
        vc: &str,
    ) -> impl std::future::Future<Output = utils::Result<()>> + Send;

    fn get_ride_request_by_id(
        &self,
        ride_request_id: &RideId,
    ) -> impl std::future::Future<
        Output = utils::Result<Option<ride_request::Model>, AppError>,
    > + Send;

    fn get_ride_request_by_id_with_location(
        &self,
        ride_request_id: &RideId,
    ) -> impl std::future::Future<
        Output = utils::Result<
            Option<(ride_request::Model, Option<location::Model>)>,
            AppError,
        >,
    > + Send;

    fn get_completed_ride_by_id(
        &self,
        ride_id: &RideId,
    ) -> impl std::future::Future<
        Output = utils::Result<Option<ride::Model>, AppError>,
    > + Send;

    //Delete ride request by id
    fn delete_ride_request_by_id(
        &self,
        ride_request_id: &RideId,
    ) -> impl std::future::Future<Output = utils::Result<()>> + Send;
}

impl RideQueries for Database {
    async fn ride_exist(
        &self,
        ride_id: &RideId,
    ) -> utils::Result<Option<ride::Model>, AppError> {
        let ride = self
            .transaction(move |tx| {
                Box::pin(async move {
                    let ride_id = &ride_id.0;
                    let ride =
                        ride::Entity::find_by_id(ride_id).one(&*tx).await?;
                    Ok(ride)
                })
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(ride)
    }
    async fn process_ride_coordinates(
        &self,
        driver_id: &DriverId,
        ride_id: &RideId,
        geopoints: &[GeoPoint],
    ) -> utils::Result<()> {
        // PostGIS WKT uses "X Y" = "longitude latitude" ordering.
        let line_string = geopoints
            .iter()
            .map(|point| format!("{} {}", point.lon.0, point.lat.0))
            .collect::<Vec<_>>()
            .join(",");
        let wkt = format!("LINESTRING({line_string})");

        info_span!("ride wkt", wkt = %wkt).in_scope(|| {
            tracing::debug!("Appending ride coordinates");
        });

        // Insert a fresh linestring, or append the new points onto the existing
        // geometry, in a single atomic statement. ST_MakeLine concatenates the
        // existing points (first) with the incoming ones, so we avoid the
        // app-side read-modify-write and the lost-update race it caused under
        // concurrent location pings. A missing ride is rejected by the
        // ride_history -> ride foreign key, so no separate existence check.
        let sql_stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "INSERT INTO ride_history (ride_id, driver_id, coordinates, updated_at) \
             VALUES ($1, $2, ST_GeogFromText($3), NOW()) \
             ON CONFLICT (ride_id) DO UPDATE SET \
             coordinates = ST_MakeLine(\
                 ride_history.coordinates::geometry, EXCLUDED.coordinates::geometry\
             )::geography, \
             updated_at = NOW()",
            vec![
                Value::String(Some(Box::new(ride_id.0.clone()))),
                Value::String(Some(Box::new(driver_id.0.clone()))),
                Value::String(Some(Box::new(wkt))),
            ],
        );

        self.transaction(move |tx| {
            let value = sql_stmt.clone();
            async move {
                let re: sea_orm::ExecResult = tx
                    .execute(value)
                    .await
                    .context("Failed to upsert ride_history coordinates")?;
                if re.rows_affected() == 0 {
                    return Err(anyhow::anyhow!(
                        "Failed to write ride history"
                    )
                    .into());
                }
                Ok(())
            }
        })
        .await
        .context("Transaction failed")?;

        Ok(())
    }

    async fn get_ride_line_string(
        &self,
        ride_id: &RideId,
    ) -> utils::Result<Vec<GeoPoint>> {
        // Explode the stored geography into ordered points and read each
        // coordinate directly via ST_X (longitude) / ST_Y (latitude), so we
        // never have to parse WKT text on the Rust side.
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT ST_Y(dp.geom) AS lat, ST_X(dp.geom) AS lon \
             FROM ride_history rh, \
                  LATERAL ST_DumpPoints(rh.coordinates::geometry) AS dp \
             WHERE rh.ride_id = $1 \
             ORDER BY dp.path",
            vec![Value::String(Some(Box::new(ride_id.0.clone())))],
        );

        let rows = RideLineStringPoint::find_by_statement(stmt)
            .all(self.conn())
            .await
            .context("Failed to query ride line string")?;

        Ok(rows
            .into_iter()
            .map(|p| GeoPoint {
                lat: Latitude(p.lat),
                lon: Longitude(p.lon),
            })
            .collect())
    }

    async fn create_locations(
        &self,
        from_location: location::ActiveModel,
        to_location: location::ActiveModel,
        stop_locations: Vec<location::ActiveModel>,
    ) -> utils::Result<(String, String, Vec<String>)> {
        self.transaction(move |tx| {
            let from = from_location.clone();
            let to = to_location.clone();
            let stops = stop_locations.clone();
            async move {
                let from = async {
                    let id = location::Entity::insert(from)
                        .exec(&*tx)
                        .await?
                        .last_insert_id;
                    Ok::<String, utils::Error>(id)
                };
                let to = async {
                    let id = location::Entity::insert(to)
                        .exec(&*tx)
                        .await?
                        .last_insert_id;
                    Ok::<String, utils::Error>(id)
                };

                let (from, to) = try_join!(from, to)?;

                // Sequential on purpose: ids must come back in visit order.
                let mut stop_ids = Vec::with_capacity(stops.len());
                for stop in stops {
                    let id = location::Entity::insert(stop)
                        .exec(&*tx)
                        .await?
                        .last_insert_id;
                    stop_ids.push(id);
                }

                Ok((from, to, stop_ids))
            }
        })
        .await
    }

    async fn create_ride_request(
        &self,
        updated_rq_model: ride_request::Model,
        from_id: String,
        to_id: String,
        end_otp: String,
        stop_location_ids: Vec<String>,
    ) -> utils::Result<bool> {
        self.transaction(move |tx| {
            let id = updated_rq_model.id.clone();
            let driver_id = updated_rq_model.driver_id.clone();
            let customer_id = updated_rq_model.customer_id.clone();
            let rq_status = updated_rq_model.request_status;
            let from_location_id = from_id.clone();
            let to_location_id = to_id.clone();
            let end_otp = end_otp.clone();
            let start_otp = updated_rq_model.otp.clone();
            let stop_location_ids = stop_location_ids.clone();
            Box::pin(async move {
                let rq_model = ride_request::ActiveModel {
                    id: ActiveValue::Set(id.clone()),
                    driver_id: ActiveValue::Set(driver_id),
                    customer_id: ActiveValue::Set(customer_id),
                    fare: ActiveValue::Set(updated_rq_model.fare),
                    request_status: ActiveValue::Set(rq_status),
                    estimated_distance_to_pickup: ActiveValue::Set(
                        updated_rq_model.estimated_distance_to_pickup,
                    ),
                    estimated_duration_to_pickup: ActiveValue::Set(
                        updated_rq_model.estimated_duration_to_pickup,
                    ),
                    estimated_distance: ActiveValue::Set(
                        updated_rq_model.estimated_distance,
                    ),
                    estimated_duration: ActiveValue::Set(
                        updated_rq_model.estimated_duration,
                    ),
                    search_request_valid_till: ActiveValue::Set(
                        updated_rq_model.search_request_valid_till,
                    ),
                    start_time: ActiveValue::Set(updated_rq_model.start_time),
                    from_location_id: ActiveValue::Set(from_location_id),
                    to_location_id: ActiveValue::Set(to_location_id),
                    created_at: ActiveValue::Set(Utc::now()),
                    updated_at: ActiveValue::Set(Utc::now()),
                    message: ActiveValue::Set(Some("".to_string())),
                    otp: ActiveValue::Set(start_otp),
                    end_otp: ActiveValue::Set(Some(end_otp.to_owned())),
                    otp_verified: ActiveValue::Set(false),
                    end_otp_verified: ActiveValue::Set(false),
                    cancel_reason: ActiveValue::NotSet,
                    cancel_note: ActiveValue::NotSet,
                    canceled_by: ActiveValue::NotSet,
                };
                let written = ride_request::Entity::insert(rq_model)
                    .on_conflict(
                        OnConflict::column(ride_request::Column::Id)
                            .update_columns([
                                ride_request::Column::DriverId,
                                ride_request::Column::Fare,
                                ride_request::Column::EstimatedDistanceToPickup,
                                ride_request::Column::EstimatedDurationToPickup,
                                ride_request::Column::SearchRequestValidTill,
                                ride_request::Column::StartTime,
                                ride_request::Column::FromLocationId,
                                ride_request::Column::ToLocationId,
                                ride_request::Column::UpdatedAt,
                                ride_request::Column::Message,
                                ride_request::Column::Otp,
                            ])
                            // Another offer may only overwrite an open
                            // request. Without this, re-dispatch would pull
                            // a cancelled or claimed ride back to a new driver.
                            .action_and_where(Expr::cust(
                                "ride_requests.request_status = 'New'::ride_request_status",
                            ))
                            .to_owned(),
                    )
                    .exec_without_returning(&*tx)
                    .await?;
                if written == 0 {
                    return Ok(false);
                }

                // Upsert stop rows. Re-dispatch to another driver reuses the
                // same request id with the same stop count, so conflicting
                // (ride_request_id, stop_order) rows just re-point at the
                // freshly inserted location rows.
                for (i, location_id) in
                    stop_location_ids.into_iter().enumerate()
                {
                    let stop_model = ride_request_stop::ActiveModel {
                        ride_request_id: ActiveValue::Set(id.clone()),
                        stop_order: ActiveValue::Set(i as i32),
                        location_id: ActiveValue::Set(location_id),
                        ..Default::default()
                    };
                    ride_request_stop::Entity::insert(stop_model)
                        .on_conflict(
                            OnConflict::columns([
                                ride_request_stop::Column::RideRequestId,
                                ride_request_stop::Column::StopOrder,
                            ])
                            .update_column(
                                ride_request_stop::Column::LocationId,
                            )
                            .to_owned(),
                        )
                        .exec(&*tx)
                        .await?;
                }
                Ok(true)
            })
                as Pin<Box<dyn Future<Output = utils::Result<bool>> + Send>>
        })
        .await
    }

    async fn start_ride(
        &self,
        DriverId(driver_id): &DriverId,
        RideId(ride_id): &RideId,
        otp: String,
        c: String,           // currency
        srt_point: GeoPoint, // current_driver_location
        end_point: GeoPoint,
        is_ride_during_free_trial: bool,
        vc: &str, // vehicle category
    ) -> utils::Result<()> {
        let GeoPoint {
            lat: Latitude(srt_lat),
            lon: Longitude(srt_lng),
        } = srt_point;
        let GeoPoint {
            lat: Latitude(end_lat),
            lon: Longitude(end_lng),
        } = end_point;
        let _ride_mdl = self
            .transaction(move |tx| {
                let driver_id = driver_id.clone();
                let ride_id = ride_id.clone();
                let otp = otp.clone();
                let c = c.clone();
                async move {
                    let ride_request: Option<ride_request::Model> =
                        ride_request::Entity::find_by_id(ride_id)
                            .one(&*tx)
                            .await
                            .context("Ride does not exist.")?;
                    if let Some(ride_request) = ride_request.as_ref() {
                        let ride_request = ride_request.to_owned();
                        ride::ActiveModel {
                            id: ActiveValue::Set(ride_request.id),
                            customer_id: ActiveValue::Set(
                                ride_request.customer_id,
                            ),
                            status: ActiveValue::Set(
                                RideRequestStatus::Inprogress.to_string(),
                            ),
                            driver_id: ActiveValue::Set(driver_id),
                            otp: ActiveValue::Set(otp),
                            end_otp: ActiveValue::Set(None),
                            tracking_url: ActiveValue::Set("".to_string()),
                            fare: ActiveValue::Set(ride_request.fare.into()),
                            currency: ActiveValue::Set(Some(c)),
                            traveled_distance: ActiveValue::Set(0.0),
                            chargeable_distance: ActiveValue::Set(Some(0)),
                            driver_arrival_time: ActiveValue::Set(Some(
                                Utc::now().into(),
                            )), // TODO
                            trip_start_time: ActiveValue::Set(
                                Utc::now().into(),
                            ),
                            trip_start_lat: ActiveValue::Set(Some(srt_lat)),
                            trip_start_lon: ActiveValue::Set(Some(srt_lng)),
                            trip_end_lat: ActiveValue::Set(Some(end_lat)),
                            trip_end_lon: ActiveValue::Set(Some(end_lng)),
                            created_at: ActiveValue::Set(Utc::now().into()),
                            updated_at: ActiveValue::Set(Utc::now().into()),
                            safety_alert_triggered: ActiveValue::Set(false),
                            enable_frequent_location_updates: ActiveValue::Set(
                                Some(true),
                            ),
                            online_payment: ActiveValue::Set(false),
                            // distance_unit: todo!(),
                            // trip_end_time: todo!(),
                            // pickup_drop_outside_of_threshold: todo!(),
                            // driver_deviated_to_toll_route: todo!(),
                            // driver_deviated_from_route: todo!(),
                            // number_of_snap_to_road_calls: todo!(),
                            // number_of_osrm_snap_to_road_calls: todo!(),
                            // number_of_self_tuned: todo!(),
                            // number_of_deviation: todo!(),
                            // ui_distance_calculation_with_accuracy: todo!(),
                            // ui_distance_calculation_without_accuracy: todo!(),
                            // is_free_ride: todo!(),
                            // estimated_toll_charges: todo!(),
                            // estimated_toll_names: todo!(),
                            // ride_ended_by: todo!(),
                            trip_category: sea_orm::Set(Some(vc.to_string())),
                            // cancellation_fee_if_cancelled: todo!(),
                            // tip_amount: todo!(),
                            // ride_tags: todo!(),
                            // ride_type: todo!(),
                            is_ride_during_free_trial: ActiveValue::Set(
                                is_ride_during_free_trial,
                            ),
                            ..Default::default()
                        }
                        .insert(&*tx)
                        .await?;
                        return Ok(true);
                    }
                    Ok(false)
                }
            })
            .await?;
        Ok(())
    }

    async fn update_ride_request_status(
        &self,
        ride_id: RideId,
        new_status: RideRequestStatus,
    ) -> utils::Result<()> {
        self.transaction(move |tx| {
            let ride_id = ride_id.0.clone();
            let new_status = new_status;
            Box::pin(async move {
                let sql_stmt = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride_requests SET request_status = $1::ride_request_status, updated_at = $2 WHERE id = $3",
                    vec![
                        Value::String(Some(Box::new(new_status.to_string()))),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_id.to_owned()))),
                    ],
                );
                //update the ride_request status
                let _: sea_orm::ExecResult = tx
                    .execute(sql_stmt)
                    .await
                    .map_err(| err | {
                        tracing::error!("Error updating ride_request table: {:?}", err);
                        err
                    })?;

                //first check if ride exist in the ride table
                let ride = ride::Entity::find_by_id(ride_id.clone())
                    .one(&*tx)
                    .await
                    .context("Ride does not exist")?;       
                if ride.is_none() {
                    return Ok(());
                }
                // update the ride status if ride exist
                let sql_stmt = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride SET status = $1::ride_request_status, updated_at = $2, trip_end_time = $3 WHERE id = $4",
                    vec![
                        Value::String(Some(Box::new(new_status.to_string()))),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_id))),
                    ],
                );
                let _: sea_orm::ExecResult = tx
                    .execute(sql_stmt)
                    .await
                    .map_err(| err | {
                        tracing::error!("Error updating ride table: {:?}", err);
                        err
                    })?;

                Ok(())
            })
        })
        .await
    }

    async fn cancel_ride_request(
        &self,
        ride_id: &RideId,
        reason: &str,
        note: Option<&str>,
        canceled_by: &str,
    ) -> utils::Result<bool> {
        let ride_id = ride_id.0.clone();
        let reason = reason.to_owned();
        let note = note.map(str::to_owned);
        let canceled_by = canceled_by.to_owned();
        self.transaction(move |tx| {
            let ride_id = ride_id.clone();
            let reason = reason.clone();
            let note = note.clone();
            let canceled_by = canceled_by.clone();
            Box::pin(async move {
                // Locked so the status read here is the one the flip below
                // replaces: whether a driver's cancel counts against them
                // depends on the ride having been accepted.
                let before = ride_request::Entity::find_by_id(ride_id.clone())
                    .lock_exclusive()
                    .one(&*tx)
                    .await?;

                let by_driver =
                    canceled_by == AccountType::Driver.to_string();
                let reason_for_funnel = reason.clone();
                let canceled_by_for_funnel = canceled_by.clone();

                // The status guard makes the flip atomic: a request that a
                // concurrent cancel or completion already closed is left
                // untouched and reported via `Ok(false)`.
                let sql_stmt = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride_requests SET request_status = 'Canceled'::ride_request_status, cancel_reason = $1, cancel_note = $2, canceled_by = $3, updated_at = $4 WHERE id = $5 AND request_status NOT IN ('Canceled'::ride_request_status, 'Completed'::ride_request_status)",
                    vec![
                        Value::String(Some(Box::new(reason))),
                        Value::String(note.map(Box::new)),
                        Value::String(Some(Box::new(canceled_by))),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_id.to_owned()))),
                    ],
                );
                let res: sea_orm::ExecResult = tx
                    .execute(sql_stmt)
                    .await
                    .map_err(| err | {
                        tracing::error!("Error canceling ride_request: {:?}", err);
                        err
                    })?;
                if res.rows_affected() == 0 {
                    return Ok(false);
                }

                // Before or after acceptance comes from the attempt itself,
                // whose `accepted_at` the cancel keeps.
                ride_funnel::mark_cancelled(
                    &*tx,
                    &ride_id,
                    &reason_for_funnel,
                    &canceled_by_for_funnel,
                    Utc::now(),
                )
                .await?;

                if let Some(before) = before
                    && by_driver
                    && RideRequestStatus::ON_TRIP
                        .contains(&before.request_status)
                {
                    increment_driver_stats(
                        &*tx,
                        vec![(
                            driver_stats::Column::AcceptedRidesCancelled,
                            1,
                        )],
                        &before.driver_id,
                    )
                    .await?;
                }

                // Mirror the status onto the ride row when one exists, like
                // `update_ride_request_status`.
                let ride = ride::Entity::find_by_id(ride_id.clone())
                    .one(&*tx)
                    .await
                    .context("Ride does not exist")?;
                if ride.is_none() {
                    return Ok(true);
                }
                let sql_stmt = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride SET status = 'Canceled'::ride_request_status, updated_at = $1, trip_end_time = $2 WHERE id = $3",
                    vec![
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_id))),
                    ],
                );
                let _: sea_orm::ExecResult = tx
                    .execute(sql_stmt)
                    .await
                    .map_err(| err | {
                        tracing::error!("Error updating ride table: {:?}", err);
                        err
                    })?;

                Ok(true)
            })
        })
        .await
    }

    async fn accept_ride_request(
        &self,
        ride_id: &RideId,
        driver_id: &str,
    ) -> utils::Result<bool> {
        let ride_id = ride_id.0.clone();
        let driver_id = driver_id.to_owned();
        self.transaction(move |tx| {
            let ride_id = ride_id.clone();
            let driver_id = driver_id.clone();
            Box::pin(async move {
                let now = Utc::now();
                let res = tx
                    .execute(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "UPDATE ride_requests SET request_status = 'Accepted'::ride_request_status, updated_at = $1 WHERE id = $2 AND driver_id = $3 AND request_status = 'New'::ride_request_status",
                        vec![
                            Value::ChronoDateTimeUtc(Some(Box::new(now))),
                            ride_id.clone().into(),
                            driver_id.clone().into(),
                        ],
                    ))
                    .await?;
                if res.rows_affected() == 0 {
                    return Ok(false);
                }

                // The funnel's first acceptance commits with the claim.
                ride_funnel::mark_accepted(&*tx, &ride_id, &driver_id, now)
                    .await?;

                // Counted with the claim, so a repeated accept, which claims
                // nothing, counts nothing either.
                increment_driver_stats(
                    &*tx,
                    vec![
                        (driver_stats::Column::OffersReceived, 1),
                        (driver_stats::Column::OffersAccepted, 1),
                    ],
                    &driver_id,
                )
                .await?;
                Ok(true)
            })
        })
        .await
    }

    async fn cancel_search_request(
        &self,
        ride_id: &RideId,
    ) -> utils::Result<bool> {
        let res = self
            .conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride_requests SET request_status = 'Canceled'::ride_request_status, cancel_reason = $1, canceled_by = 'customer', updated_at = $2 WHERE id = $3 AND request_status = 'New'::ride_request_status",
                vec![
                    SEARCH_CANCEL_REASON.into(),
                    Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                    ride_id.0.clone().into(),
                ],
            ))
            .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn reopen_cancelled_search(
        &self,
        ride_id: &RideId,
        rider_id: &str,
    ) -> utils::Result<bool> {
        let res = self
            .conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride_requests SET request_status = 'New'::ride_request_status, cancel_reason = NULL, cancel_note = NULL, canceled_by = NULL, updated_at = $1 WHERE id = $2 AND customer_id = $3 AND request_status = 'Canceled'::ride_request_status AND cancel_reason = $4",
                vec![
                    Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                    ride_id.0.clone().into(),
                    rider_id.into(),
                    SEARCH_CANCEL_REASON.into(),
                ],
            ))
            .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn find_active_ride(
        &self,
        user_id: &str,
    ) -> utils::Result<Option<ride_request::Model>> {
        let cutoff =
            Utc::now() - chrono::Duration::hours(ACTIVE_RIDE_MAX_IDLE_HOURS);
        // Two lookups rather than one OR, so each can use its partial index.
        let on_trip_as = |column: ride_request::Column| {
            ride_request::Entity::find()
                .filter(column.eq(user_id))
                .filter(
                    ride_request::Column::RequestStatus
                        .is_in(RideRequestStatus::ON_TRIP),
                )
                .filter(ride_request::Column::UpdatedAt.gt(cutoff))
                .order_by_desc(ride_request::Column::UpdatedAt)
                .one(self.conn())
        };
        let (as_driver, as_rider) = try_join!(
            on_trip_as(ride_request::Column::DriverId),
            on_trip_as(ride_request::Column::CustomerId),
        )?;
        Ok(match (as_driver, as_rider) {
            (Some(d), Some(r)) => {
                Some(if r.updated_at > d.updated_at { r } else { d })
            }
            (d, r) => d.or(r),
        })
    }

    async fn complete_ride(
        &self,
        ride_id: &RideId,
        driver_id: &str,
    ) -> utils::Result<bool> {
        // READ COMMITTED, not `self.transaction`'s SERIALIZABLE: concurrent
        // callers block on the row lock, re-check the WHERE against the
        // committed row, and see 0 rows — exactly one completion, no 40001
        // surfacing to the app as a 500.
        let tx = self.conn().begin().await?;
        let now = Utc::now();
        let res = tx
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride SET status = 'Completed', updated_at = $1, trip_end_time = $1 WHERE id = $2 AND driver_id = $3 AND status = 'Inprogress'",
                vec![
                    Value::ChronoDateTimeUtc(Some(Box::new(now))),
                    Value::String(Some(Box::new(ride_id.0.clone()))),
                    Value::String(Some(Box::new(driver_id.to_owned()))),
                ],
            ))
            .await?;
        if res.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }

        tx.execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE ride_requests SET request_status = 'Completed'::ride_request_status, updated_at = $1 WHERE id = $2",
            vec![
                Value::ChronoDateTimeUtc(Some(Box::new(now))),
                Value::String(Some(Box::new(ride_id.0.clone()))),
            ],
        ))
        .await?;
        ride_funnel::mark_completed(&tx, &ride_id.0, now).await?;
        tx.commit().await?;

        Ok(true)
    }

    async fn get_current_ride_info(
        &self,
        ride_id: RideId,
    ) -> utils::Result<RideData> {
        self.transaction(move |tx| {
            let ride_id = ride_id.0.clone();
            async move {
                let ride = ride_request::Entity::find_by_id(ride_id)
                    .filter(
                        Condition::all().add(
                            ride_request::Column::RequestStatus
                                .eq(RideRequestStatus::Accepted),
                        ),
                    )
                    .one(&*tx)
                    .await
                    .context("Ride does not exist")?;
                let ride_data = if let Some(ride) = ride {
                    let (from_location, to_location) = tokio::try_join!(
                        location::Entity::find_by_id(
                            ride.from_location_id.clone()
                        )
                        .one(&*tx),
                        location::Entity::find_by_id(
                            ride.to_location_id.clone()
                        )
                        .one(&*tx),
                    )?;

                    let stops = ride_request_stop::Entity::find()
                        .filter(
                            ride_request_stop::Column::RideRequestId
                                .eq(ride.id.clone()),
                        )
                        .order_by_asc(ride_request_stop::Column::StopOrder)
                        .find_also_related(location::Entity)
                        .all(&*tx)
                        .await?
                        .into_iter()
                        .filter_map(|(_, loc)| loc)
                        .collect::<Vec<location::Model>>();

                    let result =
                        Some((ride, from_location, to_location, stops));
                    Ok::<_, AppError>(result)
                } else {
                    Ok(None)
                };

                Ok(ride_data)
            }
        })
        .await
    }

    async fn get_ride_request_stops(
        &self,
        ride_request_id: &RideId,
    ) -> utils::Result<Vec<location::Model>, AppError> {
        let stops = self
            .transaction(move |tx| {
                let ride_request_id = ride_request_id.0.clone();
                async move {
                    let stops = ride_request_stop::Entity::find()
                        .filter(
                            ride_request_stop::Column::RideRequestId
                                .eq(ride_request_id),
                        )
                        .order_by_asc(ride_request_stop::Column::StopOrder)
                        .find_also_related(location::Entity)
                        .all(&*tx)
                        .await
                        .context("Failed to fetch ride request stops")?
                        .into_iter()
                        .filter_map(|(_, loc)| loc)
                        .collect::<Vec<location::Model>>();
                    Ok(stops)
                }
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(stops)
    }

    async fn get_ride_request_endpoints(
        &self,
        from_location_id: &str,
        to_location_id: &str,
    ) -> utils::Result<
        (Option<location::Model>, Option<location::Model>),
        AppError,
    > {
        let from_location_id = from_location_id.to_string();
        let to_location_id = to_location_id.to_string();
        let endpoints = self
            .transaction(move |tx| {
                let from_location_id = from_location_id.clone();
                let to_location_id = to_location_id.clone();
                async move {
                    let (from, to) = try_join!(
                        location::Entity::find_by_id(from_location_id)
                            .one(&*tx),
                        location::Entity::find_by_id(to_location_id).one(&*tx),
                    )
                    .context("Failed to fetch ride request endpoints")?;
                    Ok((from, to))
                }
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(endpoints)
    }

    async fn add_ride_request_stop(
        &self,
        ride_request_id: &RideId,
        stop: location::ActiveModel,
        max_stops: usize,
        new_fare: sea_orm::prelude::Decimal,
    ) -> utils::Result<Result<i32, AppError>> {
        let ride_request_id = ride_request_id.0.clone();
        self.transaction(move |tx| {
            let ride_request_id = ride_request_id.clone();
            let stop = stop.clone();
            async move {
                // Count inside the transaction so two concurrent adds can't
                // both pass the cap — the loser sees the winner's row.
                let existing = ride_request_stop::Entity::find()
                    .filter(
                        ride_request_stop::Column::RideRequestId
                            .eq(ride_request_id.clone()),
                    )
                    .count(&*tx)
                    .await? as usize;
                if existing >= max_stops {
                    return Ok(Err(AppError::ValidationError(format!(
                        "at most {} intermediate stop(s) supported, ride already has {}",
                        max_stops, existing
                    ))));
                }

                let location_id = location::Entity::insert(stop)
                    .exec(&*tx)
                    .await?
                    .last_insert_id;

                let stop_order = existing as i32;
                ride_request_stop::ActiveModel {
                    ride_request_id: ActiveValue::Set(ride_request_id.clone()),
                    stop_order: ActiveValue::Set(stop_order),
                    location_id: ActiveValue::Set(location_id),
                    ..Default::default()
                }
                .insert(&*tx)
                .await?;

                let update_request_fare = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride_requests SET fare = $1, updated_at = $2 WHERE id = $3",
                    vec![
                        new_fare.into(),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_request_id.clone()))),
                    ],
                );
                let _: sea_orm::ExecResult =
                    tx.execute(update_request_fare).await?;

                // No-op before ride start (no ride row yet) — start_ride
                // copies ride_requests.fare into ride.fare at that point.
                let update_ride_fare = Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE ride SET fare = $1, updated_at = $2 WHERE id = $3",
                    vec![
                        new_fare.into(),
                        Value::ChronoDateTimeUtc(Some(Box::new(Utc::now()))),
                        Value::String(Some(Box::new(ride_request_id))),
                    ],
                );
                let _: sea_orm::ExecResult =
                    tx.execute(update_ride_fare).await?;

                Ok(Ok(stop_order))
            }
        })
        .await
    }

    async fn get_ride_request_by_id(
        &self,
        ride_request_id: &RideId,
    ) -> utils::Result<Option<ride_request::Model>, AppError> {
        let ride_request = self
            .transaction(move |tx| {
                let ride_request_id = ride_request_id.0.clone();
                async move {
                    let ride_request =
                        ride_request::Entity::find_by_id(ride_request_id)
                            .one(&*tx)
                            .await
                            .context("Failed to fetch ride request by ID")?;
                    Ok(ride_request)
                }
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(ride_request)
    }

    async fn get_ride_request_by_id_with_location(
        &self,
        ride_request_id: &RideId,
    ) -> utils::Result<
        Option<(ride_request::Model, Option<location::Model>)>,
        AppError,
    > {
        let ride_request_with_location = self
            .transaction(move |tx| {
                let ride_request_id = ride_request_id.0.clone();
                async move {
                    let ride_request_with_location = ride_request::Entity::find_by_id(ride_request_id)
                        .find_also_related(location::Entity)
                        .one(&*tx)
                        .await
                        .context("Failed to fetch ride request with location by ID")?;
                    Ok(ride_request_with_location)
                }
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(ride_request_with_location)
    }

    async fn get_completed_ride_by_id(
        &self,
        ride_id: &RideId,
    ) -> utils::Result<Option<ride::Model>, AppError> {
        let ride = self
            .transaction(move |tx| {
                let ride_id = ride_id.0.to_string();
                async move {
                    let ride = ride::Entity::find_by_id(ride_id)
                        .filter(
                            Condition::all().add(
                                ride::Column::Status
                                    .eq(RideRequestStatus::Completed),
                            ),
                        )
                        .one(&*tx)
                        .await
                        .context("Failed to fetch completed ride by ID")?;
                    Ok(ride)
                }
            })
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        Ok(ride)
    }

    async fn delete_ride_request_by_id(
        &self,
        ride_request_id: &RideId,
    ) -> utils::Result<()> {
        self.transaction(move |tx| {
            let ride_request_id = ride_request_id.0.clone();
            async move {
                let res = ride_request::Entity::delete_by_id(ride_request_id)
                    .exec(&*tx)
                    .await
                    .context("Failed to delete ride request by ID")?;
                if res.rows_affected == 0 {
                    return Err(anyhow::anyhow!(
                        "No ride request found with the given ID"
                    )
                    .into());
                }
                Ok(())
            }
        })
        .await
    }
}
