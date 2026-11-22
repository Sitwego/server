//! `platform_funded_credits` — the marketing liability ledger.
//!
//! One row per discounted ride recording what the platform owes the driver:
//! `amount = original_fare - final_fare`. This is the audit trail behind D1/D2
//! — a driver is never paid less because a rider used a promotion, and this
//! table is where that claim is checkable.
//!
//! `ride_id` is UNIQUE: settlement is retried (by the reaper, or by an app
//! retry of `end_ride`), so the ledger row is the idempotency anchor, matching
//! the `wallet_transactions (reference, reference_id)` convention.

use sea_orm::{Set, entity::prelude::*};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};

#[derive(
    Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize,
)]
#[sea_orm(table_name = "platform_funded_credits")]
pub struct Model {
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(26))"
    )]
    pub id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))", unique)]
    pub ride_id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))")]
    pub driver_id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))")]
    pub promotion_id: String,
    #[sea_orm(column_type = "String(StringLen::N(26))")]
    pub redemption_id: String,
    /// Whole KES owed TO the driver. Always positive.
    pub amount: i64,
    pub settlement_state: CreditSettlementState,
    /// Reserved for a future invoicing model; there is no invoice table today.
    #[sea_orm(column_type = "String(StringLen::N(26))", nullable)]
    pub settled_invoice_id: Option<String>,
    pub created_at: DateTimeWithTimeZone,
    #[sea_orm(nullable)]
    pub settled_at: Option<DateTimeWithTimeZone>,
}

/// How the credit has been discharged.
///
/// Settlement pays the credit into the driver's wallet, so new rows are always
/// written as `CreditedToWallet` — [`credit_wallet`] get-or-creates the wallet,
/// so there is no driver it can fail to reach.
///
/// `AppliedToSubscription` is the superseded v1 behaviour, kept so historical
/// rows still parse: it offset `subscriptions.amount_due`, which paid drivers
/// in cheaper invoices rather than money and paid nothing at all to drivers
/// with no subscription row, suspended billing, or an active free trial.
/// `Pending` was that model's dead letter and nothing ever drained it.
///
/// [`credit_wallet`]: crate::queries::wallet::credit_wallet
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
    enum_name = "credit_settlement_state"
)]
#[serde(rename_all = "snake_case")]
pub enum CreditSettlementState {
    #[sea_orm(string_value = "pending")]
    #[default]
    Pending,
    #[sea_orm(string_value = "applied_to_subscription")]
    AppliedToSubscription,
    #[sea_orm(string_value = "credited_to_wallet")]
    CreditedToWallet,
    #[sea_orm(string_value = "written_off")]
    WrittenOff,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::ride::Entity",
        from = "Column::RideId",
        to = "super::ride::Column::Id",
        on_delete = "Cascade"
    )]
    Ride,
    #[sea_orm(
        belongs_to = "super::promotions::Entity",
        from = "Column::PromotionId",
        to = "super::promotions::Column::Id"
    )]
    Promotion,
}

impl Related<super::ride::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Ride.def()
    }
}

impl ActiveModelBehavior for ActiveModel {
    fn new() -> Self {
        Self {
            created_at: Set(chrono::Utc::now().into()),
            ..ActiveModelTrait::default()
        }
    }
}
