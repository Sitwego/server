use std::sync::Arc;

use crate::{
    APIContext, AppError, DriverId, Result,
    queries::bussines::{SubscriptionsData, SubscriptionsPlans},
    schemas::subscriptions::SubscriptionPlan,
};
use axum::{
    Extension, Json,
    extract::{Path, Query},
    http::{StatusCode, header::HeaderMap},
};
use serde::{Deserialize, Serialize};
use utils::gen_strings::ulid_string;

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InputBody {}
/// Both fields are ignored and kept only so current app builds still parse.
/// A client that chose them could start itself a free trial, or point the
/// upsert at another driver's subscription row and change that driver's plan.
/// Trials are granted by admin activation (`start_driver_trial`).
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QueryData {
    #[serde(default)]
    sub_id: Option<String>,
    #[serde(default)]
    ontrial: bool,
}

/// `POST /create-subscriptions-plan/{plan_id}` — the driver switches plan.
pub async fn create_bs_plan(
    _headers: HeaderMap,
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Query(q): Query<QueryData>,
    Path(plan_id): Path<String>,
    Json(_input_body): Json<InputBody>,
) -> Result<StatusCode, AppError> {
    let own_id = ctx
        .db
        .driver_subscription(&driver_id)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .map(|sub| sub.id);
    if q.ontrial
        || q.sub_id.as_ref().is_some_and(|id| Some(id) != own_id.as_ref())
    {
        tracing::warn!(
            tag = "create_plan_client_fields_ignored",
            driver_id = %driver_id,
            ontrial = q.ontrial,
            client_sub_id = ?q.sub_id,
            "Ignored a client-chosen trial or subscription id"
        );
    }
    let now = chrono::Utc::now();

    ctx.db
        .create_bs_subscription(
            SubscriptionsData {
                driver_id: DriverId(driver_id.to_owned()),
                plan_id,
                free_trial_end_date: None,
                auto_pay_status:
                    crate::schemas::subscriptions::AutoPayStatus::NotSet,
                is_on_free_trial: false,
                // One standard 7-day billing cycle, matching what
                // `reset_subscription` sets after a payment.
                plan_end_date: Some((now + chrono::Duration::days(7)).into()),
                plan_start_date: now.into(),
            },
            own_id.unwrap_or_else(ulid_string),
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    Ok(StatusCode::OK)
}

pub async fn get_bs_subscription(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<SubscriptionPlan>, AppError> {
    let subscription: Option<SubscriptionPlan> = ctx
        .db
        .get_bs_subscription(DriverId(driver_id.to_owned()))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    if let Some(sub) = subscription {
        Ok(Json(sub))
    } else {
        Err(AppError::NotFound("Subscription not found".to_string()))
    }
}
