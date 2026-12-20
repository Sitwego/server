//! Driver Standby routes (`crate::standby`). Everything answers 404 while
//! `DRIVER_STANDBY_ENABLED` is off. The driver is always the one signed in.

use std::sync::Arc;

use axum::{Extension, Json, http::StatusCode};
use chrono::Utc;
use redis_store::r_types::AppError;
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::APIContext;
use crate::queries::drivers::DriverQueries;
use crate::queries::standby::{self as store, Choice, SaveOutcome};
use crate::queries::work_eligibility::driver_work_block;
use crate::standby::{
    Hours, MAX_AREAS, MAX_SLOTS, OffReason, Slot, Window, window_at,
};
use crate::types::{DriverId, VehicleCategory};

fn ensure_enabled(ctx: &APIContext) -> Result<(), AppError> {
    if ctx.config.driver_standby_enabled {
        Ok(())
    } else {
        Err(AppError::NotFound("Not found".into()))
    }
}

#[derive(Debug, Serialize)]
pub struct AreaChoice {
    id: String,
    name: String,
    selected: bool,
}

#[derive(Debug, Serialize)]
pub struct NextWindow {
    #[serde(flatten)]
    window: Window,
    /// The window is open now.
    active: bool,
}

#[derive(Debug, Serialize)]
pub struct PushReport {
    /// The server has a push token for this account.
    registered: bool,
    /// What the phone last said about showing notifications; null when the
    /// app has not said.
    permission: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct StandbyView {
    /// Alerts are on. Says nothing about whether the phone can show them: see
    /// `push`.
    enabled: bool,
    /// Send back with a change.
    version: i32,
    /// Areas to choose from, and any this driver chose that were retired.
    areas: Vec<AreaChoice>,
    hours: Vec<Hours>,
    /// The window open now, or the next one; null with no hours saved.
    next_window: Option<NextWindow>,
    /// What the driver would be alerted for: the approved categories they
    /// currently serve.
    vehicle_categories: Vec<VehicleCategory>,
    push: PushReport,
    /// Show the introduction: the driver may use Standby and has neither
    /// turned it on nor dismissed this.
    show_intro: bool,
    /// Why this driver can't turn Standby on, if they can't.
    blocked_reason: Option<&'static str>,
}

async fn view(
    ctx: &APIContext,
    driver_id: &str,
) -> Result<StandbyView, AppError> {
    let standby = store::get(&ctx.db, driver_id).await?;
    let block = driver_work_block(&ctx.db, driver_id)
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;
    let push = store::push_state(&ctx.db, driver_id).await?;
    let areas = store::areas(&ctx.db)
        .await?
        .into_iter()
        .map(|a| (standby.choice.area_ids.contains(&a.id), a))
        .filter(|(selected, a)| a.active || *selected)
        .map(|(selected, a)| AreaChoice {
            id: a.id,
            name: a.name,
            selected,
        })
        .collect();
    let vehicle_categories = ctx
        .db
        .get_driver_categories(&DriverId(driver_id.to_owned()))
        .await?
        .into_iter()
        .filter(|c| c.is_active)
        .map(|c| c.category)
        .collect();
    let now = Utc::now();
    Ok(StandbyView {
        enabled: standby.choice.enabled,
        version: standby.version,
        areas,
        hours: standby.choice.slots.iter().map(|s| s.hours()).collect(),
        next_window: window_at(&standby.choice.slots, now).map(|window| {
            NextWindow {
                active: window.starts_at <= now,
                window,
            }
        }),
        vehicle_categories,
        push: PushReport {
            registered: push.registered,
            permission: push.permission,
        },
        show_intro: block.is_none() && !standby.answered,
        blocked_reason: block.map(|b| b.message()),
    })
}

/// `GET /driver/standby`
pub async fn get(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<Json<StandbyView>, AppError> {
    ensure_enabled(&ctx)?;
    view(&ctx, &driver_id).await.map(Json)
}

#[derive(Debug, Deserialize)]
pub struct SaveBody {
    /// The `version` this edit started from.
    version: i32,
    enabled: bool,
    area_ids: Vec<String>,
    hours: Vec<Hours>,
}

impl SaveBody {
    fn choice(self) -> Result<Choice, &'static str> {
        let slots = self
            .hours
            .iter()
            .map(Slot::parse)
            .collect::<Result<Vec<_>, _>>()?;
        let choice = Choice::new(self.enabled, self.area_ids, slots);
        if choice.area_ids.len() > MAX_AREAS {
            return Err("Too many areas");
        }
        if choice.slots.len() > MAX_SLOTS {
            return Err("Too many sets of hours");
        }
        if choice.enabled && !choice.is_set_up() {
            return Err("Choose at least one area and one set of hours");
        }
        Ok(choice)
    }
}

/// `PUT /driver/standby`: replaces the driver's choice and returns it.
///
/// 409 when it changed since `version` (read it again), or when turning it on
/// during a shift (end the shift with `/go-offline?standby=true` instead).
pub async fn save(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
    Json(body): Json<SaveBody>,
) -> Result<Json<StandbyView>, AppError> {
    ensure_enabled(&ctx)?;
    let version = body.version;
    let choice =
        body.choice().map_err(|e| AppError::ValidationError(e.into()))?;
    // Checked whatever DRIVER_ELIGIBILITY_ENFORCED says: an alert asks the
    // driver to come and work. Turning it off is never refused.
    if choice.enabled
        && let Some(block) = driver_work_block(&ctx.db, &driver_id)
            .await
            .map_err(|e| AppError::DatabaseError(e.to_string()))?
    {
        return Err(AppError::Forbidden(block.message().into()));
    }
    match store::save(&ctx.db, &driver_id, version, &choice).await? {
        SaveOutcome::Saved => info!(
            tag = "driver_standby",
            driver_id,
            enabled = choice.enabled,
            areas = choice.area_ids.len(),
            "Standby saved"
        ),
        SaveOutcome::Unchanged => {}
        SaveOutcome::Stale => {
            return Err(AppError::Conflict(
                "Your Standby settings changed on another screen. Open them again."
                    .into(),
            ));
        }
        SaveOutcome::UnknownArea => {
            return Err(AppError::ValidationError(
                "One of these areas is not available".into(),
            ));
        }
        SaveOutcome::Online => {
            return Err(AppError::Conflict(
                "Go offline before turning on Standby".into(),
            ));
        }
    }
    view(&ctx, &driver_id).await.map(Json)
}

/// `POST /driver/standby/dismiss-intro`
pub async fn dismiss_intro(
    Extension(ctx): Extension<Arc<APIContext>>,
    Extension(driver_id): Extension<String>,
) -> Result<StatusCode, AppError> {
    ensure_enabled(&ctx)?;
    store::decline(&ctx.db, &driver_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Going online ends Standby. Runs whether or not the feature is on, so that
/// turning it back on can't revive a choice the driver has since moved past.
/// Never fails going online: a driver with a session open gets no alerts.
pub async fn went_online(ctx: &APIContext, driver_id: &str) {
    if let Err(err) =
        store::turn_off_for_shift(&ctx.db, driver_id, OffReason::WentOnline)
            .await
    {
        error!(tag = "driver_standby", driver_id, error = ?err, "failed to pause Standby");
    }
}

/// Ending a shift: into Standby if the driver chose that and may, otherwise
/// plainly offline. An error means they may still be sent alerts, so the
/// caller must not report success.
pub async fn went_offline(
    ctx: &APIContext,
    driver_id: &str,
    chose_standby: bool,
) -> Result<(), AppError> {
    if chose_standby && ctx.config.driver_standby_enabled {
        let block = driver_work_block(&ctx.db, driver_id)
            .await
            .map_err(|e| AppError::DatabaseError(e.to_string()))?;
        if block.is_none() {
            let on = store::turn_on_after_shift(&ctx.db, driver_id).await?;
            info!(
                tag = "driver_standby",
                driver_id, on, "Shift ended into Standby"
            );
            return Ok(());
        }
    }
    store::turn_off_for_shift(&ctx.db, driver_id, OffReason::WentOffline)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(enabled: bool, areas: usize, hours: usize) -> SaveBody {
        SaveBody {
            version: 0,
            enabled,
            area_ids: (0..areas).map(|n| format!("area-{n}")).collect(),
            hours: (0..hours)
                .map(|n| Hours {
                    days: vec![1],
                    start: format!("{n:02}:00"),
                    end: "23:00".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn turning_on_needs_an_area_and_hours_but_saving_does_not() {
        assert!(body(true, 1, 1).choice().is_ok());
        assert!(body(true, 0, 1).choice().is_err());
        assert!(body(true, 1, 0).choice().is_err());
        assert!(body(false, 0, 0).choice().is_ok());
    }

    #[test]
    fn choices_are_bounded() {
        assert!(body(false, MAX_AREAS, MAX_SLOTS).choice().is_ok());
        assert!(body(false, MAX_AREAS + 1, 1).choice().is_err());
        assert!(body(false, 1, MAX_SLOTS + 1).choice().is_err());
    }
}
