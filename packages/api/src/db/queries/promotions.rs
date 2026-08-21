//! Database operations for promotions.
//!
//! The rules themselves are pure and live in `crate::promotions`; this module
//! is only the I/O around them. The one thing that genuinely matters here is
//! [`PromotionQueries::reserve_promotion`]: it is the single place where a
//! campaign's budget and redemption caps can be overspent, and it is written
//! to make that impossible under concurrent load (D4/D5).

use chrono::Utc;
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ActiveEnum, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction,
    DbBackend, EntityTrait, FromQueryResult, IsolationLevel, PaginatorTrait,
    QueryFilter, QuerySelect, Statement, TransactionTrait, Value,
    prelude::DateTimeWithTimeZone,
};
use utils::{Result, gen_strings::ulid_string};

use crate::promotions::DriverFareSplit;
use crate::promotions::eligibility::{self, RideContext, RiderFacts};
use crate::promotions::rules::{
    Money, RejectionReason, SettlementQuote, settlement_discount,
};
use crate::queries::ride_fare::ride_subtotal;
use crate::schemas::platform_funded_credits::{self, CreditSettlementState};
use crate::schemas::promotion_redemptions::{
    self, RedemptionState, ReleaseReason,
};
use crate::schemas::promotions::{self, PromotionStatus};
use crate::schemas::ride;

/// Everything needed to reserve a discount for a specific booking.
#[derive(Debug, Clone)]
pub struct ReservationRequest {
    pub promotion_id: String,
    pub rider_id: String,
    /// The booking's ULID — shared by the search request, the ride request and
    /// eventually the ride row.
    pub ride_id: String,
    pub ride: RideContext,
    /// Pickup point as `(lat, lon)`; only consulted for geo-scoped campaigns.
    pub pickup: (f64, f64),
    /// Identity anchors snapshotted onto the redemption for abuse control.
    pub phone_hash: Option<String>,
    pub device_id: Option<String>,
}

/// A reservation that succeeded: the row plus the discount it holds.
#[derive(Debug, Clone)]
pub struct Reservation {
    pub redemption_id: String,
    pub promotion_id: String,
    pub discount: i64,
    pub discounted_fare: i64,
}

/// Outcome of an attempt to reserve. A rejection is a normal, expected result —
/// caps being reached is business as usual, not an error condition — so it is
/// modelled in the success type and only genuine faults become `Err`.
#[derive(Debug, Clone)]
pub enum ReservationOutcome {
    Reserved(Reservation),
    Rejected(RejectionReason),
}

#[derive(Debug, FromQueryResult)]
struct GeoCheck {
    covered: bool,
}

/// Runs `f` inside a READ COMMITTED transaction.
///
/// The isolation level is load-bearing, not incidental. This module's
/// correctness argument rests on `SELECT ... FOR UPDATE`: contending bookings
/// must QUEUE on the campaign row and then re-read the counters the winner
/// committed. That is exactly READ COMMITTED's behaviour. Under the
/// SERIALIZABLE level used by `Database::transaction`, the waiter instead
/// aborts with "could not serialize access due to concurrent update", so a
/// burst of concurrent bookings would surface as errors rather than as orderly
/// accept/reject decisions — and `db_store`'s retry helper currently never
/// retries, so nothing would paper over it.
async fn read_committed<F, Fut, T>(db: &Database, f: F) -> Result<T, AppError>
where
    F: FnOnce(DatabaseTransaction) -> Fut,
    Fut: Future<Output = (DatabaseTransaction, Result<T, AppError>)>,
{
    let tx = db
        .conn()
        .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let (tx, result) = f(tx).await;

    match result {
        Ok(value) => {
            tx.commit()
                .await
                .map_err(|err| AppError::DatabaseError(err.to_string()))?;
            Ok(value)
        }
        Err(err) => {
            // Best-effort rollback: the original error is the useful one.
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

#[derive(Debug, FromQueryResult)]
struct ExistsResult {
    found: bool,
}

/// Reported by the reaper when the denormalised counters on `promotions` no
/// longer match the redemption rows they summarise. Any nonzero drift means a
/// transaction boundary is wrong and is alerted on.
#[derive(Debug, Clone)]
pub struct BudgetDrift {
    pub promotion_id: String,
    pub recorded_spent: i64,
    pub actual_spent: i64,
    pub recorded_count: i32,
    pub actual_count: i64,
}

impl BudgetDrift {
    pub fn is_drifted(&self) -> bool {
        self.recorded_spent != self.actual_spent
            || i64::from(self.recorded_count) != self.actual_count
    }
}

pub trait PromotionQueries {
    /// Look up an active-or-not campaign by rider-entered code. Case
    /// insensitive; the caller normalises first.
    fn find_promotion_by_code(
        &self,
        code: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<promotions::Model>, AppError>,
    > + Send;

    /// Side-effect-free eligibility check for the validation endpoint.
    /// Deliberately does NOT return anything the booking path trusts: booking
    /// re-runs the whole evaluation under the row lock (D9).
    fn validate_promotion(
        &self,
        promotion: &promotions::Model,
        rider_id: &str,
        ride: &RideContext,
        pickup: (f64, f64),
    ) -> impl std::future::Future<
        Output = Result<Result<i64, RejectionReason>, AppError>,
    > + Send;

    /// Reserve a discount for a booking. See the implementation for the
    /// concurrency argument.
    fn reserve_promotion(
        &self,
        request: ReservationRequest,
    ) -> impl std::future::Future<Output = Result<ReservationOutcome, AppError>> + Send;

    /// Release a reservation, returning its held budget to the campaign.
    /// Idempotent (D7): releasing an already-resolved redemption is a no-op
    /// that reports `false`, never a double refund.
    fn release_redemption(
        &self,
        ride_id: &str,
        reason: ReleaseReason,
    ) -> impl std::future::Future<Output = Result<bool, AppError>> + Send;

    /// Release by redemption id rather than ride id — used by the reaper for
    /// orphans that never got a ride, and by admin reversal.
    fn release_redemption_by_id(
        &self,
        redemption_id: &str,
        reason: ReleaseReason,
    ) -> impl std::future::Future<Output = Result<bool, AppError>> + Send;

    /// The reservation currently held against a ride, if any.
    fn find_reservation_for_ride(
        &self,
        ride_id: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<promotion_redemptions::Model>, AppError>,
    > + Send;

    /// Settle a completed ride's discount: reprice against the actual fare,
    /// split `ride.fare` into original/final, and book the platform's share as
    /// a credit to the driver.
    ///
    /// Idempotent — settlement is retried by the reaper and by app retries of
    /// `end_ride`, and a second call must not credit the driver twice.
    fn settle_redemption(
        &self,
        ride_id: &str,
        variance_tolerance_percent: i64,
    ) -> impl std::future::Future<Output = Result<Option<Settlement>, AppError>> + Send;

    /// What the driver should collect and what they will earn, for a ride at
    /// any point in its life.
    ///
    /// `agreed_fare` is the full price from `ride_requests.fare`, used until a
    /// `ride` row exists (it is only created at trip start). Never returns
    /// `None`: a ride with no discount answers "collect what you earn", so the
    /// driver app renders one layout for every ride rather than branching on
    /// absence.
    fn driver_fare_split(
        &self,
        ride_id: &str,
        agreed_fare: Money,
        promotions_enabled: bool,
        variance_tolerance_percent: i64,
    ) -> impl std::future::Future<Output = Result<DriverFareSplit, AppError>> + Send;

    /// Campaigns this rider could actually use for the described ride, in the
    /// order defined by [`EligiblePromotion::rank`] — best value first.
    ///
    /// Only returns promotions that pass the FULL eligibility check, so the
    /// Offers screen never shows a code the booking would then refuse — and,
    /// just as importantly, never leaks a code the rider is not entitled to.
    ///
    /// `auto_apply_only` narrows it to codeless campaigns, which is how the
    /// booking path picks a default when the rider supplied no code.
    fn eligible_promotions(
        &self,
        rider_id: &str,
        ride: &RideContext,
        pickup: (f64, f64),
        auto_apply_only: bool,
    ) -> impl std::future::Future<
        Output = Result<Vec<EligiblePromotion>, AppError>,
    > + Send;
}

/// A campaign the rider can use right now, with what it is worth to them.
#[derive(Debug, Clone)]
pub struct EligiblePromotion {
    pub promotion: promotions::Model,
    pub discount: i64,
}

impl EligiblePromotion {
    /// Total order over offers, best first. Sorting by discount alone is not
    /// enough: two campaigns worth the same amount left the winner to whatever
    /// order Postgres returned the rows in — `sort_by_key` is stable and the
    /// candidate query has no `ORDER BY` — which meant the campaign that
    /// actually spent was luck, and an operator watching a new campaign sit at
    /// zero redemptions had no way to explain it.
    ///
    /// Being a TOTAL order is the point: `code` is `UNIQUE`, so no two offers
    /// can compare equal and the result does not depend on the order the rows
    /// arrived in. That is what makes an `ORDER BY` on the query unnecessary
    /// rather than merely redundant.
    ///
    /// After the discount, the tie-breaks are:
    ///
    /// 1. **soonest `valid_until`** — use it or lose it. Budget that expires
    ///    on Saturday should be spent before budget that expires next month.
    /// 2. **newest `created_at`** — of two campaigns ending together, the one
    ///    the operator set up most recently is the one they meant to run.
    /// 3. **`code`** — nothing left to distinguish them by, and an arbitrary
    ///    but *fixed* answer beats an arbitrary and varying one.
    ///
    /// Returned as owned values because `sort_by_key` cannot borrow from the
    /// element; the clones are two timestamps and a short string per offer,
    /// over a list that is at most the number of live campaigns.
    pub fn rank(
        &self,
    ) -> (
        std::cmp::Reverse<i64>,
        DateTimeWithTimeZone,
        std::cmp::Reverse<DateTimeWithTimeZone>,
        String,
    ) {
        (
            std::cmp::Reverse(self.discount),
            self.promotion.valid_until,
            std::cmp::Reverse(self.promotion.created_at),
            self.promotion.code.clone(),
        )
    }
}

/// The result of settling one discounted ride.
#[derive(Debug, Clone)]
pub struct Settlement {
    pub redemption_id: String,
    pub promotion_id: String,
    /// What the driver earns — the full, pre-discount fare (D1).
    pub original_fare: i64,
    /// What the rider is charged.
    pub final_fare: i64,
    pub discount: i64,
    /// True when the discount was clamped back to the reserved estimate
    /// because the fare moved further than the variance tolerance allows.
    pub variance_clamped: bool,
    /// **F5** — discount the fare could not absorb. See
    /// [`SettlementQuote::fare_clamped_remainder`]; carried out of settlement
    /// so `end_ride` can log it rather than dropping it on the floor.
    pub fare_clamped_remainder: i64,
}

impl PromotionQueries for Database {
    async fn find_promotion_by_code(
        &self,
        code: &str,
    ) -> Result<Option<promotions::Model>, AppError> {
        let code = code.to_string();
        promotions::Entity::find()
            .filter(promotions::Column::Code.eq(code))
            .one(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }

    async fn validate_promotion(
        &self,
        promotion: &promotions::Model,
        rider_id: &str,
        ride: &RideContext,
        pickup: (f64, f64),
    ) -> Result<Result<i64, RejectionReason>, AppError> {
        let conn = self.conn();
        let geo_ok = geo_covers(conn, &promotion.id, pickup).await?;
        let facts = rider_facts(
            conn,
            &promotion.id,
            rider_id,
            promotion.first_ride_only,
        )
        .await?;

        let ride = RideContext {
            geo_ok,
            ..ride.clone()
        };
        Ok(eligibility::evaluate(
            promotion,
            &ride,
            &facts,
            Utc::now().fixed_offset(),
        ))
    }

    async fn reserve_promotion(
        &self,
        request: ReservationRequest,
    ) -> Result<ReservationOutcome, AppError> {
        read_committed(self, |tx| async move {
            let result = reserve_in_txn(&tx, &request).await;
            (tx, result)
        })
        .await
    }

    async fn release_redemption(
        &self,
        ride_id: &str,
        reason: ReleaseReason,
    ) -> Result<bool, AppError> {
        let ride_id = ride_id.to_string();
        read_committed(self, |tx| async move {
            let result = async {
                let redemption = promotion_redemptions::Entity::find()
                    .filter(promotion_redemptions::Column::RideId.eq(ride_id))
                    .filter(
                        promotion_redemptions::Column::State
                            .eq(RedemptionState::Reserved),
                    )
                    .one(&tx)
                    .await
                    .map_err(|err| AppError::DatabaseError(err.to_string()))?;

                match redemption {
                    Some(redemption) => {
                        release_locked(&tx, redemption, reason).await
                    }
                    // Already applied, already released, or never existed.
                    // All three are no-ops: this is called from cancel paths
                    // that the apps retry.
                    None => Ok(false),
                }
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn release_redemption_by_id(
        &self,
        redemption_id: &str,
        reason: ReleaseReason,
    ) -> Result<bool, AppError> {
        let redemption_id = redemption_id.to_string();
        read_committed(self, |tx| async move {
            let result = async {
                let redemption =
                    promotion_redemptions::Entity::find_by_id(&redemption_id)
                        .filter(
                            promotion_redemptions::Column::State
                                .eq(RedemptionState::Reserved),
                        )
                        .one(&tx)
                        .await
                        .map_err(|err| {
                            AppError::DatabaseError(err.to_string())
                        })?;

                match redemption {
                    Some(redemption) => {
                        release_locked(&tx, redemption, reason).await
                    }
                    None => Ok(false),
                }
            }
            .await;
            (tx, result)
        })
        .await
    }

    async fn eligible_promotions(
        &self,
        rider_id: &str,
        ride: &RideContext,
        pickup: (f64, f64),
        auto_apply_only: bool,
    ) -> Result<Vec<EligiblePromotion>, AppError> {
        let conn = self.conn();
        let now = Utc::now().fixed_offset();

        // Narrow in SQL to campaigns that are at least live and in-window, so
        // the per-campaign eligibility pass below only runs over plausible
        // candidates rather than every campaign ever created.
        let mut query = promotions::Entity::find()
            .filter(promotions::Column::Status.eq(PromotionStatus::Active))
            .filter(promotions::Column::ValidFrom.lte(now))
            .filter(promotions::Column::ValidUntil.gt(now));
        if auto_apply_only {
            query = query.filter(promotions::Column::AutoApply.eq(true));
        }

        let candidates = query
            .all(conn)
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let mut eligible = Vec::new();
        for promo in candidates {
            let geo_ok = geo_covers(conn, &promo.id, pickup).await?;
            let facts =
                rider_facts(conn, &promo.id, rider_id, promo.first_ride_only)
                    .await?;
            let ride = RideContext {
                geo_ok,
                ..ride.clone()
            };
            // The same evaluation booking will run. Anything that fails here
            // is simply omitted — the rider is never shown a code they cannot
            // use, and never shown one they are not entitled to.
            if let Ok(discount) =
                eligibility::evaluate(&promo, &ride, &facts, now)
            {
                eligible.push(EligiblePromotion {
                    promotion: promo,
                    discount,
                });
            }
        }

        // Best value first, so the Offers screen leads with the best deal and
        // auto-apply can simply take the head. See `rank` for how a tie
        // between two equally valuable campaigns is settled.
        eligible.sort_by_key(EligiblePromotion::rank);
        Ok(eligible)
    }

    async fn settle_redemption(
        &self,
        ride_id: &str,
        variance_tolerance_percent: i64,
    ) -> Result<Option<Settlement>, AppError> {
        let ride_id = ride_id.to_string();
        read_committed(self, |tx| async move {
            let result =
                settle_in_txn(&tx, &ride_id, variance_tolerance_percent).await;
            (tx, result)
        })
        .await
    }

    async fn find_reservation_for_ride(
        &self,
        ride_id: &str,
    ) -> Result<Option<promotion_redemptions::Model>, AppError> {
        let ride_id = ride_id.to_string();
        promotion_redemptions::Entity::find()
            .filter(promotion_redemptions::Column::RideId.eq(ride_id))
            .filter(
                promotion_redemptions::Column::State
                    .ne(RedemptionState::Released),
            )
            .one(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }

    async fn driver_fare_split(
        &self,
        ride_id: &str,
        agreed_fare: Money,
        promotions_enabled: bool,
        variance_tolerance_percent: i64,
    ) -> Result<DriverFareSplit, AppError> {
        // The `ride` row only exists from trip start onwards; before that the
        // agreed fare from the request is all there is.
        let ride = ride::Entity::find_by_id(ride_id.to_string())
            .one(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        // A settled ride is settled, whatever the feature flag says now. The
        // split was already booked and the rider was already charged the
        // discounted amount, so reporting full price here because someone
        // turned promotions off would send the driver to collect money the
        // rider does not owe.
        if let Some(ride) = &ride
            && ride.original_fare.is_some()
        {
            return Ok(DriverFareSplit::new(
                whole_kes(ride.driver_fare()),
                whole_kes(Some(ride.discount_amount)),
                ride.promotion_id.clone(),
                true,
            ));
        }

        // Nothing has been discounted yet, so the fare on either row is still
        // the full price. **F2**: quote against the post-surcharge subtotal,
        // which is what the rider is actually being asked for. Reading
        // `ride.fare` here would quote a base that excludes the waiting charge
        // the driver has already earned, and the driver would then collect the
        // discount off the wrong number at the roadside.
        let live_fare = match ride.as_ref() {
            Some(r) => ride_subtotal(self.conn(), r).await?,
            // No ride row yet: the trip has not started, so no surcharge can
            // have accrued and the agreed fare is the whole story.
            None => agreed_fare,
        };
        let live_fare = if live_fare > 0 {
            live_fare
        } else {
            agreed_fare
        };

        if !promotions_enabled {
            // With the flag off `end_ride` will not settle, so this ride is
            // going to complete at full price no matter what is reserved
            // against it. Quote what will actually happen.
            return Ok(DriverFareSplit::full_price(live_fare, false));
        }

        let Some(redemption) = self.find_reservation_for_ride(ride_id).await?
        else {
            return Ok(DriverFareSplit::full_price(live_fare, false));
        };

        let promo =
            promotions::Entity::find_by_id(redemption.promotion_id.to_owned())
                .one(self.conn())
                .await
                .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let Some(promo) = promo else {
            // A reservation whose campaign has vanished cannot be priced.
            // Full price is the safe answer: it errs toward the driver.
            tracing::error!(
                tag = "driver_fare_split",
                ride_id = %ride_id,
                promotion_id = %redemption.promotion_id,
                "Reservation references a promotion that no longer exists"
            );
            return Ok(DriverFareSplit::full_price(live_fare, false));
        };

        // The same function settlement will run, against the same fare, so the
        // figure the driver quotes at the roadside is the one that gets booked.
        let quote = settlement_discount(
            &promo.rules(),
            redemption.estimated_discount,
            live_fare,
            variance_tolerance_percent,
        );

        Ok(DriverFareSplit::new(
            live_fare,
            quote.discount,
            Some(promo.id),
            false,
        ))
    }
}

/// Decimal KES to whole KES, truncating. Money in this subsystem is whole
/// shillings; the fare columns are NUMERIC only because their neighbours are.
fn whole_kes(value: Option<sea_orm::prelude::Decimal>) -> Money {
    use num_traits::ToPrimitive;
    value.and_then(|v| v.trunc().to_i64()).unwrap_or(0)
}

/// The reservation transaction body. Split out of the trait method so the
/// isolation-level wrapper stays readable.
async fn reserve_in_txn(
    tx: &DatabaseTransaction,
    request: &ReservationRequest,
) -> Result<ReservationOutcome, AppError> {
    // SELECT ... FOR UPDATE on the campaign row. This is what makes D4/D5
    // hold: every concurrent booking of the same promotion queues here, so
    // each one reads counters that already include every reservation
    // committed before it. Replacing this with a read-then-write — or moving
    // the counters to Redis — would reintroduce the overshoot it prevents.
    //
    // Promotion redemption is orders of magnitude colder than driver
    // dispatch, so serialising on one row costs nothing we can measure.
    let promo = promotions::Entity::find_by_id(&request.promotion_id)
        .lock_exclusive()
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let Some(promo) = promo else {
        return Ok(ReservationOutcome::Rejected(RejectionReason::InvalidCode));
    };

    // Re-check EVERYTHING under the lock rather than trusting the earlier
    // validation call: the campaign may have been paused, exhausted or edited
    // in between (D9).
    let geo_ok = geo_covers(tx, &promo.id, request.pickup).await?;
    let facts =
        rider_facts(tx, &promo.id, &request.rider_id, promo.first_ride_only)
            .await?;

    let ride = RideContext {
        geo_ok,
        ..request.ride.clone()
    };
    let discount = match eligibility::evaluate(
        &promo,
        &ride,
        &facts,
        Utc::now().fixed_offset(),
    ) {
        Ok(discount) => discount,
        Err(reason) => return Ok(ReservationOutcome::Rejected(reason)),
    };

    let redemption_id = ulid_string();
    let redemption = promotion_redemptions::ActiveModel {
        id: ActiveValue::Set(redemption_id.clone()),
        promotion_id: ActiveValue::Set(promo.id.clone()),
        rider_id: ActiveValue::Set(request.rider_id.clone()),
        ride_id: ActiveValue::Set(Some(request.ride_id.clone())),
        state: ActiveValue::Set(RedemptionState::Reserved),
        estimated_discount: ActiveValue::Set(discount),
        final_discount: ActiveValue::Set(None),
        original_fare: ActiveValue::Set(None),
        final_fare: ActiveValue::Set(None),
        release_reason: ActiveValue::Set(None),
        phone_hash: ActiveValue::Set(request.phone_hash.clone()),
        device_id: ActiveValue::Set(request.device_id.clone()),
        reserved_at: ActiveValue::Set(Utc::now().fixed_offset()),
        resolved_at: ActiveValue::Set(None),
    };

    // The unique index on ride_id and the per-rider trigger can both fire
    // here. Both are expected outcomes of a racing double-submit, not faults,
    // so they map to a clean rejection instead of bubbling up as a 500.
    if let Err(err) =
        promotion_redemptions::Entity::insert(redemption).exec(tx).await
    {
        if is_uniqueness_conflict(&err) {
            return Ok(ReservationOutcome::Rejected(
                RejectionReason::RiderLimitReached,
            ));
        }
        return Err(AppError::DatabaseError(err.to_string()));
    }

    // Counters move in the SAME transaction as the row they summarise — that
    // is what keeps the reaper's reconciliation at zero drift.
    let now_exhausted = promo.is_exhausted_after(discount);
    let mut update = promotions::ActiveModel {
        id: ActiveValue::Unchanged(promo.id.clone()),
        budget_spent: ActiveValue::Set(promo.budget_spent + discount),
        redemption_count: ActiveValue::Set(promo.redemption_count + 1),
        updated_at: ActiveValue::Set(Utc::now().fixed_offset()),
        ..Default::default()
    };
    if now_exhausted {
        update.status = ActiveValue::Set(PromotionStatus::Exhausted);
    }
    promotions::Entity::update(update)
        .exec(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    Ok(ReservationOutcome::Reserved(Reservation {
        redemption_id,
        promotion_id: promo.id,
        discount,
        discounted_fare: request.ride.estimated_fare - discount,
    }))
}

/// The settlement transaction body.
///
/// This is where the platform actually spends money, and where D1 and D2 are
/// established for the ride:
///
///   driver earns  original_fare   (unchanged by the discount)
///   rider pays    final_fare
///   platform owes original_fare - final_fare
///
/// Returns `None` when there is nothing to do — no reservation on this ride,
/// or one that is already settled.
async fn settle_in_txn(
    tx: &DatabaseTransaction,
    ride_id: &str,
    variance_tolerance_percent: i64,
) -> Result<Option<Settlement>, AppError> {
    // Only a still-reserved redemption is settleable. An already-`applied` row
    // returns None here, which is what makes a retried end_ride a no-op rather
    // than a second credit.
    let redemption = promotion_redemptions::Entity::find()
        .filter(promotion_redemptions::Column::RideId.eq(ride_id))
        .filter(
            promotion_redemptions::Column::State.eq(RedemptionState::Reserved),
        )
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let Some(redemption) = redemption else {
        return Ok(None);
    };

    // Lock the campaign before touching its counters, exactly as reservation
    // does, so the budget adjustment cannot race a concurrent booking.
    let promo = promotions::Entity::find_by_id(&redemption.promotion_id)
        .lock_exclusive()
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let Some(promo) = promo else {
        return Ok(None);
    };

    let ride = ride::Entity::find_by_id(ride_id)
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let Some(ride) = ride else {
        // The ride row is created at trip start, so a completed ride always
        // has one. If it somehow doesn't, leave the reservation alone for the
        // reaper rather than guessing at a fare.
        return Ok(None);
    };

    // **F2** — settle against the post-surcharge SUBTOTAL, not `ride.fare`.
    //
    // This used to read `ride.fare` and a comment here claimed it carried "any
    // mid-trip detour or waiting charge added since booking". Only half of that
    // was true: the detour reprice writes `ride.fare`, but a waiting charge
    // reaches `ride_fare.components` and never leaves it. So a 500 fare with a
    // 20 waiting charge and a 30 promotion settled as 500/470 — the rider was
    // undercharged 20 and the driver was never paid for waiting. Neither figure
    // was recoverable afterwards, because both sides of the split were wrong by
    // the same amount and so still reconciled (F4 held while F1 and F2 did not).
    let original_fare = ride_subtotal(tx, &ride).await?;

    if original_fare <= 0 {
        return Ok(None);
    }

    // Reprice against the ACTUAL fare, honouring a fare that moved rather than
    // applying a stale number, and fall back to the reserved estimate if it
    // moved further than tolerance allows.
    //
    // This is `settlement_discount` rather than an inline calculation because
    // the driver's fare breakdown quotes the same function mid-ride. A driver
    // tells the rider what to hand over BEFORE this runs; if the two ever
    // disagreed, that figure would change underneath them at the roadside.
    let SettlementQuote {
        discount: final_discount,
        variance_clamped,
        fare_clamped_remainder,
    } = settlement_discount(
        &promo.rules(),
        redemption.estimated_discount,
        original_fare,
        variance_tolerance_percent,
    );
    // F1/F5: this subtraction is the whole contract — subtotal minus discount,
    // with the discount already clamped into the fare, so `final_fare >= 0`.
    let final_fare = original_fare - final_discount;

    // Move the campaign's budget by the DIFFERENCE between what was held and
    // what was actually spent, so the counter keeps matching the rows.
    let adjustment = final_discount - redemption.estimated_discount;
    let new_spent = (promo.budget_spent + adjustment).max(0);
    promotions::Entity::update(promotions::ActiveModel {
        id: ActiveValue::Unchanged(promo.id.clone()),
        budget_spent: ActiveValue::Set(new_spent),
        updated_at: ActiveValue::Set(Utc::now().fixed_offset()),
        ..Default::default()
    })
    .exec(tx)
    .await
    .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    // Split the fare on the ride row. `fare` becomes what the rider pays;
    // `original_fare` preserves what the driver earns. Every driver-facing
    // read goes through ride::Model::driver_fare() — that is D1.
    //
    // Note what is deliberately NOT touched: `ride_requests.fare`. That column
    // holds the agreed, full-price fare and several driver-facing surfaces read
    // it (get_accepted_ride_by_driver among them). Writing a discounted amount
    // there would quietly break D1 in a place this module cannot see, so
    // settlement confines itself to the `ride` row.
    tx.execute(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        UPDATE ride
           SET original_fare = $2,
               discount_amount = $3,
               fare = $4,
               promotion_id = $5,
               updated_at = NOW()
         WHERE id = $1
        "#,
        vec![
            Value::String(Some(Box::new(ride_id.to_string()))),
            Value::BigInt(Some(original_fare)),
            Value::BigInt(Some(final_discount)),
            Value::BigInt(Some(final_fare)),
            Value::String(Some(Box::new(promo.id.clone()))),
        ],
    ))
    .await
    .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    // Book the platform's share as a credit owed to the driver, and pay it
    // into their wallet. A zero discount produces no ledger row — there is
    // nothing owed.
    if final_discount > 0 {
        let now = Utc::now().fixed_offset();
        let credit = platform_funded_credits::ActiveModel {
            id: ActiveValue::Set(ulid_string()),
            ride_id: ActiveValue::Set(ride_id.to_string()),
            driver_id: ActiveValue::Set(ride.driver_id.clone()),
            promotion_id: ActiveValue::Set(promo.id.clone()),
            redemption_id: ActiveValue::Set(redemption.id.clone()),
            amount: ActiveValue::Set(final_discount),
            settlement_state: ActiveValue::Set(
                CreditSettlementState::CreditedToWallet,
            ),
            settled_invoice_id: ActiveValue::Set(None),
            created_at: ActiveValue::Set(now),
            settled_at: ActiveValue::Set(Some(now)),
        };

        // The UNIQUE on ride_id makes this the idempotency anchor of last
        // resort: even if the state guard above were somehow bypassed, the
        // driver cannot be credited twice for one ride.
        platform_funded_credits::Entity::insert(credit)
            .exec(tx)
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        // Pay the driver, rather than discounting what they owe us.
        //
        // This used to subtract from `subscriptions.amount_due`. That was not
        // compensation: there is no path from a subscription balance to cash,
        // so a driver who handed over KES 50 of fare at the roadside got a
        // cheaper future invoice and nothing else — and got nothing at all if
        // they had no subscription row, were suspended, or were on a free
        // trial, since the accrual job skips all three. The wallet is the
        // ledger that already holds real payout money (referral rewards), and
        // it is where this belongs.
        //
        // `reference_id = ride_id` pairs with UNIQUE(reference, reference_id):
        // a second settlement of the same ride fails the insert and aborts
        // this transaction rather than crediting twice.
        crate::queries::wallet::credit_wallet(
            tx,
            &ride.driver_id,
            rust_decimal::Decimal::from(final_discount),
            "promotion_credit",
            Some(ride_id),
            now,
        )
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;
    }

    // Finally flip the redemption. Guarded on `reserved` so two concurrent
    // settlements resolve to exactly one.
    let flipped = tx
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE promotion_redemptions
               SET state = 'applied'::redemption_state,
                   final_discount = $2,
                   original_fare = $3,
                   final_fare = $4,
                   resolved_at = NOW()
             WHERE id = $1
               AND state = 'reserved'::redemption_state
            "#,
            vec![
                Value::String(Some(Box::new(redemption.id.clone()))),
                Value::BigInt(Some(final_discount)),
                Value::BigInt(Some(original_fare)),
                Value::BigInt(Some(final_fare)),
            ],
        ))
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    if flipped.rows_affected() == 0 {
        // Another settlement won the race; roll this one back wholesale.
        return Err(AppError::LockContention);
    }

    Ok(Some(Settlement {
        redemption_id: redemption.id,
        promotion_id: promo.id,
        original_fare,
        final_fare,
        discount: final_discount,
        variance_clamped,
        fare_clamped_remainder,
    }))
}

/// Moves a reserved redemption to `released` and refunds its held budget,
/// taking the campaign row lock first so the refund cannot race a concurrent
/// reservation's counter update.
///
/// Returns whether this call is the one that performed the release, which is
/// how the callers stay idempotent (D7) — a second call finds nothing in
/// `reserved` and reports `false` rather than refunding twice.
async fn release_locked<C: ConnectionTrait>(
    tx: &C,
    redemption: promotion_redemptions::Model,
    reason: ReleaseReason,
) -> Result<bool, AppError> {
    let promo = promotions::Entity::find_by_id(&redemption.promotion_id)
        .lock_exclusive()
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let Some(promo) = promo else {
        return Ok(false);
    };

    let refund = redemption.estimated_discount;
    let promotion_id = redemption.promotion_id.clone();

    // Raw SQL because the state/reason columns are Postgres enums and need an
    // explicit cast; the guard on `state = 'reserved'` is what makes two
    // concurrent releases resolve to exactly one refund.
    let result = tx
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE promotion_redemptions
               SET state = 'released'::redemption_state,
                   release_reason = $2::redemption_release_reason,
                   resolved_at = NOW()
             WHERE id = $1
               AND state = 'reserved'::redemption_state
            "#,
            vec![
                Value::String(Some(Box::new(redemption.id.clone()))),
                // ActiveEnum::to_value, not Display: strum's Display renders
                // the Rust variant name (`RideCancelledRider`) while the
                // Postgres label is `ride_cancelled_rider`.
                Value::String(Some(Box::new(ActiveEnum::to_value(&reason)))),
            ],
        ))
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    if result.rows_affected() == 0 {
        return Ok(false);
    }

    // Refund the budget and free the redemption slot. `max(0)` guards the
    // counters against ever going negative even if a drift already existed —
    // the reaper reports that separately rather than letting it corrupt state.
    let restored_spent = (promo.budget_spent - refund).max(0);
    let restored_count = (promo.redemption_count - 1).max(0);

    // A campaign parked in `exhausted` becomes usable again once a release
    // frees capacity; without this a single cancelled ride would retire a
    // campaign that still has budget.
    let restored_status = if promo.status == PromotionStatus::Exhausted {
        let has_room =
            promo.max_total_redemptions.is_none_or(|cap| restored_count < cap)
                && promo.budget_cap.is_none_or(|cap| restored_spent < cap);
        if has_room {
            Some(PromotionStatus::Active)
        } else {
            None
        }
    } else {
        None
    };

    let mut update = promotions::ActiveModel {
        id: ActiveValue::Unchanged(promotion_id),
        budget_spent: ActiveValue::Set(restored_spent),
        redemption_count: ActiveValue::Set(restored_count),
        updated_at: ActiveValue::Set(Utc::now().fixed_offset()),
        ..Default::default()
    };
    if let Some(status) = restored_status {
        update.status = ActiveValue::Set(status);
    }
    promotions::Entity::update(update).exec(tx).await?;

    Ok(true)
}

/// Whether the pickup point falls inside the campaign's service area.
/// Campaigns with no polygon cover everywhere.
///
/// Lives in SQL because the polygon is a PostGIS geography that never enters
/// the SeaORM entity.
async fn geo_covers<C: ConnectionTrait>(
    conn: &C,
    promotion_id: &str,
    (lat, lon): (f64, f64),
) -> Result<bool, AppError> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        SELECT (
            geo_scope_polygon IS NULL
            OR ST_Covers(
                geo_scope_polygon,
                ST_SetSRID(ST_MakePoint($2, $3), 4326)::geography
            )
        ) AS covered
        FROM promotions
        WHERE id = $1
        "#,
        vec![
            Value::String(Some(Box::new(promotion_id.to_string()))),
            Value::Double(Some(lon)),
            Value::Double(Some(lat)),
        ],
    );

    let row = GeoCheck::find_by_statement(stmt)
        .one(conn)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    // A missing row means the campaign vanished; treat as not covered and let
    // the caller's own lookup produce the real rejection.
    Ok(row.map(|r| r.covered).unwrap_or(false))
}

/// Gathers the rider-specific facts the pure eligibility check needs.
/// `needs_first_ride` avoids the ride-history scan for the common case of a
/// campaign that doesn't care.
async fn rider_facts<C: ConnectionTrait>(
    conn: &C,
    promotion_id: &str,
    rider_id: &str,
    needs_first_ride: bool,
) -> Result<RiderFacts, AppError> {
    let active = promotion_redemptions::Entity::find()
        .filter(promotion_redemptions::Column::PromotionId.eq(promotion_id))
        .filter(promotion_redemptions::Column::RiderId.eq(rider_id))
        .filter(
            promotion_redemptions::Column::State.ne(RedemptionState::Released),
        )
        .count(conn)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let has_completed_ride = if needs_first_ride {
        rider_has_completed_ride(conn, rider_id).await?
    } else {
        false
    };

    Ok(RiderFacts {
        active_redemptions: active as i64,
        has_completed_ride,
    })
}

/// Whether this rider counts as a returning rider for first-ride offers.
///
/// Account age is the obvious signal and the useless one: deleting and
/// recreating an account is free, and first-ride offers are the main fraud
/// target in this market. So the question is asked of the PERSON, not the
/// account — has anyone with this phone or this device completed a ride, or
/// already taken a first-ride promotion?
///
/// `EXISTS` rather than a count: it is a yes/no question and a rider may have
/// thousands of rides.
async fn rider_has_completed_ride<C: ConnectionTrait>(
    conn: &C,
    rider_id: &str,
) -> Result<bool, AppError> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        SELECT EXISTS (
            -- This account has ridden.
            SELECT 1 FROM ride
             WHERE customer_id = $1 AND status = 'Completed'

            UNION ALL

            -- Or another account sharing this person's phone or device has,
            -- which is the delete-and-reinstall path.
            SELECT 1
              FROM ride r
              JOIN customer c ON c.id = r.customer_id
              JOIN profile  p ON p.id = r.customer_id
             WHERE r.status = 'Completed'
               AND r.customer_id <> $1
               AND (
                     c.phone_hash = (SELECT phone_hash FROM customer WHERE id = $1)
                     OR (
                          p.client_device_id IS NOT NULL
                          AND p.client_device_id =
                              (SELECT client_device_id FROM profile WHERE id = $1)
                        )
                   )

            UNION ALL

            -- Or a first-ride promotion has already been taken on this phone
            -- or device, even if that ride never completed.
            SELECT 1
              FROM promotion_redemptions pr
              JOIN promotions pm ON pm.id = pr.promotion_id
             WHERE pm.first_ride_only
               AND pr.state <> 'released'
               AND pr.rider_id <> $1
               AND (
                     (pr.phone_hash IS NOT NULL AND pr.phone_hash =
                        (SELECT phone_hash FROM customer WHERE id = $1))
                     OR (pr.device_id IS NOT NULL AND pr.device_id =
                        (SELECT client_device_id FROM profile WHERE id = $1))
                   )
        ) AS found
        "#,
        vec![Value::String(Some(Box::new(rider_id.to_string())))],
    );

    let row = ExistsResult::find_by_statement(stmt)
        .one(conn)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    Ok(row.map(|r| r.found).unwrap_or(false))
}

/// The rider's phone hash and device id, snapshotted onto a redemption so the
/// check above still works after an account is deleted.
pub async fn rider_identity_anchors(
    db: &Database,
    rider_id: &str,
) -> (Option<String>, Option<String>) {
    #[derive(Debug, FromQueryResult)]
    struct Anchors {
        phone_hash: Option<String>,
        client_device_id: Option<String>,
    }

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        SELECT c.phone_hash, p.client_device_id
          FROM profile p
          LEFT JOIN customer c ON c.id = p.id
         WHERE p.id = $1
        "#,
        vec![Value::String(Some(Box::new(rider_id.to_string())))],
    );

    match Anchors::find_by_statement(stmt).one(db.conn()).await {
        Ok(Some(a)) => (a.phone_hash, a.client_device_id),
        // Anchors are an abuse control, not a correctness requirement — a
        // lookup failure must not stop a rider booking a ride.
        _ => (None, None),
    }
}

/// Whether a database error is one of the two uniqueness guards we expect to
/// lose races against: the one-promotion-per-ride index, or the per-rider cap
/// trigger (which raises with the same SQLSTATE deliberately).
fn is_uniqueness_conflict(err: &sea_orm::DbErr) -> bool {
    let msg = err.to_string();
    msg.contains("duplicate key value")
        || msg.contains("per-rider redemption cap reached")
}

/// Recomputes each campaign's counters from its redemption rows so the reaper
/// can compare them against the stored values. Any difference means a
/// transaction boundary is wrong somewhere and is reported as critical.
pub async fn budget_reconciliation(
    db: &Database,
) -> Result<Vec<BudgetDrift>, AppError> {
    #[derive(Debug, FromQueryResult)]
    struct DriftRow {
        promotion_id: String,
        recorded_spent: i64,
        actual_spent: i64,
        recorded_count: i32,
        actual_count: i64,
    }

    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"
        SELECT
            p.id AS promotion_id,
            p.budget_spent AS recorded_spent,
            COALESCE(SUM(
                CASE r.state
                    WHEN 'reserved' THEN r.estimated_discount
                    WHEN 'applied'  THEN COALESCE(r.final_discount, r.estimated_discount)
                    ELSE 0
                END
            ), 0)::bigint AS actual_spent,
            p.redemption_count AS recorded_count,
            COUNT(r.id) FILTER (WHERE r.state <> 'released')::bigint AS actual_count
        FROM promotions p
        LEFT JOIN promotion_redemptions r ON r.promotion_id = p.id
        GROUP BY p.id, p.budget_spent, p.redemption_count
        "#,
    );

    let rows = DriftRow::find_by_statement(stmt)
        .all(db.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    Ok(rows
        .into_iter()
        .map(|r| BudgetDrift {
            promotion_id: r.promotion_id,
            recorded_spent: r.recorded_spent,
            actual_spent: r.actual_spent,
            recorded_count: r.recorded_count,
            actual_count: r.actual_count,
        })
        .collect())
}

/// Reservations stuck in `reserved` past `ttl_minutes` whose booking can no
/// longer complete. Dispatch has no terminal "no driver found" status, so
/// without this sweep an abandoned search would hold campaign budget forever
/// (D6).
pub async fn find_stale_reservations(
    db: &Database,
    ttl_minutes: i64,
) -> Result<Vec<promotion_redemptions::Model>, AppError> {
    let cutoff =
        Utc::now().fixed_offset() - chrono::Duration::minutes(ttl_minutes);

    // Columns are listed explicitly with the enum ones cast to text: the
    // entity's enums are String-backed, and a bare `r.*` hands back native
    // Postgres enum values that the decoder rejects.
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        SELECT r.id, r.promotion_id, r.rider_id, r.ride_id,
               r.state::text AS state,
               r.estimated_discount, r.final_discount,
               r.original_fare, r.final_fare,
               r.release_reason::text AS release_reason,
               r.phone_hash, r.device_id, r.reserved_at, r.resolved_at
        FROM promotion_redemptions r
        LEFT JOIN ride_requests rr ON rr.id = r.ride_id
        WHERE r.state = 'reserved'
          AND r.reserved_at < $1
          -- Either dispatch never created a request row (no driver was ever
          -- offered the ride), or it reached a state that will never settle.
          AND (
                rr.id IS NULL
                OR rr.request_status IN ('Canceled', 'Expired', 'Failed')
              )
        "#,
        vec![Value::ChronoDateTimeWithTimeZone(Some(Box::new(cutoff)))],
    );

    promotion_redemptions::Model::find_by_statement(stmt)
        .all(db.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))
}
