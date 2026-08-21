//! `document_resubmission_grants` — admin unlocks for approved documents.
//!
//! An approved document is frozen against resubmission; a grant is how an admin
//! reopens one. Grants are one-shot: `used_at` is stamped in the same
//! transaction as the submission they permit, so an unlock buys one replacement
//! rather than a standing exemption. See the migration for why the escape hatch
//! has to exist at all.

use sea_orm::{Set, entity::prelude::*};
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize,
)]
#[sea_orm(table_name = "document_resubmission_grants")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    #[sea_orm(column_type = "Text")]
    pub driver_id: String,
    /// Mirrors `DriverDocKind`: `DOCUMENT`, `IDENTITY` or `PHOTO`. Held as text
    /// rather than a database enum so adding a document store does not need a
    /// type migration; the CHECK constraint keeps the values honest.
    #[sea_orm(column_type = "Text")]
    pub kind: String,
    /// The typed document's variant name, the identity subtype, or
    /// `ProfilePhoto`.
    #[sea_orm(column_type = "Text")]
    pub document_type: String,
    /// The admin id forwarded in `X-Acting-Admin`.
    #[sea_orm(column_type = "Text")]
    pub granted_by: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub reason: Option<String>,
    pub granted_at: DateTimeWithTimeZone,
    /// `None` while the grant is open; set when it is spent.
    pub used_at: Option<DateTimeWithTimeZone>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {
    fn new() -> Self {
        Self {
            granted_at: Set(chrono::Utc::now().into()),
            ..ActiveModelTrait::default()
        }
    }
}
