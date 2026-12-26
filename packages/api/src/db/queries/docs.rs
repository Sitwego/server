use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ColumnTrait, EntityTrait, Iterable, QueryFilter, QueryOrder,
    entity::prelude::DateTimeWithTimeZone,
};
use serde_json::json;
use utils::{Result, gen_strings::ulid_string};

use crate::{
    queries::doc_status::{self, DerivedDocStatus, DocVersion, Replacement},
    queries::resubmission,
    schemas::{
        docs::{
            self, DocRequirement, DocumentRejectReason, DocumentReviewStatus,
            DriverDocumentType, VehicleClass,
        },
        driver, driver_identity_documents,
        vehicle::{self, VehicleInfo},
    },
    types::DriverId,
};
#[derive(Debug)]
pub struct DriverIdentityInputs<'a> {
    pub id_number: &'a str,
    pub document_subtype: &'a str,
    pub file_id_front: &'a str,
    pub front_nonce: &'a [u8],
    pub front_encrypted_key: &'a [u8],
    pub back_nonce: &'a [u8],
    pub back_encrypted_key: &'a [u8],
    pub file_id_back: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct Metadata<'a> {
    pub exp: &'a str,
}
#[derive(Debug)]
pub struct DriverDocumentInput<'a> {
    pub file_id: &'a str,
    pub nonce: &'a [u8],
    pub encrypted_key: &'a [u8],
    pub expiry: &'a str,
    pub doc_type: DriverDocumentType,
}
/// Which table a document lives in, and therefore which upload endpoint
/// replaces it and which image route serves it.
///
/// The driver thinks of these as one list, but they are three different stores:
/// typed documents in `driver_documents`, identity documents in
/// `driver_identity_documents`, and the profile photo on the `driver` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DriverDocKind {
    Document,
    Identity,
    Photo,
}

/// One document as the driver sees it: the status of the document as a whole,
/// plus why it was refused if it was.
///
/// For typed documents `document_type` is the Rust variant name
/// (`DrivingLicense`) — the same vocabulary the app already posts to
/// `save-driver-documents/{document_type}`, so the client keeps one set of
/// identifiers rather than gaining a third. Identity rows carry their
/// `document_subtype` and the photo carries `ProfilePhoto`; `kind` is what tells
/// the client which of the three it is holding.
#[derive(Debug, serde::Serialize)]
pub struct DriverDocumentStatus {
    pub kind: DriverDocKind,
    pub document_type: String,
    /// Whether this document is required for the driver's vehicle class.
    pub required: bool,
    pub label: String,
    pub status: DerivedDocStatus,
    pub version: Option<i32>,
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
    pub reviewed_at: Option<DateTimeWithTimeZone>,
    /// A newer submission sitting behind an approved version.
    pub replacement: Option<Replacement>,
    /// Expiry captured at upload, from the row's `metadata`.
    pub expiry: Option<String>,
    /// The row the status refers to, which is what the image route needs. This
    /// is the approved version where one exists, not simply the newest, so the
    /// thumbnail matches the status shown beside it.
    pub doc_id: Option<i64>,
    /// Identity documents are photographed front and back; nothing else is.
    pub has_back: bool,
    /// Whether the driver may replace this document right now.
    ///
    /// `false` for every approved document unless an admin has reopened it.
    /// Computed here rather than in the app so the button and the upload
    /// endpoint cannot disagree about the same document.
    pub can_resubmit: bool,
}

/// One historical version, for the document history screen.
#[derive(Debug, serde::Serialize)]
pub struct DriverDocumentVersion {
    pub id: i64,
    pub version: i32,
    pub status: DocumentReviewStatus,
    pub reason_code: Option<DocumentRejectReason>,
    pub reason_note: Option<String>,
    pub reviewed_at: Option<DateTimeWithTimeZone>,
    pub created_at: DateTimeWithTimeZone,
}

/// A readable name for an identity subtype. The column is free text written by
/// the upload route, so anything unrecognised is title-cased rather than
/// dropped — an unknown subtype still has to appear in the driver's list.
pub(crate) fn identity_label(subtype: &str) -> String {
    match subtype.to_ascii_uppercase().as_str() {
        "NATIONAL_ID" | "NATIONALID" => "National ID".to_owned(),
        "PASSPORT" => "Passport".to_owned(),
        "ALIEN_ID" | "ALIENID" => "Alien ID".to_owned(),
        "MILITARY_ID" | "MILITARYID" => "Military ID".to_owned(),
        _ => subtype.replace('_', " "),
    }
}

pub trait Documents {
    fn save_driver_identity_documents(
        &self,
        driver_id: DriverId,
        driver_identity_docs: DriverIdentityInputs,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    fn save_driver_documents(
        &self,
        driver_id: DriverId,
        driver_docs: DriverDocumentInput,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    fn save_vehicle_info(
        &self,
        driver_id: DriverId,
        vehicle_info: VehicleInfo,
    ) -> impl std::future::Future<Output = Result<(), AppError>> + Send;

    /// Every document type that applies to this driver's vehicle class, with
    /// its derived status. Types the driver has never uploaded are included as
    /// `NotSubmitted` so the screen can list what is still outstanding.
    fn driver_document_statuses(
        &self,
        driver_id: &str,
    ) -> impl std::future::Future<Output = Result<Vec<DriverDocumentStatus>>> + Send;

    /// Every version of one document type, newest first.
    fn driver_document_history(
        &self,
        driver_id: &str,
        doc_type: DriverDocumentType,
    ) -> impl std::future::Future<Output = Result<Vec<DriverDocumentVersion>>> + Send;
}
/// Whether a database error is the "another submission is already live" race
/// rather than a genuine failure.
///
/// Two uploads arriving together — a double tap, or a client retrying a request
/// that actually succeeded — both clear the previous active row and both insert
/// their own, and the partial unique index refuses the second. That index is
/// doing its job (V6: one live pending version per document). What must not
/// happen is the driver seeing a duplicate-key 500 for having tapped twice,
/// because there is no action they can take in response to it. The upload they
/// already have is the one that counts, so the loser is treated as a no-op.
fn is_active_document_conflict(err: &impl std::fmt::Display) -> bool {
    let msg = err.to_string();
    msg.contains("unique_active_doc_idx")
        || msg.contains("unique_active_identity_doc_idx")
}

/// Whether the transaction was aborted by SERIALIZABLE conflict detection.
///
/// `db_store` looks like it retries these centrally, but it does not:
/// `retry_on_serialization_error` returns `false` unconditionally, its sleep
/// ignores the backoff table it just computed, and `is_serialization_err` only
/// matches `DbErr::Exec` while an aborted write arrives as `DbErr::Query`. That
/// is a pre-existing bug in shared infrastructure — repairing it would change
/// retry behaviour for every transaction in the application, including the
/// payment and dispatch paths, so it is deliberately left alone here and
/// handled locally instead.
pub(crate) fn is_serialization_abort(err: &impl std::fmt::Display) -> bool {
    let msg = err.to_string();
    msg.contains("could not serialize access")
        || msg.contains("serialization failure")
}

/// Number of times a document write is retried after a serialization abort.
///
/// Uploads are the one place where two writes for the same document collide by
/// design — the versioning trigger rewrites the previous row, so two requests
/// arriving together always conflict under SERIALIZABLE. One attempt plus two
/// retries is ample for a two-way race; beyond that the caller sees the error.
pub(crate) const SERIALIZATION_RETRIES: usize = 2;

/// The current state of one typed document, for the resubmission gate.
///
/// Reads every version rather than the `is_active` row, because that is what
/// [`doc_status::derive`] needs — an approval stands until a newer version is
/// approved in its place, and the insert trigger clears `is_active` on the
/// older row. Keying off `is_active` here would report an approved document as
/// pending the moment a replacement was queued, and let it be overwritten.
async fn typed_document_state<C: sea_orm::ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    doc_type: DriverDocumentType,
) -> Result<DerivedDocStatus> {
    let rows = docs::Entity::find()
        .filter(docs::Column::DriverId.eq(driver_id))
        .filter(docs::Column::DocumentType.eq(doc_type))
        .all(conn)
        .await?;

    Ok(doc_status::derive(
        &rows
            .iter()
            .map(|d| DocVersion {
                id: d.id,
                version: d.version,
                status: d.review_status,
                reason_code: d.reason_code,
                reason_note: d.reason_note.clone(),
            })
            .collect::<Vec<_>>(),
    )
    .status)
}

/// The current state of one identity document, keyed by subtype.
///
/// A driver may hold both a national ID and a passport; each is versioned
/// independently, so freezing one must not freeze the other.
async fn identity_document_state<C: sea_orm::ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    subtype: &str,
) -> Result<DerivedDocStatus> {
    let rows = driver_identity_documents::Entity::find()
        .filter(driver_identity_documents::Column::DriverId.eq(driver_id))
        .filter(driver_identity_documents::Column::DocumentSubtype.eq(subtype))
        .all(conn)
        .await?;

    Ok(doc_status::derive(
        &rows
            .iter()
            .map(|d| DocVersion {
                id: d.id,
                version: d.version,
                status: d.review_status,
                reason_code: d.reason_code,
                reason_note: d.reason_note.clone(),
            })
            .collect::<Vec<_>>(),
    )
    .status)
}

impl Documents for Database {
    async fn save_driver_documents<'a>(
        &self,
        driver_id: DriverId,
        driver_docs: DriverDocumentInput<'a>,
    ) -> Result<()> {
        // Taken before the closure moves it, so the conflict branch can still
        // name the driver in its log line.
        let owner = driver_id.0.clone();

        for attempt in 0..=SERIALIZATION_RETRIES {
            let driver_id = DriverId(owner.clone());
            let outcome = self
                .transaction(move |tx| {
                    let expiry = driver_docs.expiry;
                    let file_id = driver_docs.file_id;
                    let driver_id = driver_id.0.to_owned();
                    let doc_type = driver_docs.doc_type.to_owned();
                    let nonce = driver_docs.nonce.to_vec();
                    let encrypted_key = driver_docs.encrypted_key.to_vec();
                    Box::pin(async move {
                        // Inside the transaction, before the insert: an
                        // approved document is frozen, and if an admin unlock
                        // is what permits this upload it is spent here so a
                        // second upload racing on the same grant cannot also
                        // use it.
                        let status =
                            typed_document_state(&*tx, &driver_id, doc_type)
                                .await?;
                        resubmission::ensure_can_resubmit(
                            &*tx,
                            &driver_id,
                            resubmission::KIND_DOCUMENT,
                            &doc_type.to_string(),
                            status,
                        )
                        .await?;

                        let _ = docs::Entity::insert(docs::ActiveModel {
                            driver_id: sea_orm::ActiveValue::Set(driver_id),
                            document_type: sea_orm::ActiveValue::Set(doc_type),
                            file_id: sea_orm::ActiveValue::Set(
                                file_id.to_owned(),
                            ),
                            nonce: sea_orm::ActiveValue::Set(nonce),
                            // KMS ciphertext blob — needed to recover the data
                            // key.
                            is_active: sea_orm::ActiveValue::Set(true),
                            encrypted_key: sea_orm::ActiveValue::Set(
                                encrypted_key,
                            ),
                            metadata: sea_orm::ActiveValue::Set(
                                json!({"expiry": expiry.to_owned()}),
                            ),
                            ..Default::default()
                        })
                        .exec(&*tx)
                        .await?;
                        Ok(())
                    })
                })
                .await;

            match outcome {
                Ok(()) => return Ok(()),
                // The other upload got there first. Its version is the live
                // one, which is the whole point of the index — so this is a
                // no-op, not a failure the driver could act on.
                Err(e) if is_active_document_conflict(&e) => {
                    tracing::info!(
                        tag = "duplicate_document_upload",
                        driver_id = %owner,
                        "concurrent upload for the same document type; keeping \
                         the submission that landed first"
                    );
                    return Ok(());
                }
                Err(e)
                    if is_serialization_abort(&e)
                        && attempt < SERIALIZATION_RETRIES =>
                {
                    tracing::warn!(
                        tag = "document_upload_serialization_retry",
                        driver_id = %owner,
                        attempt,
                        "retrying document upload after a serialization abort"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("the loop returns on every path")
    }

    async fn save_driver_identity_documents<'a>(
        &self,
        driver_id: DriverId,
        driver_identity_docs: DriverIdentityInputs<'a>,
    ) -> Result<()> {
        let owner = driver_id.inner().to_owned();
        let outcome = self
            .transaction(move |tx| {
                let front_nonce = driver_identity_docs.front_nonce.to_vec();
                let front_encrypted_key =
                    driver_identity_docs.front_encrypted_key.to_vec();
                let back_nonce = driver_identity_docs.back_nonce.to_vec();
                let back_encrypted_key =
                    driver_identity_docs.back_encrypted_key.to_vec();
                let driver_id = driver_id.inner().to_owned();
                let subtype = driver_identity_docs.document_subtype.to_owned();
                Box::pin(async move {
                    // Identity documents carry no expiry, so an approved one
                    // never thaws on its own — replacing a verified ID takes an
                    // admin unlock. That is the strictest case of the rule and
                    // the one it exists for.
                    let status =
                        identity_document_state(&*tx, &driver_id, &subtype)
                            .await?;
                    resubmission::ensure_can_resubmit(
                        &*tx,
                        &driver_id,
                        resubmission::KIND_IDENTITY,
                        &subtype,
                        status,
                    )
                    .await?;

                    let _ = driver_identity_documents::Entity::insert(
                        driver_identity_documents::ActiveModel {
                            driver_id: sea_orm::ActiveValue::Set(driver_id),
                            id_number: sea_orm::ActiveValue::Set(
                                driver_identity_docs.id_number.to_owned(),
                            ),
                            document_subtype: sea_orm::ActiveValue::Set(
                                driver_identity_docs
                                    .document_subtype
                                    .to_owned(),
                            ),
                            is_active: sea_orm::ActiveValue::Set(true),
                            file_id_front: sea_orm::ActiveValue::Set(
                                driver_identity_docs.file_id_front.to_owned(),
                            ),
                            front_nonce: sea_orm::ActiveValue::Set(front_nonce),
                            front_encrypted_key: sea_orm::ActiveValue::Set(
                                front_encrypted_key,
                            ),
                            back_nonce: sea_orm::ActiveValue::Set(back_nonce),
                            back_encrypted_key: sea_orm::ActiveValue::Set(
                                back_encrypted_key,
                            ),
                            file_id_back: sea_orm::ActiveValue::Set(
                                driver_identity_docs.file_id_back.to_owned(),
                            ),
                            ..Default::default()
                        },
                    )
                    // `?`, not `.expect()`: a failure here used to panic the
                    // request task, which skips the rollback and takes the
                    // connection down with it instead of returning an error the
                    // caller can handle.
                    .exec(&*tx)
                    .await?;
                    Ok(())
                })
            })
            .await;

        match outcome {
            Ok(()) => Ok(()),
            Err(e) if is_active_document_conflict(&e) => {
                tracing::info!(
                    tag = "duplicate_document_upload",
                    driver_id = %owner,
                    "concurrent identity-document upload; keeping the \
                     submission that landed first"
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn driver_document_statuses(
        &self,
        driver_id: &str,
    ) -> Result<Vec<DriverDocumentStatus>> {
        let conn = self.conn();

        // Vehicle class decides which documents even apply — a boda rider must
        // never be shown a PSV badge row to chase.
        let class = vehicle::Entity::find()
            .filter(vehicle::Column::DriverId.eq(driver_id))
            .one(conn)
            .await?
            .map(|v| VehicleClass::from_vehicle_type(&v.vehicle_type))
            .unwrap_or(VehicleClass::Car);

        let rows = docs::Entity::find()
            .filter(docs::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;

        // Every open unlock in one query rather than one per row — this list is
        // read on every visit to the documents screen.
        let unlocked = resubmission::open_grants(conn, driver_id).await?;
        let is_unlocked = |kind: &str, document_type: &str| {
            unlocked.iter().any(|(k, t)| k == kind && t == document_type)
        };

        let mut out = Vec::new();
        for ty in DriverDocumentType::iter() {
            // `None` is a sentinel for "unset", not a real document.
            if ty == DriverDocumentType::None {
                continue;
            }
            let requirement = ty.requirement_for(class);
            if requirement == DocRequirement::Hidden {
                continue;
            }

            let versions: Vec<&docs::Model> =
                rows.iter().filter(|d| d.document_type == ty).collect();
            let derived = doc_status::derive(
                &versions
                    .iter()
                    .map(|d| DocVersion {
                        id: d.id,
                        version: d.version,
                        status: d.review_status,
                        reason_code: d.reason_code,
                        reason_note: d.reason_note.clone(),
                    })
                    .collect::<Vec<_>>(),
            );

            // Expiry belongs to the version the status refers to, not simply
            // the newest row, or an approved document would start reporting the
            // expiry of a replacement nobody has accepted yet.
            let expiry = derived
                .doc_id
                .and_then(|id| versions.iter().find(|d| d.id == id))
                .and_then(|d| {
                    d.metadata
                        .get("expiry")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                });

            let reviewed_at = derived
                .doc_id
                .and_then(|id| versions.iter().find(|d| d.id == id))
                .and_then(|d| d.reviewed_at);

            let name = ty.to_string();
            out.push(DriverDocumentStatus {
                kind: DriverDocKind::Document,
                required: requirement == DocRequirement::Required,
                label: ty.label_for(class).to_owned(),
                status: derived.status,
                version: derived.version,
                reason_code: derived.reason_code,
                reason_note: derived.reason_note,
                reviewed_at,
                replacement: derived.replacement,
                can_resubmit: doc_status::can_resubmit(
                    derived.status,
                    is_unlocked(resubmission::KIND_DOCUMENT, &name),
                ),
                expiry,
                doc_id: derived.doc_id,
                has_back: false,
                document_type: name,
            });
        }

        // Identity documents. These are versioned exactly like typed documents
        // but grouped by a free-text subtype, so a driver holding both a
        // national ID and a passport gets one row per subtype rather than the
        // two being collapsed into a single confusing entry.
        let identity_rows = driver_identity_documents::Entity::find()
            .filter(driver_identity_documents::Column::DriverId.eq(driver_id))
            .all(conn)
            .await?;

        let mut subtypes: Vec<&str> =
            identity_rows.iter().map(|d| d.document_subtype.as_str()).collect();
        subtypes.sort_unstable();
        subtypes.dedup();

        if subtypes.is_empty() {
            // Nothing uploaded yet — still list it, or the driver has no way to
            // discover that an identity document is expected of them.
            out.push(DriverDocumentStatus {
                kind: DriverDocKind::Identity,
                document_type: "NationalId".to_owned(),
                required: true,
                label: "National ID or Passport".to_owned(),
                status: DerivedDocStatus::NotSubmitted,
                version: None,
                reason_code: None,
                reason_note: None,
                reviewed_at: None,
                replacement: None,
                expiry: None,
                doc_id: None,
                has_back: false,
                // Nothing submitted, so nothing to protect.
                can_resubmit: true,
            });
        } else {
            for subtype in subtypes {
                let versions: Vec<&driver_identity_documents::Model> =
                    identity_rows
                        .iter()
                        .filter(|d| d.document_subtype == subtype)
                        .collect();
                let derived = doc_status::derive(
                    &versions
                        .iter()
                        .map(|d| DocVersion {
                            id: d.id,
                            version: d.version,
                            status: d.review_status,
                            reason_code: d.reason_code,
                            reason_note: d.reason_note.clone(),
                        })
                        .collect::<Vec<_>>(),
                );

                let row = derived
                    .doc_id
                    .and_then(|id| versions.iter().find(|d| d.id == id));

                out.push(DriverDocumentStatus {
                    kind: DriverDocKind::Identity,
                    document_type: subtype.to_owned(),
                    required: true,
                    label: identity_label(subtype),
                    status: derived.status,
                    version: derived.version,
                    reason_code: derived.reason_code,
                    reason_note: derived.reason_note,
                    reviewed_at: row.and_then(|d| d.reviewed_at),
                    replacement: derived.replacement,
                    expiry: None,
                    // Replacing a verified ID is an admin decision.
                    can_resubmit: doc_status::can_resubmit(
                        derived.status,
                        is_unlocked(resubmission::KIND_IDENTITY, subtype),
                    ),
                    doc_id: derived.doc_id,
                    // Only when a back image was actually captured; the column
                    // is NOT NULL and empty-stringed when there is none.
                    has_back: row
                        .map(|d| !d.file_id_back.is_empty())
                        .unwrap_or(false),
                });
            }
        }

        // The profile photo. It has no document row at all — the file and its
        // review columns live on `driver` — so it is versionless: there is only
        // ever the current photo, and re-uploading overwrites it.
        let driver_row =
            driver::Entity::find_by_id(driver_id).one(conn).await?;
        if let Some(d) = driver_row {
            let status = doc_status::photo_status(
                d.photo_id.is_some(),
                d.photo_review_status,
            );
            out.push(DriverDocumentStatus {
                kind: DriverDocKind::Photo,
                document_type: resubmission::PROFILE_PHOTO.to_owned(),
                required: true,
                label: "Profile photo".to_owned(),
                status,
                version: None,
                reason_code: d.photo_reason_code,
                reason_note: d.photo_reason_note.clone(),
                reviewed_at: d.photo_reviewed_at,
                replacement: None,
                expiry: None,
                // The photo is stored in place with no version history, so an
                // approved one being replaceable would leave nothing behind to
                // show the verified face had changed.
                can_resubmit: doc_status::can_resubmit(
                    status,
                    is_unlocked(
                        resubmission::KIND_PHOTO,
                        resubmission::PROFILE_PHOTO,
                    ),
                ),
                // The photo is addressed by driver, not by row id; the image
                // route takes no id for this kind.
                doc_id: None,
                has_back: false,
            });
        }

        Ok(out)
    }

    async fn driver_document_history(
        &self,
        driver_id: &str,
        doc_type: DriverDocumentType,
    ) -> Result<Vec<DriverDocumentVersion>> {
        let rows = docs::Entity::find()
            // Scoped by the authenticated driver, never by a path parameter —
            // this is the only thing standing between one driver and another's
            // document history.
            .filter(docs::Column::DriverId.eq(driver_id))
            .filter(docs::Column::DocumentType.eq(doc_type))
            .order_by_desc(docs::Column::Version)
            .all(self.conn())
            .await?;

        Ok(rows
            .into_iter()
            .map(|d| DriverDocumentVersion {
                id: d.id,
                version: d.version,
                status: d.review_status,
                reason_code: d.reason_code,
                reason_note: d.reason_note,
                reviewed_at: d.reviewed_at,
                created_at: d.created_at,
            })
            .collect())
    }

    async fn save_vehicle_info(
        &self,
        driver_id: DriverId,
        vehicle_info: VehicleInfo,
    ) -> Result<(), AppError> {
        self.transaction(move |tx| {
            let vehicle_type = vehicle_info.vehicle_type.to_owned();
            let make = vehicle_info.make.to_owned();
            let model = vehicle_info.model.to_owned();
            let vin = vehicle_info.vin.to_owned();
            let license_plate = vehicle_info.license_plate.to_owned();
            let color = vehicle_info.color.to_owned();
            let driver_id = driver_id.0.to_owned();
            Box::pin(async move {
                let _ = vehicle::Entity::insert(vehicle::ActiveModel {
                    id: sea_orm::ActiveValue::Set(ulid_string()),
                    color: sea_orm::ActiveValue::Set(color),
                    vehicle_type: sea_orm::ActiveValue::Set(vehicle_type),
                    plate_number: sea_orm::ActiveValue::Set(license_plate),
                    // category: todo!(),
                    capacity: sea_orm::ActiveValue::Set(Some(
                        vehicle_info.capacity,
                    )),
                    model: sea_orm::ActiveValue::Set(Some(model)),
                    y_manufacturing: sea_orm::ActiveValue::Set(Some(
                        vehicle_info.year,
                    )),
                    make: sea_orm::ActiveValue::Set(Some(make)),
                    vin: sea_orm::ActiveValue::Set(vin),
                    driver_id: sea_orm::ActiveValue::Set(driver_id),
                    ..Default::default()
                })
                .exec(&*tx)
                .await?;

                Ok(())
            })
        })
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(())
    }
}
