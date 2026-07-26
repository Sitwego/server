//! `promotion_redemptions` — one row per use of a promotion on a ride.
//!
//! See `202607261200001_promotion_redemptions.sql`. A `Reserved` row already
//! holds budget, so every one of them must terminate in exactly one of
//! `Applied` or `Released` (D6); the reaper releases orphans, which is load
//! bearing because dispatch has no terminal "no driver found" ride status.

use sea_orm::{Set, entity::prelude::*};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};

#[derive(
    Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize,
)]
#[sea_orm(table_name = "promotion_redemptions")]
pub struct Model {
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(26))"
    )]
    pub id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))")]
    pub promotion_id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))")]
    pub rider_id: String,
    /// Shared ULID of the search request / ride request / ride. Not an FK: the
    /// reservation is written at booking, before dispatch creates the
    /// `ride_requests` row and long before `ride` exists.
    #[sea_orm(column_type = "String(StringLen::N(26))", nullable)]
    pub ride_id: Option<String>,
    pub state: RedemptionState,
    /// Priced against the ESTIMATED fare at reservation, in whole KES.
    pub estimated_discount: i64,
    /// Priced against the ACTUAL fare at settlement, in whole KES.
    #[sea_orm(nullable)]
    pub final_discount: Option<i64>,
    #[sea_orm(nullable)]
    pub original_fare: Option<i64>,
    #[sea_orm(nullable)]
    pub final_fare: Option<i64>,
    #[sea_orm(nullable)]
    pub release_reason: Option<ReleaseReason>,
    /// Identity anchors captured at reservation so a deleted-and-recreated
    /// account cannot re-qualify for a first-ride offer.
    #[sea_orm(column_type = "Text", nullable)]
    pub phone_hash: Option<String>,
    #[sea_orm(column_type = "Text", nullable)]
    pub device_id: Option<String>,
    pub reserved_at: DateTimeWithTimeZone,
    #[sea_orm(nullable)]
    pub resolved_at: Option<DateTimeWithTimeZone>,
}

impl Model {
    /// The amount currently held against the campaign budget by this row:
    /// the settled discount once applied, the estimate while still reserved,
    /// and nothing at all once released.
    pub fn budget_held(&self) -> i64 {
        match self.state {
            RedemptionState::Reserved => self.estimated_discount,
            RedemptionState::Applied => {
                self.final_discount.unwrap_or(self.estimated_discount)
            }
            RedemptionState::Released => 0,
        }
    }
}

/// Redemption lifecycle. Maps the Postgres `redemption_state` enum.
#[derive(
    Serialize,
    Deserialize,
    Debug,
    PartialEq,
    Eq,
    Clone,
    Copy,
    EnumIter,
    EnumString,
    Display,
    DeriveActiveEnum,
    Default,
)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "redemption_state")]
#[serde(rename_all = "snake_case")]
pub enum RedemptionState {
    #[sea_orm(string_value = "reserved")]
    #[default]
    Reserved,
    #[sea_orm(string_value = "applied")]
    Applied,
    #[sea_orm(string_value = "released")]
    Released,
}

/// Why a reservation was released. Maps `redemption_release_reason`.
#[derive(
    Serialize,
    Deserialize,
    Debug,
    PartialEq,
    Eq,
    Clone,
    Copy,
    EnumIter,
    EnumString,
    Display,
    DeriveActiveEnum,
)]
#[sea_orm(
    rs_type = "String",
    db_type = "Enum",
    enum_name = "redemption_release_reason"
)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseReason {
    #[sea_orm(string_value = "ride_cancelled_rider")]
    RideCancelledRider,
    #[sea_orm(string_value = "ride_cancelled_driver")]
    RideCancelledDriver,
    #[sea_orm(string_value = "no_driver_found")]
    NoDriverFound,
    #[sea_orm(string_value = "expired_reservation")]
    ExpiredReservation,
    #[sea_orm(string_value = "admin_reversal")]
    AdminReversal,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::promotions::Entity",
        from = "Column::PromotionId",
        to = "super::promotions::Column::Id"
    )]
    Promotion,
    #[sea_orm(
        belongs_to = "super::profile::Entity",
        from = "Column::RiderId",
        to = "super::profile::Column::Id",
        on_delete = "Cascade"
    )]
    Rider,
}

impl Related<super::promotions::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Promotion.def()
    }
}

impl ActiveModelBehavior for ActiveModel {
    fn new() -> Self {
        Self {
            reserved_at: Set(chrono::Utc::now().into()),
            ..ActiveModelTrait::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redemption(
        state: RedemptionState,
        estimated: i64,
        final_discount: Option<i64>,
    ) -> Model {
        Model {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            promotion_id: "01ARZ3NDEKTSV4RRFFQ69G5FAW".to_string(),
            rider_id: "01ARZ3NDEKTSV4RRFFQ69G5FAX".to_string(),
            ride_id: None,
            state,
            estimated_discount: estimated,
            final_discount,
            original_fare: None,
            final_fare: None,
            release_reason: None,
            phone_hash: None,
            device_id: None,
            reserved_at: chrono::Utc::now().into(),
            resolved_at: None,
        }
    }

    #[test]
    fn reserved_rows_hold_their_estimate() {
        let r = redemption(RedemptionState::Reserved, 80, None);
        assert_eq!(r.budget_held(), 80);
    }

    #[test]
    fn applied_rows_hold_the_settled_amount() {
        let r = redemption(RedemptionState::Applied, 80, Some(65));
        assert_eq!(r.budget_held(), 65);
    }

    #[test]
    fn released_rows_hold_nothing() {
        // D7: releasing returns the full reserved amount to the budget.
        let r = redemption(RedemptionState::Released, 80, None);
        assert_eq!(r.budget_held(), 0);
    }
}
