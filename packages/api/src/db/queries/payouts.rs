//! Driver payouts — the database side of moving money out of a wallet.
//!
//! Everything here exists to make one guarantee: **a driver's balance can be
//! spent at most once, and money that does not arrive comes back.**
//!
//! The rule that buys it is *debit at request time*. [`request_payout`] locks
//! the wallet row, checks the balance, writes the debit and inserts the payout
//! row in a single transaction — all before any network call happens. The
//! obvious alternative, debiting when M-Pesa confirms success, is wrong: two
//! concurrent requests would each read the same balance, each pass the check,
//! and each be sent, and the wallet would go negative by the second amount.
//!
//! The mirror of that rule is [`reverse_payout`]: a failed or timed-out payout
//! credits the money back, keyed on the payout id so a retried callback cannot
//! credit twice.

use chrono::{DateTime, FixedOffset, Utc};
use db_store::Database;
use redis_store::r_types::AppError;
use rust_decimal::Decimal;
use sea_orm::{
    ActiveEnum, ActiveValue, ColumnTrait, ConnectionTrait, DatabaseTransaction,
    DbBackend, EntityTrait, FromQueryResult, IsolationLevel, QueryFilter,
    QueryOrder, QuerySelect, Statement, TransactionTrait, Value,
};
use utils::gen_strings::ulid_string;

use crate::schemas::driver_payouts::{self, PayoutState};
use crate::schemas::driver_wallets;

/// Why a withdrawal was refused, so the handler can map it to the right status
/// and the driver gets a sentence they can act on rather than "error".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayoutRejection {
    /// Asked for less than the configured minimum.
    BelowMinimum { minimum: i64 },
    /// Asked for more than the wallet holds.
    InsufficientBalance { balance: Decimal },
    /// Would exceed the rolling daily cap.
    DailyCapReached { cap: i64, already: Decimal },
    /// A payout is already in flight; its outcome must land first.
    AlreadyInFlight,
}

impl PayoutRejection {
    pub fn message(&self) -> String {
        match self {
            PayoutRejection::BelowMinimum { minimum } => format!(
                "The smallest withdrawal is KES {minimum}. Let your balance build up a little more."
            ),
            PayoutRejection::InsufficientBalance { balance } => {
                format!("Your wallet holds KES {balance}.")
            }
            PayoutRejection::DailyCapReached { cap, already } => format!(
                "You can withdraw KES {cap} a day and have already withdrawn KES {already} today."
            ),
            // Deliberately not "try again": a second request while one is in
            // flight is exactly what must not happen, and the driver's money is
            // not lost, only pending.
            PayoutRejection::AlreadyInFlight => {
                "A withdrawal is already on its way. It will land shortly."
                    .to_string()
            }
        }
    }
}

/// Limits applied to a withdrawal, read from config so they can be tuned
/// without a deploy of new logic.
#[derive(Debug, Clone, Copy)]
pub struct PayoutLimits {
    pub minimum: i64,
    pub daily_cap: i64,
}

pub trait PayoutQueries {
    /// Reserve a payout: debit the wallet and record the intent, atomically.
    ///
    /// Returns the payout row on success. The caller then sends it to M-Pesa
    /// and calls [`PayoutQueries::mark_payout_acked`] (or, if the request
    /// itself fails, [`PayoutQueries::reverse_payout`]).
    ///
    /// The money is gone from the balance the moment this returns — that is the
    /// point. A payout that is never sent must be reversed explicitly.
    fn request_payout(
        &self,
        driver_id: &str,
        amount: Decimal,
        msisdn: &str,
        limits: PayoutLimits,
    ) -> impl std::future::Future<
        Output = Result<
            Result<driver_payouts::Model, PayoutRejection>,
            AppError,
        >,
    > + Send;

    /// Record M-Pesa's synchronous acknowledgement. Not a payment — see
    /// `schemas::driver_payouts::PayoutState`.
    fn mark_payout_acked(
        &self,
        payout_id: &str,
        conversation_id: &str,
    ) -> impl std::future::Future<Output = Result<(), AppError>> + Send;

    /// Apply a terminal outcome from the result callback (or a Transaction
    /// Status query). Reverses the wallet debit for every non-`Paid` outcome.
    ///
    /// Idempotent: guarded on the payout still being in flight, so a replayed
    /// callback is a no-op rather than a second reversal.
    fn resolve_payout(
        &self,
        originator_conversation_id: &str,
        outcome: PayoutOutcome,
    ) -> impl std::future::Future<Output = Result<bool, AppError>> + Send;

    /// Reverse a payout that was never successfully sent, e.g. the B2C call
    /// itself errored. Same idempotency guard as [`resolve_payout`].
    fn reverse_payout(
        &self,
        payout_id: &str,
        reason: &str,
    ) -> impl std::future::Future<Output = Result<bool, AppError>> + Send;

    /// Payouts still in flight and older than `older_than_minutes`, for the
    /// reconciliation job.
    fn stale_payouts(
        &self,
        older_than_minutes: i64,
        limit: u64,
    ) -> impl std::future::Future<
        Output = Result<Vec<driver_payouts::Model>, AppError>,
    > + Send;

    /// A driver's payout history, newest first.
    fn payout_history(
        &self,
        driver_id: &str,
        limit: u64,
        offset: u64,
    ) -> impl std::future::Future<
        Output = Result<Vec<driver_payouts::Model>, AppError>,
    > + Send;
}

/// A terminal result for a payout.
#[derive(Debug, Clone)]
pub struct PayoutOutcome {
    pub state: PayoutState,
    pub result_code: Option<i32>,
    pub result_desc: Option<String>,
    pub mpesa_receipt_number: Option<String>,
}

impl PayoutOutcome {
    pub fn paid(receipt: Option<String>, desc: Option<String>) -> Self {
        Self {
            state: PayoutState::Paid,
            result_code: Some(0),
            result_desc: desc,
            mpesa_receipt_number: receipt,
        }
    }

    pub fn failed(code: Option<i32>, desc: Option<String>) -> Self {
        Self {
            state: PayoutState::Failed,
            result_code: code,
            result_desc: desc,
            mpesa_receipt_number: None,
        }
    }

    pub fn timed_out(desc: Option<String>) -> Self {
        Self {
            state: PayoutState::TimedOut,
            result_code: None,
            result_desc: desc,
            mpesa_receipt_number: None,
        }
    }
}

#[derive(Debug, FromQueryResult)]
struct WithdrawnToday {
    total: Option<Decimal>,
}

impl PayoutQueries for Database {
    async fn request_payout(
        &self,
        driver_id: &str,
        amount: Decimal,
        msisdn: &str,
        limits: PayoutLimits,
    ) -> Result<Result<driver_payouts::Model, PayoutRejection>, AppError> {
        if amount < Decimal::from(limits.minimum) {
            return Ok(Err(PayoutRejection::BelowMinimum {
                minimum: limits.minimum,
            }));
        }

        let driver_id = driver_id.to_string();
        let msisdn = msisdn.to_string();

        let tx = self
            .conn()
            .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let result =
            request_in_txn(&tx, &driver_id, amount, &msisdn, limits).await;

        match result {
            Ok(outcome) => {
                tx.commit()
                    .await
                    .map_err(|err| AppError::DatabaseError(err.to_string()))?;
                Ok(outcome)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    async fn mark_payout_acked(
        &self,
        payout_id: &str,
        conversation_id: &str,
    ) -> Result<(), AppError> {
        self.conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"
                UPDATE driver_payouts
                   SET state = 'acked'::payout_state,
                       conversation_id = $2
                 WHERE id = $1
                   AND state = 'requested'::payout_state
                "#,
                vec![
                    Value::String(Some(Box::new(payout_id.to_string()))),
                    Value::String(Some(Box::new(conversation_id.to_string()))),
                ],
            ))
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(())
    }

    async fn resolve_payout(
        &self,
        originator_conversation_id: &str,
        outcome: PayoutOutcome,
    ) -> Result<bool, AppError> {
        let occ_id = originator_conversation_id.to_string();

        let tx = self
            .conn()
            .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let result = async {
            // Lock the payout and confirm it is still in flight. A callback for
            // a payout already resolved is a replay — Safaricom retries — and
            // must change nothing, or a second reversal would credit the driver
            // money they never lost.
            let payout = driver_payouts::Entity::find()
                .filter(
                    driver_payouts::Column::OriginatorConversationId
                        .eq(occ_id.clone()),
                )
                .lock_exclusive()
                .one(&tx)
                .await
                .map_err(|err| AppError::DatabaseError(err.to_string()))?;

            let Some(payout) = payout else {
                // Unknown correlation id. Not an error to the caller: we return
                // 200 to M-Pesa either way, but it is worth a loud log because
                // it means either a forged callback or money we did not send.
                tracing::error!(
                    tag = "payout_unknown_correlation",
                    originator_conversation_id = %occ_id,
                    "Result callback for a payout we have no record of"
                );
                return Ok(false);
            };

            if !payout.state.is_in_flight() {
                return Ok(false);
            }

            apply_outcome(&tx, &payout, &outcome).await?;
            Ok(true)
        }
        .await;

        match result {
            Ok(changed) => {
                tx.commit()
                    .await
                    .map_err(|err| AppError::DatabaseError(err.to_string()))?;
                Ok(changed)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    async fn reverse_payout(
        &self,
        payout_id: &str,
        reason: &str,
    ) -> Result<bool, AppError> {
        let payout_id = payout_id.to_string();
        let reason = reason.to_string();

        let tx = self
            .conn()
            .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let result = async {
            let payout = driver_payouts::Entity::find_by_id(payout_id.clone())
                .lock_exclusive()
                .one(&tx)
                .await
                .map_err(|err| AppError::DatabaseError(err.to_string()))?;

            let Some(payout) = payout else {
                return Ok(false);
            };
            if !payout.state.is_in_flight() {
                return Ok(false);
            }

            apply_outcome(
                &tx,
                &payout,
                &PayoutOutcome::failed(None, Some(reason.clone())),
            )
            .await?;
            Ok(true)
        }
        .await;

        match result {
            Ok(changed) => {
                tx.commit()
                    .await
                    .map_err(|err| AppError::DatabaseError(err.to_string()))?;
                Ok(changed)
            }
            Err(err) => {
                let _ = tx.rollback().await;
                Err(err)
            }
        }
    }

    async fn stale_payouts(
        &self,
        older_than_minutes: i64,
        limit: u64,
    ) -> Result<Vec<driver_payouts::Model>, AppError> {
        let cutoff: DateTime<FixedOffset> = (Utc::now()
            - chrono::Duration::minutes(older_than_minutes))
        .fixed_offset();

        driver_payouts::Entity::find()
            .filter(
                driver_payouts::Column::State
                    .is_in([PayoutState::Requested, PayoutState::Acked]),
            )
            .filter(driver_payouts::Column::RequestedAt.lt(cutoff))
            .order_by_asc(driver_payouts::Column::RequestedAt)
            .limit(limit)
            .all(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }

    async fn payout_history(
        &self,
        driver_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<driver_payouts::Model>, AppError> {
        driver_payouts::Entity::find()
            .filter(driver_payouts::Column::DriverId.eq(driver_id))
            .order_by_desc(driver_payouts::Column::RequestedAt)
            .limit(limit)
            .offset(offset)
            .all(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }
}

/// The body of [`PayoutQueries::request_payout`], split out so the transaction
/// wrapper stays readable.
async fn request_in_txn(
    tx: &DatabaseTransaction,
    driver_id: &str,
    amount: Decimal,
    msisdn: &str,
    limits: PayoutLimits,
) -> Result<Result<driver_payouts::Model, PayoutRejection>, AppError> {
    // Lock the wallet FIRST. Every check below is only meaningful while this
    // row is held: without the lock two concurrent withdrawals both read the
    // same balance, both pass, and the wallet goes negative.
    let wallet = driver_wallets::Entity::find()
        .filter(driver_wallets::Column::DriverId.eq(driver_id))
        .lock_exclusive()
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    let balance = wallet.as_ref().map(|w| w.balance).unwrap_or(Decimal::ZERO);
    if balance < amount {
        return Ok(Err(PayoutRejection::InsufficientBalance { balance }));
    }

    // One in flight at a time. The partial unique index enforces this at the
    // database level too; checking here turns a constraint violation into a
    // sentence the driver can understand.
    let in_flight = driver_payouts::Entity::find()
        .filter(driver_payouts::Column::DriverId.eq(driver_id))
        .filter(
            driver_payouts::Column::State
                .is_in([PayoutState::Requested, PayoutState::Acked]),
        )
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;
    if in_flight.is_some() {
        return Ok(Err(PayoutRejection::AlreadyInFlight));
    }

    // Rolling daily cap. Counts everything not reversed — a payout still in
    // flight counts against the cap, because it may yet succeed.
    let withdrawn =
        WithdrawnToday::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT COALESCE(SUM(amount), 0) AS total
              FROM driver_payouts
             WHERE driver_id = $1
               AND state <> 'failed'::payout_state
               AND state <> 'timed_out'::payout_state
               AND requested_at >= NOW() - INTERVAL '1 day'
            "#,
            vec![Value::String(Some(Box::new(driver_id.to_string())))],
        ))
        .one(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?
        .and_then(|r| r.total)
        .unwrap_or(Decimal::ZERO);

    if withdrawn + amount > Decimal::from(limits.daily_cap) {
        return Ok(Err(PayoutRejection::DailyCapReached {
            cap: limits.daily_cap,
            already: withdrawn,
        }));
    }

    let payout_id = ulid_string();
    let now = Utc::now().fixed_offset();

    // Debit BEFORE the row exists is impossible (we need the id for the
    // reference), and debit AFTER the network call is unsafe, so: insert the
    // row, debit against it, then send. Both happen in this transaction.
    let payout = driver_payouts::ActiveModel {
        id: ActiveValue::Set(payout_id.clone()),
        driver_id: ActiveValue::Set(driver_id.to_string()),
        amount: ActiveValue::Set(amount),
        msisdn: ActiveValue::Set(msisdn.to_string()),
        // Our correlation id. Reusing the payout's own ULID means the callback
        // can be matched without a second lookup table, and the UNIQUE on the
        // column is then the same guarantee as the primary key.
        originator_conversation_id: ActiveValue::Set(payout_id.clone()),
        conversation_id: ActiveValue::Set(None),
        mpesa_receipt_number: ActiveValue::Set(None),
        state: ActiveValue::Set(PayoutState::Requested),
        result_code: ActiveValue::Set(None),
        result_desc: ActiveValue::Set(None),
        requested_at: ActiveValue::Set(now),
        completed_at: ActiveValue::Set(None),
    };

    let payout = driver_payouts::Entity::insert(payout)
        .exec_with_returning(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    crate::queries::wallet::credit_wallet(
        tx,
        driver_id,
        -amount,
        "payout",
        Some(&payout_id),
        now,
    )
    .await
    .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    Ok(Ok(payout))
}

/// Write a terminal state and, for anything but success, return the money.
///
/// Callers must already hold the payout row lock and have confirmed it is in
/// flight; this function does not re-check, so it is not safe to call twice.
async fn apply_outcome(
    tx: &DatabaseTransaction,
    payout: &driver_payouts::Model,
    outcome: &PayoutOutcome,
) -> Result<(), AppError> {
    let now = Utc::now().fixed_offset();

    driver_payouts::Entity::update_many()
        .col_expr(
            driver_payouts::Column::State,
            // `ActiveEnum::to_value`, NOT `to_string`: the latter is strum's
            // Display and yields the Rust variant name ("Paid"), which the
            // Postgres enum rejects. Only `to_value` gives the `string_value`
            // the column is defined with.
            sea_orm::sea_query::Expr::val(outcome.state.to_value())
                .cast_as(sea_orm::sea_query::Alias::new("payout_state")),
        )
        .col_expr(
            driver_payouts::Column::ResultCode,
            sea_orm::sea_query::Expr::value(outcome.result_code),
        )
        .col_expr(
            driver_payouts::Column::ResultDesc,
            sea_orm::sea_query::Expr::value(outcome.result_desc.clone()),
        )
        .col_expr(
            driver_payouts::Column::MpesaReceiptNumber,
            sea_orm::sea_query::Expr::value(
                outcome.mpesa_receipt_number.clone(),
            ),
        )
        .col_expr(
            driver_payouts::Column::CompletedAt,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(driver_payouts::Column::Id.eq(payout.id.clone()))
        .exec(tx)
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

    if outcome.state != PayoutState::Paid {
        // The money never reached the driver, so give it back. Keyed on the
        // payout id against UNIQUE(reference, reference_id): a replayed
        // callback that somehow got past the in-flight guard still cannot
        // credit twice — the insert fails and the whole transaction aborts.
        crate::queries::wallet::credit_wallet(
            tx,
            &payout.driver_id,
            payout.amount,
            "payout_reversal",
            Some(&payout.id),
            now,
        )
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        tracing::warn!(
            tag = "payout_reversed",
            payout_id = %payout.id,
            driver_id = %payout.driver_id,
            amount = %payout.amount,
            state = %outcome.state,
            result_code = ?outcome.result_code,
            "Payout did not complete; wallet balance restored"
        );
    }

    Ok(())
}
