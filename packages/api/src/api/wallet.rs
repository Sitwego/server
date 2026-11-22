//! Driver cash wallet (driver-facing read endpoints).
//!
//! Cash referral rewards and the platform's share of discounted rides land
//! here (see `queries::wallet::credit_wallet`), so the driver needs a way to
//! see the balance, the ledger, and what the money was for:
//!   * `GET /driver/wallet`                   — current balance.
//!   * `GET /driver/wallet/transactions`      — paginated ledger, newest first.
//!   * `GET /driver/wallet/discounted-rides`  — the discounted rides behind it,
//!     each marked with whether its share has reached the driver yet.

use std::sync::Arc;

use axum::{Extension, Json, extract::Query};
use redis_store::r_types::AppError;
use sea_orm::prelude::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    APIContext,
    queries::{
        promotion_credits::{DiscountedRidesReport, DriverCreditQueries},
        wallet::WalletQueries,
    },
    schemas::wallet_transactions,
};

#[derive(Debug, Serialize)]
pub struct WalletResponse {
    pub balance: Decimal,
    pub currency: &'static str,
}

/// `GET /driver/wallet`
///
/// The authenticated driver's wallet balance (zero when no wallet exists yet).
pub async fn get_wallet(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(profile_id): Extension<String>,
) -> Result<Json<WalletResponse>, AppError> {
    let balance = ctx
        .db
        .get_wallet_balance(&profile_id)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(WalletResponse {
        balance,
        currency: "KES",
    }))
}

#[derive(Debug, Deserialize)]
pub struct LedgerQuery {
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

/// `GET /driver/wallet/transactions?limit=&offset=`
///
/// Paginated wallet ledger for the authenticated driver, newest first.
pub async fn get_wallet_transactions(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(profile_id): Extension<String>,
    Query(q): Query<LedgerQuery>,
) -> Result<Json<Vec<wallet_transactions::Model>>, AppError> {
    let limit = q.limit.unwrap_or(20).min(100);
    let offset = q.offset.unwrap_or(0);
    let txns = ctx
        .db
        .get_wallet_transactions(&profile_id, limit, offset)
        .await
        .map_err(|e| AppError::InternalError(e.to_string()))?;
    Ok(Json(txns))
}

/// `GET /driver/wallet/discounted-rides?limit=&offset=`
///
/// Every ride the authenticated driver drove at a discounted fare, newest
/// first, each carrying whether Sitwego's share has reached them yet — plus
/// counts over the driver's whole history, not just the page.
///
/// The list keeps rides that have already been withdrawn. A driver who cashes
/// out should not watch the record of what the money was for disappear with it.
pub async fn get_discounted_rides(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(profile_id): Extension<String>,
    Query(q): Query<LedgerQuery>,
) -> Result<Json<DiscountedRidesReport>, AppError> {
    let limit = q.limit.unwrap_or(20).min(100);
    let offset = q.offset.unwrap_or(0);
    let report =
        ctx.db.get_discounted_rides(&profile_id, limit, offset).await?;
    Ok(Json(report))
}
