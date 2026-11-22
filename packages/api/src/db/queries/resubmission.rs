//! The gate every document upload passes through.
//!
//! An approved document is frozen — see [`doc_status::can_resubmit`] for the
//! rule and why. This module is where that rule meets the database: it reads
//! any admin unlock, decides, and spends the unlock if that is what let the
//! upload through.
//!
//! It lives apart from `queries::docs` because the profile photo is stored on
//! the `driver` row and is written from `queries::drivers`, so the three upload
//! paths cannot share a single query module. What they must share is this
//! decision — a document that is refused by one path and accepted by another is
//! the whole failure this exists to prevent.

use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter,
    entity::prelude::*,
};
use utils::Result;

use crate::queries::doc_status::{self, DerivedDocStatus};
use crate::schemas::document_resubmission_grants as grants;

/// Which store a document lives in. Mirrors `DriverDocKind` and the values the
/// `document_resubmission_grants.kind` CHECK constraint accepts.
pub const KIND_DOCUMENT: &str = "DOCUMENT";
pub const KIND_IDENTITY: &str = "IDENTITY";
pub const KIND_PHOTO: &str = "PHOTO";

/// The `document_type` a profile photo goes by. There is only one per driver,
/// so the kind would be enough to identify it — but the grants table is keyed
/// uniformly on (kind, document_type) and the documents list reports this same
/// string, so the photo carries one too.
pub const PROFILE_PHOTO: &str = "ProfilePhoto";

/// The open admin unlock for one document, if there is one.
///
/// At most one can exist: a partial unique index enforces one open grant per
/// (driver, kind, document type), which is what makes unlocking twice
/// idempotent rather than banking two replacements.
pub async fn open_grant<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    kind: &str,
    document_type: &str,
) -> Result<Option<grants::Model>> {
    let row = grants::Entity::find()
        .filter(grants::Column::DriverId.eq(driver_id))
        .filter(grants::Column::Kind.eq(kind))
        .filter(grants::Column::DocumentType.eq(document_type))
        .filter(grants::Column::UsedAt.is_null())
        .one(conn)
        .await?;
    Ok(row)
}

/// Every document this driver currently has an open unlock for, as
/// `(kind, document_type)`.
///
/// One query for the whole documents list rather than one per row — the list is
/// a read the app makes on every visit to the documents screen.
pub async fn open_grants<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
) -> Result<Vec<(String, String)>> {
    let rows = grants::Entity::find()
        .filter(grants::Column::DriverId.eq(driver_id))
        .filter(grants::Column::UsedAt.is_null())
        .all(conn)
        .await?;
    Ok(rows.into_iter().map(|g| (g.kind, g.document_type)).collect())
}

/// Whether a kind string is one the grants table will accept.
///
/// Checked before the insert so a typo in the path comes back as a 422 naming
/// the problem, rather than as a CHECK-constraint violation dressed up as a
/// database fault.
pub fn is_known_kind(kind: &str) -> bool {
    matches!(kind, KIND_DOCUMENT | KIND_IDENTITY | KIND_PHOTO)
}

/// Reopen one approved document for a single replacement.
///
/// Idempotent: a partial unique index allows only one open grant per document,
/// so unlocking twice returns the grant already there instead of banking a
/// second replacement. Returns the open grant either way.
pub async fn grant_unlock<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    kind: &str,
    document_type: &str,
    granted_by: &str,
    reason: Option<&str>,
) -> Result<grants::Model> {
    if let Some(existing) =
        open_grant(conn, driver_id, kind, document_type).await?
    {
        return Ok(existing);
    }

    let created = grants::ActiveModel {
        driver_id: Set(driver_id.to_owned()),
        kind: Set(kind.to_owned()),
        document_type: Set(document_type.to_owned()),
        granted_by: Set(granted_by.to_owned()),
        reason: Set(reason.map(str::to_owned)),
        granted_at: Set(chrono::Utc::now().into()),
        used_at: Set(None),
        ..Default::default()
    }
    .insert(conn)
    .await?;

    tracing::info!(
        tag = "document_unlock_granted",
        driver_id = %driver_id,
        kind = %kind,
        document_type = %document_type,
        granted_by = %granted_by,
        grant_id = created.id,
        "admin reopened an approved document for one resubmission"
    );

    Ok(created)
}

/// Refuse an upload, as a 409 rather than a 500.
///
/// Built as [`utils::Error::Http`] directly: `From<AppError> for utils::Error`
/// flattens everything to `Internal`, so routing the refusal through `AppError`
/// would turn it into a 500 and tell the driver nothing they can act on.
fn refuse(message: &str) -> utils::Error {
    utils::Error::Http(
        axum::http::StatusCode::CONFLICT,
        message.to_string(),
        hyper::HeaderMap::new(),
    )
}

/// What to tell a driver whose upload was refused.
///
/// There is no "come back on" date to offer: an approved document stays frozen,
/// so the only thing they can usefully be told is who can reopen it. The app
/// normally hides the button before they get this far — this is the wire for an
/// older build, or for anything that is not the app.
fn refusal_message() -> String {
    "This document has already been approved and cannot be replaced. Contact \
     support if it has changed."
        .to_string()
}

/// Decide whether an upload may proceed, and spend the unlock if one is what
/// permits it.
///
/// Call inside the same transaction as the insert. Reading the grant in one
/// transaction and spending it in another would let two uploads racing on a
/// single unlock both find it open and both go through, which is exactly the
/// one-shot guarantee the grant is supposed to give.
pub async fn ensure_can_resubmit<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    kind: &str,
    document_type: &str,
    status: DerivedDocStatus,
) -> Result<()> {
    // Nothing approved means nothing to protect: a first upload, a fix after a
    // rejection, and a retry while review is pending all pass without touching
    // the grants table at all.
    if doc_status::can_resubmit(status, false) {
        return Ok(());
    }

    let Some(grant) = open_grant(conn, driver_id, kind, document_type).await?
    else {
        return Err(refuse(&refusal_message()));
    };

    let grant_id = grant.id;
    let mut spent: grants::ActiveModel = grant.into();
    spent.used_at = Set(Some(chrono::Utc::now().into()));
    spent.update(conn).await?;

    tracing::info!(
        tag = "document_unlock_spent",
        driver_id = %driver_id,
        kind = %kind,
        document_type = %document_type,
        grant_id,
        "admin unlock consumed by a resubmission"
    );

    Ok(())
}
