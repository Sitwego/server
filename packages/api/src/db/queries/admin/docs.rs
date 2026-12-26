//! Admin-plane queries for driver onboarding document verification.
//!
//! Drivers upload identity + typed documents during onboarding (see
//! `queries::docs`). An admin reviews the active version of each document and
//! approves or rejects it. Once every required document is approved the admin
//! confirms activation, which flips `driver.activated` (the hybrid flow).
//!
//! These run only behind the private admin plane — never on a public route.

use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ActiveValue, ColumnTrait, IntoActiveModel, Iterable, PaginatorTrait,
    QueryFilter, QuerySelect, entity::prelude::*,
};
use sea_orm::{DbErr, FromQueryResult, RuntimeErr};
use serde::Serialize;
use utils::Result;

use crate::queries::doc_status::{
    self, DerivedDocStatus, DocVersion, Replacement,
};
use crate::queries::driver_notifications::{
    RejectedDocument, enqueue_activation, enqueue_rejection,
};
use crate::queries::identity_uniqueness::{self, IdentityCollision};
use crate::queries::resubmission::{
    KIND_DOCUMENT, KIND_IDENTITY, KIND_PHOTO, PROFILE_PHOTO,
};
use crate::schemas::docs::{
    self, DocRequirement, DocumentRejectReason, DocumentReviewStatus,
    DriverDocumentType, VehicleClass,
};
use crate::schemas::{
    driver, driver_identity_documents, vehicle, vehicle_category_mappings,
};

/// The driver's vehicle class (Car / Bike / Auto), derived from the free-form
/// `vehicle.vehicle_type`. Drives which documents are required/hidden and how
/// they are labelled. Defaults to `Car` (the strictest set) when no vehicle
/// row exists yet.
async fn driver_vehicle_class(
    conn: &impl sea_orm::ConnectionTrait,
    driver_id: &str,
) -> Result<VehicleClass> {
    let v = vehicle::Entity::find()
        .filter(vehicle::Column::DriverId.eq(driver_id))
        .one(conn)
        .await?;
    Ok(v.map(|v| VehicleClass::from_vehicle_type(&v.vehicle_type))
        .unwrap_or(VehicleClass::Car))
}

/// Projection of the driver row's profile-photo review state.
#[derive(Debug, FromQueryResult)]
struct PhotoReviewRow {
    photo_id: Option<String>,
    photo_review_status: DocumentReviewStatus,
    photo_reviewed_by: Option<String>,
    photo_reviewed_at: Option<DateTimeWithTimeZone>,
    photo_reject_reason: Option<String>,
    photo_reason_code: Option<DocumentRejectReason>,
    photo_reason_note: Option<String>,
    created_at: DateTimeWithTimeZone,
}

/// The review fields shared by both document tables, so version history can be
/// derived once rather than once per table.
trait ReviewedRow {
    fn id(&self) -> i64;
    fn version(&self) -> i32;
    fn review_status(&self) -> DocumentReviewStatus;
    fn reason_code(&self) -> Option<DocumentRejectReason>;
    fn reason_note(&self) -> Option<String>;
}

macro_rules! impl_reviewed_row {
    ($t:ty) => {
        impl ReviewedRow for $t {
            fn id(&self) -> i64 {
                self.id
            }
            fn version(&self) -> i32 {
                self.version
            }
            fn review_status(&self) -> DocumentReviewStatus {
                self.review_status
            }
            fn reason_code(&self) -> Option<DocumentRejectReason> {
                self.reason_code
            }
            fn reason_note(&self) -> Option<String> {
                self.reason_note.clone()
            }
        }
    };
}

impl_reviewed_row!(docs::Model);
impl_reviewed_row!(driver_identity_documents::Model);

/// Project database rows into the shape [`doc_status::derive`] consumes.
fn to_versions<'a, T: ReviewedRow + 'a>(
    rows: impl Iterator<Item = &'a T>,
) -> Vec<DocVersion> {
    rows.map(|r| DocVersion {
        id: r.id(),
        version: r.version(),
        status: r.review_status(),
        reason_code: r.reason_code(),
        reason_note: r.reason_note(),
    })
    .collect()
}

/// Which table a review action targets. Both are keyed by a `BIGSERIAL` id, so
/// the id alone is ambiguous without the kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    /// `driver_documents` — license, PSV badge/insurance, good conduct, etc.
    Document,
    /// `driver_identity_documents` — national ID / passport (front + back).
    Identity,
}

/// Flattened view of one document for the admin review UI. Identity docs carry
/// a back image + id number; typed docs carry `metadata` (e.g. expiry).
#[derive(Debug, Serialize)]
pub struct DriverDocumentView {
    pub id: i64,
    pub kind: &'static str,
    /// Human-readable document name for the review UI (e.g. "PSV Badge").
    ///
    /// A LABEL, not an identifier: it varies by vehicle class ("Motorcycle
    /// Driving Licence (Class A)") and is meant to be read, not matched on. Use
    /// [`Self::document_key`] to name this document to another endpoint.
    pub doc_type: String,
    /// The machine name for this document: the typed variant
    /// (`DrivingLicense`), the identity subtype (`national_id`), or
    /// `ProfilePhoto`.
    ///
    /// Exists because `doc_type` cannot be used for this. The resubmission
    /// unlock is keyed on (kind, document type), and keying it off a label
    /// would produce a grant that silently matches nothing — an admin would
    /// reopen a document and the driver would still be refused.
    pub document_key: String,
    /// Whether this document must be approved before the driver can be
    /// activated. Optional docs (e.g. KRA) are reviewable but never block.
    pub required: bool,
    pub file_id: String,
    pub file_id_back: Option<String>,
    pub id_number: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub version: i32,
    pub review_status: DocumentReviewStatus,
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<DateTimeWithTimeZone>,
    /// Legacy free-text reason, still populated. Prefer `reason_code`.
    pub reject_reason: Option<String>,
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
    /// The derived state of this document across all its versions. Differs from
    /// `review_status` (which describes only the row above) whenever an approved
    /// version is being replaced.
    pub derived_status: DerivedDocStatus,
    /// Set when an approved document has a newer submission in flight, so the
    /// review UI can show "approved, replacement pending" instead of having to
    /// pick one. Previously this situation was invisible: the list filtered to
    /// active rows, so a rejection vanished the moment the driver re-uploaded.
    pub replacement: Option<Replacement>,
    pub created_at: DateTimeWithTimeZone,
}

/// Everything needed to fetch + decrypt one document image from S3. The S3 key
/// is reconstructed as `driver-docs/{driver_id}/{file_id}` (see `api::docs`).
#[derive(Debug)]
pub struct DocBlobRef {
    pub driver_id: String,
    pub file_id: String,
    pub nonce: Vec<u8>,
    pub encrypted_key: Vec<u8>,
}

/// The review columns, normalised once so the document and photo paths cannot
/// drift apart in how they treat reasons.
///
/// Two rules live here. A reason belongs only to a rejection, so approving
/// clears it — otherwise a re-approved document would keep showing the driver
/// why it was once refused. And the legacy free-text `reject_reason` keeps being
/// written from the code, so every existing reader (the admin UI, ad-hoc SQL)
/// carries on working without knowing reason codes exist.
#[derive(Clone)]
struct ReviewFields {
    status: DocumentReviewStatus,
    reason_code: Option<DocumentRejectReason>,
    reason_note: Option<String>,
    legacy_reason: Option<String>,
}

impl ReviewFields {
    fn new(
        status: DocumentReviewStatus,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<&str>,
    ) -> Result<Self, AppError> {
        let note = reason_note.map(str::trim).filter(|s| !s.is_empty());

        if status != DocumentReviewStatus::Rejected {
            return Ok(Self {
                status,
                reason_code: None,
                reason_note: None,
                legacy_reason: None,
            });
        }

        // The DB CHECK enforces this too; failing here just produces a message
        // an admin can act on rather than a constraint-violation 500.
        let Some(code) = reason_code else {
            return Err(AppError::ValidationError(
                "a reason code is required when rejecting a document"
                    .to_string(),
            ));
        };
        if code.requires_note() && note.is_none() {
            return Err(AppError::ValidationError(
                "a note is required when the reason code is OTHER".to_string(),
            ));
        }

        let legacy = match &note {
            Some(n) => format!("{}: {n}", code.label()),
            None => code.label().to_string(),
        };

        Ok(Self {
            status,
            reason_code: Some(code),
            reason_note: note.map(str::to_owned),
            legacy_reason: Some(legacy),
        })
    }
}

/// How many times a review may be replayed after Postgres aborts it for
/// serialization. Four attempts over ~150ms of backoff: enough to ride out
/// contention between two admins, short enough that a genuinely wedged request
/// still fails inside the client's patience.
const REVIEW_RETRIES: u32 = 4;

/// Whether Postgres aborted this transaction because it could not order it
/// against a concurrent one (SQLSTATE `40001`).
///
/// Matched on the SQLSTATE, not on the message. `db_store::is_serialization_err`
/// greps for the substring "serialization" and inspects only `DbErr::Exec`,
/// which misses this entirely: the message Postgres actually sends reads "could
/// not serialize access due to read/write dependencies among transactions", and
/// it arrives as `DbErr::Query`.
fn is_serialization_failure(err: &utils::Error) -> bool {
    let utils::Error::Database(db_err) = err else {
        return false;
    };
    let (DbErr::Query(RuntimeErr::SqlxError(e))
    | DbErr::Exec(RuntimeErr::SqlxError(e))) = db_err
    else {
        return false;
    };
    e.as_database_error().and_then(|e| e.code()).as_deref() == Some("40001")
}

/// Replays a transaction Postgres aborted for serialization, as
/// `review_document` does: two admins acting on one driver at once collide on
/// the driver row, and the loser has to look again rather than fail.
async fn retry_serialization<T, F, Fut>(run: F) -> Result<T>
where
    F: Fn() -> Fut + Send,
    Fut: Future<Output = Result<T>> + Send,
{
    let mut attempt = 0u32;
    loop {
        match run().await {
            Err(err)
                if attempt < REVIEW_RETRIES
                    && is_serialization_failure(&err) =>
            {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(
                    10u64 << attempt,
                ))
                .await;
            }
            outcome => return outcome,
        }
    }
}

/// Enqueues the notice for a document this transaction has just rejected.
async fn enqueue_document_rejection(
    conn: &impl sea_orm::ConnectionTrait,
    kind: DocKind,
    doc_id: i64,
    review: &ReviewFields,
) -> Result<()> {
    let owner = match kind {
        DocKind::Document => docs::Entity::find_by_id(doc_id)
            .select_only()
            .column(docs::Column::DriverId)
            .column(docs::Column::DocumentType)
            .into_tuple::<(String, DriverDocumentType)>()
            .one(conn)
            .await?
            .map(|(driver_id, ty)| (driver_id, KIND_DOCUMENT, ty.to_string())),
        DocKind::Identity => {
            use driver_identity_documents as idd;
            idd::Entity::find_by_id(doc_id)
                .select_only()
                .column(idd::Column::DriverId)
                .column(idd::Column::DocumentSubtype)
                .into_tuple::<(String, String)>()
                .one(conn)
                .await?
                .map(|(driver_id, ty)| (driver_id, KIND_IDENTITY, ty))
        }
    };
    let Some((driver_id, document_kind, document_type)) = owner else {
        return Ok(());
    };
    // A row is one submitted version and is decided once, so its id names this
    // rejection.
    let event_key = format!("rejected:{document_kind}:{doc_id}");
    enqueue_rejection(
        conn,
        &driver_id,
        &event_key,
        &RejectedDocument {
            document_kind: document_kind.to_owned(),
            document_id: Some(doc_id),
            document_type,
            reason_code: review.reason_code,
            reason_note: review.reason_note.clone(),
        },
    )
    .await?;
    Ok(())
}

/// Maps a failed `review_document` transaction to what the admin should see.
///
/// A duplicate identity number is not a server fault and must not surface as a
/// 500. The transaction has already rolled back, so the document is still
/// `PENDING` and sits in the review queue; the driver is neither rejected nor
/// deactivated, and nothing about their login changes. Holding the document for
/// a human to look at is the strongest thing this path is allowed to do on its
/// own.
async fn review_error(db: &Database, err: utils::Error) -> AppError {
    let utils::Error::Internal(inner) = &err else {
        return AppError::DatabaseError(err.to_string());
    };
    let Some(collision) = inner.downcast_ref::<IdentityCollision>() else {
        return AppError::DatabaseError(err.to_string());
    };

    // Looked up out here rather than carried out of the transaction: the read
    // belongs outside the SERIALIZABLE path, and the canonical number itself
    // must not travel in an error value.
    let details =
        identity_uniqueness::collision_details(db, collision.doc_id).await;
    let (subtype, claimant, holder) = match &details {
        Some(d) => (
            d.subtype.as_str(),
            d.claimant_id.as_str(),
            d.holder_id.as_deref().unwrap_or("unresolved"),
        ),
        None => ("identity document", "unresolved", "unresolved"),
    };

    // Both driver ids, because resolving one of these means looking at two
    // accounts and the admin plane does not otherwise record which account the
    // approval collided with. The number itself is never logged.
    tracing::warn!(
        "tag=identity_collision doc_id={} subtype={subtype} \
         claimant_id={claimant} holder_id={holder}",
        collision.doc_id,
    );

    // Named to the admin, who has to resolve it. The driver is told nothing --
    // they see a document that is still under review, which is exactly what it
    // is. A message naming the signal would tell someone probing the rule which
    // field to change.
    AppError::Conflict(format!(
        "this {} is already approved on another driver account; review both \
         accounts by hand before approving either",
        subtype.replace('_', " ")
    ))
}

pub trait AdminDocuments {
    /// List the **active** documents (both tables) for a driver, with their
    /// current review state, ordered identity-first then typed docs.
    fn list_driver_documents(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<Output = Result<Vec<DriverDocumentView>>> + Send;

    /// Record an admin's approve/reject decision on a single document.
    ///
    /// The write is **conditional on the document still being PENDING**, so two
    /// admins acting at once produce one decision rather than one overwriting
    /// the other, and a stale review screen cannot resurrect a version the
    /// driver already replaced. Returns [`AppError::Conflict`] when the document
    /// is not pending (including when it does not exist) — the caller should
    /// surface that as `409` and reload.
    ///
    /// `Rejected` requires a `reason_code`; the database enforces this too, so
    /// the check here exists only to produce a decent error message.
    fn review_document(
        &self,
        kind: DocKind,
        doc_id: i64,
        status: DocumentReviewStatus,
        reviewed_by: &str,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<&str>,
    ) -> impl std::future::Future<Output = Result<(), AppError>> + Send;

    /// Record an approve/reject decision on a driver's profile photo. The photo
    /// has no document row, so its review state lives on the driver record.
    /// Same conditional-write semantics as [`AdminDocuments::review_document`].
    fn review_driver_photo(
        &self,
        driver_id: &str,
        status: DocumentReviewStatus,
        reviewed_by: &str,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<&str>,
    ) -> impl std::future::Future<Output = Result<(), AppError>> + Send;

    /// Flip `driver.activated`. Called when the admin confirms a driver is
    /// cleared to go live (hybrid: docs reviewed first, then explicit confirm).
    /// Enqueues the driver's notice only when the account was not already
    /// active.
    fn activate_driver(
        &self,
        driver_id: &str,
        activate: bool,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    /// Reasons a driver cannot yet be activated. An empty vec means the driver
    /// is clear to go live: the profile photo, every active identity document,
    /// and every *required* typed document must be APPROVED, and the admin must
    /// have assigned at least one vehicle category. Each entry is a
    /// human-readable blocker for the admin UI.
    fn driver_activation_blockers(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<Output = Result<Vec<String>>> + Send;

    /// Look up the S3 key + envelope-encryption material for one document image
    /// so the admin plane can stream a decrypted copy. For identity docs `back`
    /// selects the reverse side; it is ignored for typed docs.
    fn get_document_blob_ref(
        &self,
        kind: DocKind,
        doc_id: i64,
        back: bool,
    ) -> impl std::future::Future<Output = Result<Option<DocBlobRef>>> + Send;
}

impl AdminDocuments for Database {
    async fn list_driver_documents(
        &self,
        driver_id: &str,
    ) -> Result<Vec<DriverDocumentView>> {
        let conn = self.conn();

        let class = driver_vehicle_class(conn, driver_id).await?;

        // Fetch ALL versions, then present the active one. The extra rows are
        // what let each entry carry its derived status: an approved document
        // with a pending replacement has to report both, and the previous
        // active-only query could not see the second one.
        let all_identity = driver_identity_documents::Entity::find()
            .filter(driver_identity_documents::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;
        let identity: Vec<_> =
            all_identity.iter().filter(|d| d.is_active).cloned().collect();

        let all_typed = docs::Entity::find()
            .filter(docs::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;
        let typed: Vec<_> =
            all_typed.iter().filter(|d| d.is_active).cloned().collect();

        // The profile photo lives on the driver row (one per driver), not a
        // documents table — pull its review state so it can be reviewed too.
        let photo = driver::Entity::find_by_id(driver_id)
            .select_only()
            .column(driver::Column::PhotoId)
            .column(driver::Column::PhotoReviewStatus)
            .column(driver::Column::PhotoReviewedBy)
            .column(driver::Column::PhotoReviewedAt)
            .column(driver::Column::PhotoRejectReason)
            .column(driver::Column::PhotoReasonCode)
            .column(driver::Column::PhotoReasonNote)
            .column(driver::Column::CreatedAt)
            .into_model::<PhotoReviewRow>()
            .one(conn)
            .await?;

        let mut out: Vec<DriverDocumentView> =
            Vec::with_capacity(identity.len() + typed.len() + 1);

        // Photo first — it's the primary identity check in onboarding.
        if let Some(p) = photo
            && let Some(photo_id) = p.photo_id
        {
            out.push(DriverDocumentView {
                id: 0,
                kind: "PHOTO",
                doc_type: "Profile photo".to_string(),
                document_key: crate::queries::resubmission::PROFILE_PHOTO
                    .to_string(),
                required: true,
                file_id: photo_id,
                file_id_back: None,
                id_number: None,
                metadata: None,
                version: 1,
                review_status: p.photo_review_status,
                reviewed_by: p.photo_reviewed_by,
                reviewed_at: p.photo_reviewed_at,
                reject_reason: p.photo_reject_reason,
                reason_code: p.photo_reason_code,
                reason_note: p.photo_reason_note,
                // The photo has exactly one version, so its derived state is
                // just its review state and there is never a replacement.
                derived_status: match p.photo_review_status {
                    DocumentReviewStatus::Approved => {
                        DerivedDocStatus::Approved
                    }
                    DocumentReviewStatus::Rejected => {
                        DerivedDocStatus::Rejected
                    }
                    DocumentReviewStatus::Pending => {
                        DerivedDocStatus::PendingReview
                    }
                },
                replacement: None,
                created_at: p.created_at,
            });
        }

        for d in identity {
            let derived = doc_status::derive(&to_versions(
                all_identity
                    .iter()
                    .filter(|r| r.document_subtype == d.document_subtype),
            ));
            out.push(DriverDocumentView {
                id: d.id,
                kind: "IDENTITY",
                document_key: d.document_subtype.clone(),
                doc_type: d.document_subtype,
                required: true,
                file_id: d.file_id_front,
                file_id_back: Some(d.file_id_back),
                id_number: Some(d.id_number),
                metadata: None,
                version: d.version,
                review_status: d.review_status,
                reviewed_by: d.reviewed_by,
                reviewed_at: d.reviewed_at,
                reject_reason: d.reject_reason,
                reason_code: d.reason_code,
                reason_note: d.reason_note,
                derived_status: derived.status,
                replacement: derived.replacement,
                created_at: d.created_at,
            });
        }

        for d in typed {
            // Hidden docs don't apply to this vehicle class (e.g. PSV badge for
            // a bike) — leave them out of the review UI entirely.
            let requirement = d.document_type.requirement_for(class);
            if requirement == DocRequirement::Hidden {
                continue;
            }
            let derived = doc_status::derive(&to_versions(
                all_typed.iter().filter(|r| r.document_type == d.document_type),
            ));
            out.push(DriverDocumentView {
                id: d.id,
                kind: "DOCUMENT",
                doc_type: d.document_type.label_for(class).to_string(),
                document_key: d.document_type.to_string(),
                required: requirement == DocRequirement::Required,
                file_id: d.file_id,
                file_id_back: None,
                id_number: None,
                metadata: Some(d.metadata),
                version: d.version,
                review_status: d.review_status,
                reviewed_by: d.reviewed_by,
                reviewed_at: d.reviewed_at,
                reject_reason: d.reject_reason,
                reason_code: d.reason_code,
                reason_note: d.reason_note,
                derived_status: derived.status,
                replacement: derived.replacement,
                created_at: d.created_at,
            });
        }

        Ok(out)
    }

    async fn review_document(
        &self,
        kind: DocKind,
        doc_id: i64,
        status: DocumentReviewStatus,
        reviewed_by: &str,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<&str>,
    ) -> Result<(), AppError> {
        let review = ReviewFields::new(status, reason_code, reason_note)?;
        let reviewed_by = reviewed_by.to_owned();

        // SERIALIZABLE puts the retry obligation on the caller: Postgres aborts
        // one of two transactions whose reads and writes it cannot order, and
        // the loser is expected to try again. `Database::transaction` looks like
        // it does this but does not -- `retry_on_serialization_error` always
        // returns false, and it only inspects commit-time errors anyway, never
        // one raised by a statement inside the closure.
        //
        // This matters here specifically because approving an identity document
        // now writes `driver` as well, and the read side of that write takes
        // predicate locks. Two admins approving two UNRELATED drivers can
        // collide on them, which without a retry would surface as a 500 on a
        // request that was never wrong. The transaction rolls back whole, so
        // re-running it is safe.
        let mut attempt = 0u32;
        let applied = loop {
            let review = review.clone();
            let reviewed_by = reviewed_by.clone();
            let outcome = self
                .transaction(move |tx| {
                    // The closure is `Fn` (re-run on serialization retry), so clone
                    // the owned values per-invocation instead of moving the
                    // captures out.
                    let review = review.clone();
                    let reviewed_by = reviewed_by.clone();
                    Box::pin(async move {
                        let now: DateTimeWithTimeZone =
                            chrono::Utc::now().into();

                        // A single conditional UPDATE, never SELECT-then-UPDATE:
                        // the `review_status = PENDING` filter is what makes two
                        // simultaneous reviews resolve to one winner. Reading first
                        // and branching would let both callers observe PENDING and
                        // both write.
                        // Set via a typed ActiveModel rather than `col_expr`:
                        // `Expr::value` on a DeriveActiveEnum binds a bare string
                        // and Postgres refuses it against an enum column
                        // ("is of type document_review_status but expression is of
                        // type text"). The ActiveModel path carries the column type
                        // through, so the enum cast is emitted.
                        let rows = match kind {
                            DocKind::Document => {
                                docs::Entity::update_many()
                                    .set(docs::ActiveModel {
                                        review_status: ActiveValue::Set(
                                            review.status,
                                        ),
                                        reviewed_by: ActiveValue::Set(Some(
                                            reviewed_by.clone(),
                                        )),
                                        reviewed_at: ActiveValue::Set(Some(
                                            now,
                                        )),
                                        reason_code: ActiveValue::Set(
                                            review.reason_code,
                                        ),
                                        reason_note: ActiveValue::Set(
                                            review.reason_note.clone(),
                                        ),
                                        reject_reason: ActiveValue::Set(
                                            review.legacy_reason.clone(),
                                        ),
                                        updated_at: ActiveValue::Set(now),
                                        ..Default::default()
                                    })
                                    .filter(docs::Column::Id.eq(doc_id))
                                    .filter(
                                        docs::Column::ReviewStatus
                                            .eq(DocumentReviewStatus::Pending),
                                    )
                                    .exec(&*tx)
                                    .await?
                                    .rows_affected
                            }
                            DocKind::Identity => {
                                use driver_identity_documents as idd;
                                idd::Entity::update_many()
                                    .set(idd::ActiveModel {
                                        review_status: ActiveValue::Set(
                                            review.status,
                                        ),
                                        reviewed_by: ActiveValue::Set(Some(
                                            reviewed_by.clone(),
                                        )),
                                        reviewed_at: ActiveValue::Set(Some(
                                            now,
                                        )),
                                        reason_code: ActiveValue::Set(
                                            review.reason_code,
                                        ),
                                        reason_note: ActiveValue::Set(
                                            review.reason_note.clone(),
                                        ),
                                        reject_reason: ActiveValue::Set(
                                            review.legacy_reason.clone(),
                                        ),
                                        updated_at: ActiveValue::Set(now),
                                        ..Default::default()
                                    })
                                    .filter(idd::Column::Id.eq(doc_id))
                                    .filter(
                                        idd::Column::ReviewStatus
                                            .eq(DocumentReviewStatus::Pending),
                                    )
                                    .exec(&*tx)
                                    .await?
                                    .rows_affected
                            }
                        };

                        // Stage 0 of DEVICE_IDENTITY. Claiming the ID number is
                        // part of approving the document, not a follow-up: inside
                        // this transaction a collision rolls the approval back and
                        // leaves the row PENDING, which is the whole outcome we
                        // want. Done afterwards, an approval could stand with no
                        // number claimed and the index would guard nothing.
                        if rows == 1
                            && kind == DocKind::Identity
                            && review.status == DocumentReviewStatus::Approved
                        {
                            identity_uniqueness::claim_identity_key(
                                &*tx, doc_id,
                            )
                            .await?;
                        }

                        if rows == 1
                            && review.status == DocumentReviewStatus::Rejected
                        {
                            enqueue_document_rejection(
                                &*tx, kind, doc_id, &review,
                            )
                            .await?;
                        }

                        Ok(rows)
                    })
                })
                .await;

            match outcome {
                Ok(rows) => break rows,
                Err(err)
                    if attempt < REVIEW_RETRIES
                        && is_serialization_failure(&err) =>
                {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        10u64 << attempt,
                    ))
                    .await;
                }
                Err(err) => return Err(review_error(self, err).await),
            }
        };

        if applied == 0 {
            // Either the id is unknown or someone already decided it. Both mean
            // "your view of this document is stale" — and both used to return
            // 200 OK having written nothing at all.
            return Err(AppError::Conflict(
                "this document is no longer awaiting review".to_string(),
            ));
        }
        Ok(())
    }

    async fn review_driver_photo(
        &self,
        driver_id: &str,
        status: DocumentReviewStatus,
        reviewed_by: &str,
        reason_code: Option<DocumentRejectReason>,
        reason_note: Option<&str>,
    ) -> Result<(), AppError> {
        let review = ReviewFields::new(status, reason_code, reason_note)?;
        let reviewed_by = reviewed_by.to_owned();

        let applied = retry_serialization(|| {
            let review = review.clone();
            let reviewed_by = reviewed_by.clone();
            self.transaction(move |tx| {
                // `Fn` closure (re-run on retry) — clone owned captures per
                // call.
                let review = review.clone();
                let reviewed_by = reviewed_by.clone();
                Box::pin(async move {
                    let now = chrono::Utc::now();
                    // Conditional on still being pending, for the same reason
                    // as review_document: one winner between two admins.
                    // Typed ActiveModel, not col_expr — see the note there.
                    let rows = driver::Entity::update_many()
                        .set(driver::ActiveModel {
                            photo_review_status: ActiveValue::Set(
                                review.status,
                            ),
                            photo_reviewed_by: ActiveValue::Set(Some(
                                reviewed_by.clone(),
                            )),
                            photo_reviewed_at: ActiveValue::Set(Some(
                                now.into(),
                            )),
                            photo_reason_code: ActiveValue::Set(
                                review.reason_code,
                            ),
                            photo_reason_note: ActiveValue::Set(
                                review.reason_note.clone(),
                            ),
                            photo_reject_reason: ActiveValue::Set(
                                review.legacy_reason.clone(),
                            ),
                            updated_at: ActiveValue::Set(
                                time::OffsetDateTime::now_utc(),
                            ),
                            ..Default::default()
                        })
                        .filter(driver::Column::Id.eq(driver_id))
                        .filter(
                            driver::Column::PhotoReviewStatus
                                .eq(DocumentReviewStatus::Pending),
                        )
                        .exec(&*tx)
                        .await?
                        .rows_affected;
                    if rows == 1
                        && review.status == DocumentReviewStatus::Rejected
                    {
                        // The photo has no version row; when it was reviewed
                        // is what tells one rejection from the next.
                        let event_key = format!(
                            "rejected:{KIND_PHOTO}:{driver_id}:{}",
                            now.timestamp_micros()
                        );
                        enqueue_rejection(
                            &*tx,
                            driver_id,
                            &event_key,
                            &RejectedDocument {
                                document_kind: KIND_PHOTO.to_owned(),
                                document_id: None,
                                document_type: PROFILE_PHOTO.to_owned(),
                                reason_code: review.reason_code,
                                reason_note: review.reason_note.clone(),
                            },
                        )
                        .await?;
                    }
                    Ok(rows)
                })
            })
        })
        .await
        .map_err(|e| AppError::DatabaseError(e.to_string()))?;

        if applied == 0 {
            return Err(AppError::Conflict(
                "this profile photo is no longer awaiting review".to_string(),
            ));
        }
        Ok(())
    }

    async fn activate_driver(
        &self,
        driver_id: &str,
        activate: bool,
    ) -> Result<()> {
        retry_serialization(|| {
            self.transaction(move |tx| {
                Box::pin(async move {
                    if let Some(d) =
                        driver::Entity::find_by_id(driver_id).one(&*tx).await?
                    {
                        let goes_live = activate && d.activated != Some(true);
                        let mut m = d.into_active_model();
                        m.activated = ActiveValue::Set(Some(activate));
                        m.updated_at =
                            ActiveValue::Set(time::OffsetDateTime::now_utc());
                        m.update(&*tx).await?;
                        if goes_live {
                            enqueue_activation(&*tx, driver_id).await?;
                        }
                    }
                    Ok(())
                })
            })
        })
        .await
    }

    async fn driver_activation_blockers(
        &self,
        driver_id: &str,
    ) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut blockers: Vec<String> = Vec::new();

        let class = driver_vehicle_class(conn, driver_id).await?;

        // Profile photo — must be present and approved.
        match driver::Entity::find_by_id(driver_id).one(conn).await? {
            Some(d) if d.photo_id.is_some() => {
                if d.photo_review_status != DocumentReviewStatus::Approved {
                    blockers.push("Profile photo not approved".to_string());
                }
            }
            _ => blockers.push("Profile photo not uploaded".to_string()),
        }

        // Everything below resolves a document through its FULL version
        // history, not the `is_active` row. The insert trigger clears
        // `is_active` on the previous version, so keying off it meant a driver
        // uploading a renewal over an approved licence instantly stopped
        // counting as approved and dropped out of the fleet until an admin got
        // to the new file. An approval now stands until a newer version is
        // approved in its place (V3).
        let identity = driver_identity_documents::Entity::find()
            .filter(driver_identity_documents::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;
        if identity.is_empty() {
            blockers.push("Identity document not uploaded".to_string());
        } else {
            // Group by subtype: a driver may hold a national ID and a passport,
            // and each is versioned independently.
            let mut subtypes: Vec<&str> =
                identity.iter().map(|d| d.document_subtype.as_str()).collect();
            subtypes.sort_unstable();
            subtypes.dedup();

            let unapproved = subtypes.iter().any(|subtype| {
                let rows = to_versions(
                    identity.iter().filter(|d| d.document_subtype == *subtype),
                );
                !doc_status::is_approved(&rows)
            });
            if unapproved {
                blockers.push("Identity document not approved".to_string());
            }
        }

        // Typed documents — every required type must have an approved version.
        let typed = docs::Entity::find()
            .filter(docs::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;
        for ty in DriverDocumentType::iter() {
            // Only Required docs block; Optional + Hidden (for this class) skip.
            if ty.requirement_for(class) != DocRequirement::Required {
                continue;
            }
            let rows =
                to_versions(typed.iter().filter(|d| d.document_type == ty));
            if rows.is_empty() {
                blockers.push(format!("{} not uploaded", ty.label_for(class)));
            } else if !doc_status::is_approved(&rows) {
                blockers.push(format!("{} not approved", ty.label_for(class)));
            }
        }

        // At least one qualifying vehicle category must be assigned.
        let category_count = vehicle_category_mappings::Entity::find()
            .filter(vehicle_category_mappings::Column::DriverId.eq(driver_id))
            .count(conn)
            .await?;
        if category_count == 0 {
            blockers.push("No vehicle category assigned".to_string());
        }

        Ok(blockers)
    }

    async fn get_document_blob_ref(
        &self,
        kind: DocKind,
        doc_id: i64,
        back: bool,
    ) -> Result<Option<DocBlobRef>> {
        let conn = self.conn();
        let blob = match kind {
            DocKind::Document => docs::Entity::find_by_id(doc_id)
                .one(conn)
                .await?
                .map(|d| DocBlobRef {
                    driver_id: d.driver_id,
                    file_id: d.file_id,
                    nonce: d.nonce,
                    encrypted_key: d.encrypted_key,
                }),
            DocKind::Identity => {
                driver_identity_documents::Entity::find_by_id(doc_id)
                    .one(conn)
                    .await?
                    .map(|d| {
                        if back {
                            DocBlobRef {
                                driver_id: d.driver_id,
                                file_id: d.file_id_back,
                                nonce: d.back_nonce,
                                encrypted_key: d.back_encrypted_key,
                            }
                        } else {
                            DocBlobRef {
                                driver_id: d.driver_id,
                                file_id: d.file_id_front,
                                nonce: d.front_nonce,
                                encrypted_key: d.front_encrypted_key,
                            }
                        }
                    })
            }
        };
        Ok(blob)
    }
}
