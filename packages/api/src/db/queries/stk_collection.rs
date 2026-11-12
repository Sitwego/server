//! M-Pesa STK collection (drivers paying their subscription) as a state
//! machine on the `ipn` table:
//!
//! ```text
//!   pending ──(paid ≥ expected)──▶ success      (subscription reset, once)
//!      │──────(paid < expected)──▶ underpaid    (nothing reset; needs review)
//!      └──────(not paid)─────────▶ failed | canceled
//! ```
//!
//! The row is written when the prompt is sent, with the amount the SERVER
//! asked for. A callback is only ever applied to a row still `pending`, under
//! a row lock, so a duplicate, replayed or forged-after-the-fact callback
//! changes nothing. Before this the row was written only after a success
//! callback, and the callback cleared the debt whatever amount it carried.

use chrono::{DateTime, Duration, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use rust_decimal::Decimal;
use sea_orm::{
    ActiveValue, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait,
    IsolationLevel, QueryFilter, QueryOrder, QuerySelect, Statement,
    TransactionTrait, Value, sea_query::OnConflict,
};
use utils::gen_strings::ulid_string;

use crate::queries::bussines::SubscriptionsPlans;
use crate::schemas::ipn;

pub const STK_PENDING: &str = "pending";
pub const STK_SUCCESS: &str = "success";
pub const STK_UNDERPAID: &str = "underpaid";

/// A prompt that M-Pesa accepted, about to be awaited.
#[derive(Debug, Clone)]
pub struct PendingStk {
    pub driver_id: String,
    pub subscription_id: String,
    pub checkout_request_id: String,
    pub merchant_request_id: String,
    pub expected_amount: Decimal,
    pub phone_number: String,
}

/// The fields of an `stkCallback` this flow acts on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StkCallback {
    pub checkout_request_id: String,
    pub merchant_request_id: String,
    pub result_code: Option<i64>,
    pub result_desc: Option<String>,
    pub amount: Option<Decimal>,
    pub receipt: Option<String>,
    pub transaction_date: Option<i64>,
    pub phone_number: Option<String>,
}

/// What a callback did. Every variant is answered 200 to Safaricom; the
/// distinction is for logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StkResolution {
    /// Paid in full; the subscription was reset.
    Credited,
    /// Money arrived but less than was asked for. Nothing was reset.
    Underpaid,
    /// Not paid (cancelled, wrong PIN, timeout, ...).
    NotPaid,
    /// The row had already left `pending`: a Safaricom retry or a replay.
    AlreadyResolved,
    /// No prompt of ours has this checkout id.
    Unknown,
    /// The checkout id is ours but the merchant id is not the one M-Pesa
    /// gave us for it.
    Mismatch,
}

/// The status a callback moves a pending row to. Pure, so the money rule is
/// testable without a database.
pub fn stk_outcome(
    result_code: Option<i64>,
    paid: Option<Decimal>,
    expected: Decimal,
) -> &'static str {
    match (result_code, paid) {
        (Some(0), Some(paid)) if paid >= expected => STK_SUCCESS,
        (Some(0), _) => STK_UNDERPAID,
        (Some(1032), _) => "canceled",
        _ => "failed",
    }
}

pub trait StkCollectionQueries {
    /// The driver's own subscription and what it owes.
    fn payable_subscription(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<(String, Decimal)>, AppError>,
    > + Send;

    /// The newest still-pending prompt for this driver and phone sent after
    /// `since` — a retried "pay" tap reuses it instead of sending another.
    fn pending_stk_since(
        &self,
        driver_id: &str,
        phone_number: &str,
        since: DateTime<Utc>,
    ) -> impl std::future::Future<Output = Result<Option<ipn::Model>, AppError>> + Send;

    /// Writes the `pending` row. Idempotent on the checkout id: `Ok(false)`
    /// when one already exists.
    fn record_pending_stk(
        &self,
        pending: PendingStk,
    ) -> impl std::future::Future<Output = Result<bool, AppError>> + Send;

    /// Applies a callback to its pending row, at most once.
    fn resolve_stk(
        &self,
        callback: StkCallback,
    ) -> impl std::future::Future<Output = Result<StkResolution, AppError>> + Send;

    /// The row id of a SUCCESSFUL payment by this driver, for the app's poll.
    fn paid_stk(
        &self,
        driver_id: &str,
        checkout_request_id: &str,
    ) -> impl std::future::Future<Output = Result<Option<String>, AppError>> + Send;
}

fn db_err(err: impl std::fmt::Display) -> AppError {
    AppError::DatabaseError(err.to_string())
}

impl StkCollectionQueries for Database {
    async fn payable_subscription(
        &self,
        driver_id: &str,
    ) -> Result<Option<(String, Decimal)>, AppError> {
        // The narrow read, not the full model: see `DriverSubscription`.
        let sub = self.driver_subscription(driver_id).await.map_err(db_err)?;
        Ok(sub.map(|s| (s.id, s.amount_due)))
    }

    async fn pending_stk_since(
        &self,
        driver_id: &str,
        phone_number: &str,
        since: DateTime<Utc>,
    ) -> Result<Option<ipn::Model>, AppError> {
        ipn::Entity::find()
            .filter(ipn::Column::DriverId.eq(driver_id))
            .filter(ipn::Column::PhoneNumber.eq(phone_number))
            .filter(ipn::Column::PaymentStatus.eq(STK_PENDING))
            .filter(ipn::Column::CreatedAt.gt(since))
            .order_by_desc(ipn::Column::CreatedAt)
            .one(self.conn())
            .await
            .map_err(db_err)
    }

    async fn record_pending_stk(
        &self,
        pending: PendingStk,
    ) -> Result<bool, AppError> {
        let inserted = ipn::Entity::insert(ipn::ActiveModel {
            id: ActiveValue::Set(ulid_string()),
            checkout_request_id: ActiveValue::Set(pending.checkout_request_id),
            merchant_request_id: ActiveValue::Set(pending.merchant_request_id),
            amount: ActiveValue::Set(Some(Decimal::ZERO)),
            currency: ActiveValue::Set("KES".to_string()),
            payment_status: ActiveValue::Set(STK_PENDING.to_string()),
            payment_method: ActiveValue::Set("mpesa".to_string()),
            created_at: ActiveValue::Set(Utc::now().into()),
            updated_at: ActiveValue::Set(Utc::now().into()),
            transaction_date: ActiveValue::Set(0),
            phone_number: ActiveValue::Set(Some(pending.phone_number)),
            driver_id: ActiveValue::Set(pending.driver_id),
            subscription_id: ActiveValue::Set(Some(pending.subscription_id)),
            expected_amount: ActiveValue::Set(Some(pending.expected_amount)),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::column(ipn::Column::CheckoutRequestId)
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(self.conn())
        .await
        .map_err(db_err)?;
        Ok(inserted == 1)
    }

    async fn resolve_stk(
        &self,
        callback: StkCallback,
    ) -> Result<StkResolution, AppError> {
        let tx = self
            .conn()
            .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
            .await
            .map_err(db_err)?;

        let result = async {
            let Some(row) = ipn::Entity::find()
                .filter(
                    ipn::Column::CheckoutRequestId
                        .eq(callback.checkout_request_id.clone()),
                )
                .lock_exclusive()
                .one(&tx)
                .await
                .map_err(db_err)?
            else {
                return Ok(StkResolution::Unknown);
            };

            if row.payment_status != STK_PENDING {
                return Ok(StkResolution::AlreadyResolved);
            }
            if row.merchant_request_id != callback.merchant_request_id {
                return Ok(StkResolution::Mismatch);
            }

            // Pre-state-machine rows have no expected amount, but they are
            // never `pending`, so this only guards a hand-edited row — and
            // then demanding a positive payment is the safe reading.
            let expected = row.expected_amount.unwrap_or(Decimal::ONE);
            let status =
                stk_outcome(callback.result_code, callback.amount, expected);
            let now = Utc::now();

            tx.execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ipn SET payment_status = $1, amount = $2, \
                 mpesa_receipt_number = $3, transaction_date = $4, \
                 result_desc = $5, \
                 phone_number = COALESCE($6, phone_number) \
                 WHERE id = $7",
                vec![
                    status.into(),
                    callback.amount.unwrap_or(Decimal::ZERO).into(),
                    Value::String(callback.receipt.map(Box::new)),
                    callback.transaction_date.unwrap_or(0).into(),
                    Value::String(callback.result_desc.map(Box::new)),
                    Value::String(callback.phone_number.map(Box::new)),
                    row.id.clone().into(),
                ],
            ))
            .await
            .map_err(db_err)?;

            match status {
                STK_SUCCESS => {}
                STK_UNDERPAID => return Ok(StkResolution::Underpaid),
                _ => return Ok(StkResolution::NotPaid),
            }

            // The same reset `reset_subscription` performs, scoped to the
            // driver who sent the prompt and inside this transaction, so the
            // payment and its effect commit or fail together.
            let reset = tx
                .execute(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    "UPDATE subscriptions SET amount_due = 0, updated_at = $1, \
                     plan_start_date = $1, plan_end_date = $2, \
                     last_billed_at = $1, last_accrued_at = $1 \
                     WHERE id = $3 AND driver_id = $4",
                    vec![
                        now.into(),
                        (now + Duration::days(7)).into(),
                        row.subscription_id.clone().unwrap_or_default().into(),
                        row.driver_id.clone().into(),
                    ],
                ))
                .await
                .map_err(db_err)?;
            if reset.rows_affected() == 0 {
                tracing::error!(
                    tag = "mpesa_stk_paid_no_subscription",
                    ipn_id = %row.id,
                    driver_id = %row.driver_id,
                    "Payment succeeded but its subscription no longer exists"
                );
            }
            Ok(StkResolution::Credited)
        }
        .await;

        match result {
            Ok(resolution) => {
                tx.commit().await.map_err(db_err)?;
                Ok(resolution)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    async fn paid_stk(
        &self,
        driver_id: &str,
        checkout_request_id: &str,
    ) -> Result<Option<String>, AppError> {
        let row = ipn::Entity::find()
            .filter(ipn::Column::CheckoutRequestId.eq(checkout_request_id))
            .filter(ipn::Column::DriverId.eq(driver_id))
            .filter(ipn::Column::PaymentStatus.eq(STK_SUCCESS))
            .one(self.conn())
            .await
            .map_err(db_err)?;
        Ok(row.map(|r| r.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_payment_succeeds() {
        assert_eq!(
            stk_outcome(Some(0), Some(Decimal::from(200)), Decimal::from(200)),
            STK_SUCCESS
        );
        assert_eq!(
            stk_outcome(Some(0), Some(Decimal::from(250)), Decimal::from(200)),
            STK_SUCCESS
        );
    }

    #[test]
    fn a_shilling_short_is_not_a_payment_in_full() {
        assert_eq!(
            stk_outcome(Some(0), Some(Decimal::from(199)), Decimal::from(200)),
            STK_UNDERPAID
        );
        assert_eq!(
            stk_outcome(Some(0), Some(Decimal::ONE), Decimal::from(200)),
            STK_UNDERPAID
        );
    }

    /// A "success" with no Amount item is exactly what a hand-written forgery
    /// looks like. It must not clear anything.
    #[test]
    fn success_without_an_amount_clears_nothing() {
        assert_eq!(
            stk_outcome(Some(0), None, Decimal::from(200)),
            STK_UNDERPAID
        );
    }

    #[test]
    fn unpaid_results_never_succeed() {
        assert_eq!(
            stk_outcome(
                Some(1032),
                Some(Decimal::from(200)),
                Decimal::from(200)
            ),
            "canceled"
        );
        assert_eq!(stk_outcome(Some(2001), None, Decimal::from(200)), "failed");
        assert_eq!(
            stk_outcome(None, Some(Decimal::from(200)), Decimal::from(200)),
            "failed"
        );
    }
}
