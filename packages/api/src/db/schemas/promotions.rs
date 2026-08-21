//! `promotions` — platform-funded discount campaigns.
//!
//! See `202607261200000_promotions.sql`. Money columns are BIGINT WHOLE KES;
//! `value` holds basis points when `discount_type` is
//! [`PromotionDiscountType::Percentage`] and whole KES otherwise.
//!
//! `budget_spent` and `redemption_count` are denormalised counters maintained
//! in the SAME transaction as the redemption rows they summarise (see
//! `queries::promotions`); the reaper reconciles them against the row set and
//! alerts on any drift.

use sea_orm::{Set, entity::prelude::*};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};

use crate::promotions::rules::{DiscountType, PromotionRules};

#[derive(
    Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize,
)]
#[sea_orm(table_name = "promotions")]
pub struct Model {
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(26))"
    )]
    pub id: String,
    /// Stored uppercase + trimmed (DB CHECK). Look up via `upper(code)`.
    #[sea_orm(column_type = "Text", unique)]
    pub code: String,
    #[sea_orm(column_type = "Text")]
    pub name: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub description: Option<String>,
    pub discount_type: PromotionDiscountType,
    /// Basis points for `percentage`, whole KES otherwise.
    pub value: i64,
    /// Required for `percentage` (DB CHECK): an uncapped percentage on an
    /// anomalous fare can drain a campaign budget in a single ride.
    #[sea_orm(nullable)]
    pub max_discount: Option<i64>,
    pub min_fare: i64,
    /// `VehicleCategory` values; empty = every category is eligible.
    pub ride_types: Vec<String>,
    pub valid_from: DateTimeWithTimeZone,
    pub valid_until: DateTimeWithTimeZone,
    #[sea_orm(nullable)]
    pub max_total_redemptions: Option<i32>,
    pub max_per_rider: i32,
    pub first_ride_only: bool,
    /// NULL = uncapped spend.
    #[sea_orm(nullable)]
    pub budget_cap: Option<i64>,
    pub budget_spent: i64,
    pub redemption_count: i32,
    /// PostGIS `GEOGRAPHY(POLYGON,4326)`. Never read through SeaORM — the geo
    /// predicate runs as `ST_Covers` inside the reservation SQL — so it is
    /// ignored here to avoid pulling a geometry type into the entity.
    #[sea_orm(ignore)]
    pub geo_scope_polygon: Option<String>,
    pub status: PromotionStatus,
    pub auto_apply: bool,
    /// v1 is single-promotion-per-ride; a DB CHECK pins this to `false`.
    pub stackable: bool,
    pub channel: PromotionChannel,
    /// The acting admin from `X-Acting-Admin`. NOT one of our ULIDs — admin
    /// users live in the BFF's Supabase, so this is a 36-char UUID. Text, like
    /// `promotions_audit.actor`, so a future identity provider with longer ids
    /// doesn't need another migration.
    #[sea_orm(column_type = "Text")]
    pub created_by: String,
    pub created_at: DateTimeWithTimeZone,
    pub updated_at: DateTimeWithTimeZone,
}

impl Model {
    /// Projects the row onto the pure rule inputs, so pricing never reaches
    /// for a field the math shouldn't see.
    pub fn rules(&self) -> PromotionRules {
        PromotionRules {
            discount_type: self.discount_type.into(),
            value: self.value,
            max_discount: self.max_discount,
        }
    }

    /// Whether this campaign has room for one more redemption worth
    /// `discount`. Pure — the caller must hold the row lock for the answer to
    /// be meaningful under concurrency (D4/D5).
    pub fn has_capacity_for(&self, discount: i64) -> bool {
        let within_count = self
            .max_total_redemptions
            .is_none_or(|cap| self.redemption_count < cap);
        let within_budget = self
            .budget_cap
            .is_none_or(|cap| self.budget_spent + discount <= cap);
        within_count && within_budget
    }

    /// Whether adding `discount` exhausts the campaign, i.e. no further
    /// redemption of any size could fit.
    pub fn is_exhausted_after(&self, discount: i64) -> bool {
        let count_done = self
            .max_total_redemptions
            .is_some_and(|cap| self.redemption_count + 1 >= cap);
        let budget_done = self
            .budget_cap
            .is_some_and(|cap| self.budget_spent + discount >= cap);
        count_done || budget_done
    }
}

/// Maps the Postgres `promotion_discount_type` enum; `string_value`s MUST
/// match the DB labels exactly.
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
#[sea_orm(
    rs_type = "String",
    db_type = "Enum",
    enum_name = "promotion_discount_type"
)]
#[serde(rename_all = "snake_case")]
pub enum PromotionDiscountType {
    #[sea_orm(string_value = "percentage")]
    #[default]
    Percentage,
    #[sea_orm(string_value = "fixed_amount")]
    FixedAmount,
    #[sea_orm(string_value = "flat_fare")]
    FlatFare,
}

impl From<PromotionDiscountType> for DiscountType {
    fn from(value: PromotionDiscountType) -> Self {
        match value {
            PromotionDiscountType::Percentage => Self::Percentage,
            PromotionDiscountType::FixedAmount => Self::FixedAmount,
            PromotionDiscountType::FlatFare => Self::FlatFare,
        }
    }
}

/// Campaign lifecycle. `exhausted` is set automatically when a cap is reached;
/// `paused` is an admin action and is re-checked at reservation time so a pause
/// takes effect immediately (D9).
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
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "promotion_status")]
#[serde(rename_all = "snake_case")]
pub enum PromotionStatus {
    #[sea_orm(string_value = "draft")]
    #[default]
    Draft,
    #[sea_orm(string_value = "active")]
    Active,
    #[sea_orm(string_value = "paused")]
    Paused,
    #[sea_orm(string_value = "expired")]
    Expired,
    #[sea_orm(string_value = "exhausted")]
    Exhausted,
}

/// Booking channel a promotion may be redeemed on. v1 campaigns are
/// `sitwego_app`; Beckn-originated rides are rejected explicitly with
/// `CHANNEL_INELIGIBLE` because cross-network settlement policy is unresolved.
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
#[sea_orm(
    rs_type = "String",
    db_type = "Enum",
    enum_name = "promotion_channel"
)]
#[serde(rename_all = "snake_case")]
pub enum PromotionChannel {
    #[sea_orm(string_value = "sitwego_app")]
    #[default]
    SitwegoApp,
    #[sea_orm(string_value = "beckn_bap")]
    BecknBap,
    #[sea_orm(string_value = "any")]
    Any,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        has_many = "super::promotion_redemptions::Entity",
        from = "Column::Id",
        to = "super::promotion_redemptions::Column::PromotionId"
    )]
    Redemptions,
}

impl Related<super::promotion_redemptions::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Redemptions.def()
    }
}

impl ActiveModelBehavior for ActiveModel {
    /// `updated_at` is stamped here; `created_at` deliberately is NOT.
    ///
    /// SeaORM derives `Default for ActiveModel` from this function, and every
    /// partial update in this codebase is built as
    /// `ActiveModel { id: Unchanged(..), ..Default::default() }`. So whatever
    /// `new()` sets is written by every UPDATE, not just by inserts.
    ///
    /// For `updated_at` that is exactly right — an update should touch it, and
    /// a site that forgets still gets correct behaviour. For `created_at` it
    /// was a bug: it moved the creation date forward on every write, and
    /// `reserve`, `settle` and `release` all write this row, so a campaign in
    /// use had its creation date reset on every single booking.
    ///
    /// Two consequences. `list_promotions` orders by `created_at DESC`, so the
    /// admin list silently became "most recently touched" rather than "newest
    /// first" — the busiest campaign sat at the top whatever its age. And the
    /// creation date this row reports to the admin API and records in the
    /// audit trail was simply not the date it was created, which for an
    /// entity that spends money is a record-keeping defect rather than a
    /// cosmetic one.
    ///
    /// It does NOT affect `daily_burn_rate` or `projected_exhaustion`: both
    /// measure from `valid_from`, which no update path touches.
    ///
    /// Both insert sites (`create_promotion` and the test seed) set
    /// `created_at` explicitly, and the column is `NOT NULL DEFAULT NOW()`, so
    /// leaving it unset here cannot produce a row without one.
    fn new() -> Self {
        Self {
            updated_at: Set(chrono::Utc::now().into()),
            ..ActiveModelTrait::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn promo(
        count: i32,
        max_count: Option<i32>,
        spent: i64,
        cap: Option<i64>,
    ) -> Model {
        let now = chrono::Utc::now().into();
        Model {
            id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
            code: "SWG-TEST".to_string(),
            name: "test".to_string(),
            description: None,
            discount_type: PromotionDiscountType::FixedAmount,
            value: 50,
            max_discount: None,
            min_fare: 0,
            ride_types: vec![],
            valid_from: now,
            valid_until: now,
            max_total_redemptions: max_count,
            max_per_rider: 1,
            first_ride_only: false,
            budget_cap: cap,
            budget_spent: spent,
            redemption_count: count,
            geo_scope_polygon: None,
            status: PromotionStatus::Active,
            auto_apply: false,
            stackable: false,
            channel: PromotionChannel::SitwegoApp,
            created_by: "admin".to_string(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn capacity_respects_the_redemption_count_cap() {
        // 4 of 5 used: one more fits, and it is the last one.
        let p = promo(4, Some(5), 0, None);
        assert!(p.has_capacity_for(50));
        assert!(p.is_exhausted_after(50));

        // 5 of 5 used: full.
        let p = promo(5, Some(5), 0, None);
        assert!(!p.has_capacity_for(50));
    }

    #[test]
    fn capacity_respects_the_budget_cap() {
        // Exactly fits the remaining budget.
        let p = promo(0, None, 950, Some(1_000));
        assert!(p.has_capacity_for(50));
        assert!(p.is_exhausted_after(50));

        // One shilling too expensive — D4 admits no overshoot.
        assert!(!p.has_capacity_for(51));
    }

    #[test]
    fn uncapped_campaigns_always_have_capacity() {
        let p = promo(9_999, None, 1_000_000, None);
        assert!(p.has_capacity_for(1_000_000));
        assert!(!p.is_exhausted_after(1_000_000));
    }
}
