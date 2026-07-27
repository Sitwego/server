//! `promotions_audit` — admin mutation trail for campaigns and redemptions.
//!
//! The admin BFF authenticates the human and keeps its own log, but that is a
//! separate service with a separate database; the core must be able to answer
//! "who paused this campaign" from its own data. The actor is whatever id the
//! BFF forwards in `X-Acting-Admin`.

use sea_orm::{Set, entity::prelude::*};
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize,
)]
#[sea_orm(table_name = "promotions_audit")]
pub struct Model {
    #[sea_orm(
        primary_key,
        auto_increment = false,
        column_type = "String(StringLen::N(26))"
    )]
    pub id: String,
    #[sea_orm(column_type = "Text")]
    pub actor: String,
    /// Dotted action name, e.g. `promotion.activate`, `redemption.reverse`.
    #[sea_orm(column_type = "Text")]
    pub action: String,
    #[sea_orm(column_type = "String(StringLen::N(26))", nullable)]
    pub promotion_id: Option<String>,
    #[sea_orm(column_type = "String(StringLen::N(26))", nullable)]
    pub redemption_id: Option<String>,
    /// NULL `before_state` means a create.
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub before_state: Option<serde_json::Value>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub after_state: Option<serde_json::Value>,
    /// Mandatory for reversals, optional elsewhere.
    #[sea_orm(column_type = "Text", nullable)]
    pub reason: Option<String>,
    pub created_at: DateTimeWithTimeZone,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {
    fn new() -> Self {
        Self {
            created_at: Set(chrono::Utc::now().into()),
            ..ActiveModelTrait::default()
        }
    }
}
