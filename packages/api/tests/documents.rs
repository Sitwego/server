//! Driver document versioning, review, and activation invariants.
//!
//! Needs a REAL PostgreSQL — most of what is asserted here (the versioning
//! trigger, the partial unique index on active rows, the reason CHECK, the
//! conditional review update) is enforced by the database, so a mock would test
//! nothing that matters. Point `TEST_DATABASE_URL` at a throwaway database.
//!
//! The database is shared between concurrently running tests and persists
//! across runs, so every assertion here is scoped to ids the test created.
//!
//! Invariant labels (V1…V9) refer to DOCUMENT_VERSIONING.md.

mod common;

use api::queries::admin::docs::{AdminDocuments, DocKind};
use api::queries::doc_status::{
    DerivedDocStatus, DocVersion, Replacement, derive,
};
use api::queries::docs::{
    Documents, DriverDocKind, DriverDocumentInput, DriverDocumentStatus,
};
use api::schemas::docs::{
    DocumentRejectReason, DocumentReviewStatus, DriverDocumentType,
};
use api::types::DriverId;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

use common::{
    connect, seed_driver, seed_driver_document, seed_identity_document,
    seed_vehicle, set_document_review, set_driver_photo, set_identity_review,
};

const LICENSE: &str = "DRIVING_LICENSE";

/// Read every version of one document type straight from the database, so the
/// assertions do not depend on the code path under test.
async fn versions(
    db: &db_store::Database,
    driver_id: &str,
    doc_type: &str,
) -> Vec<DocVersion> {
    let rows = db
        .conn()
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT id, version, review_status::text AS status,
                   reason_code::text AS reason_code, reason_note
              FROM driver_documents
             WHERE driver_id = $1 AND document_type = $2::driver_document_type
             ORDER BY version
            "#,
            vec![driver_id.into(), doc_type.into()],
        ))
        .await
        .expect("read versions");

    rows.into_iter()
        .map(|r| {
            let status: String = r.try_get("", "status").unwrap();
            let reason: Option<String> = r.try_get("", "reason_code").unwrap();
            DocVersion {
                id: r.try_get("", "id").unwrap(),
                version: r.try_get("", "version").unwrap(),
                status: match status.as_str() {
                    "PENDING" => DocumentReviewStatus::Pending,
                    "APPROVED" => DocumentReviewStatus::Approved,
                    "REJECTED" => DocumentReviewStatus::Rejected,
                    other => panic!("unknown review status {other}"),
                },
                reason_code: reason.map(|c| match c.as_str() {
                    "IMAGE_UNREADABLE" => DocumentRejectReason::ImageUnreadable,
                    "PARTIAL_DOCUMENT" => DocumentRejectReason::PartialDocument,
                    "WRONG_DOCUMENT_TYPE" => {
                        DocumentRejectReason::WrongDocumentType
                    }
                    "EXPIRED_DOCUMENT" => DocumentRejectReason::ExpiredDocument,
                    "NAME_MISMATCH" => DocumentRejectReason::NameMismatch,
                    "OTHER" => DocumentRejectReason::Other,
                    other => panic!("unknown reason code {other}"),
                }),
                reason_note: r.try_get("", "reason_note").unwrap(),
            }
        })
        .collect()
}

/// Assert a review was refused *because the document was not pending*, not for
/// some other reason.
///
/// Worth the extra strictness: an earlier version of the review query bound the
/// status enum as bare text, which Postgres rejected. Every test that only
/// asserted `is_err()` went green against code that could not write at all.
fn assert_conflict(res: Result<(), AppError>, context: &str) {
    match res {
        Ok(()) => panic!("{context} — but the call succeeded"),
        Err(AppError::Conflict(_)) => {}
        Err(other) => {
            panic!("{context} — expected a conflict, got: {other}")
        }
    }
}

/// One row of `driver_documents`, for byte-for-byte immutability checks.
#[derive(Debug, PartialEq)]
struct RawDoc {
    version: i32,
    file_id: String,
    status: String,
    reason_code: Option<String>,
    reviewed_by: Option<String>,
    is_active: bool,
}

async fn raw_doc(db: &db_store::Database, doc_id: i64) -> RawDoc {
    let r = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT version, file_id, review_status::text AS status,
                   reason_code::text AS reason_code, reviewed_by, is_active
              FROM driver_documents WHERE id = $1
            "#,
            vec![doc_id.into()],
        ))
        .await
        .expect("read doc")
        .expect("doc exists");
    RawDoc {
        version: r.try_get("", "version").unwrap(),
        file_id: r.try_get("", "file_id").unwrap(),
        status: r.try_get("", "status").unwrap(),
        reason_code: r.try_get("", "reason_code").unwrap(),
        reviewed_by: r.try_get("", "reviewed_by").unwrap(),
        is_active: r.try_get("", "is_active").unwrap(),
    }
}

// ---------------------------------------------------------------- V1, V2 ----

/// V1 — the first upload is version 1, assigned by the database.
#[tokio::test]
async fn first_upload_is_version_one() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let id = seed_driver_document(&db, &driver, LICENSE).await;

    let doc = raw_doc(&db, id).await;
    assert_eq!(doc.version, 1);
    assert_eq!(doc.status, "PENDING", "uploads start pending");
    assert!(doc.is_active);
}

/// V1 — versions are monotonic per (driver, document type), and the insert
/// carries no version field at all, so no request can influence them.
#[tokio::test]
async fn versions_are_monotonic_per_document_type() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    let v2 = seed_driver_document(&db, &driver, LICENSE).await;
    let v3 = seed_driver_document(&db, &driver, LICENSE).await;

    assert_eq!(raw_doc(&db, v1).await.version, 1);
    assert_eq!(raw_doc(&db, v2).await.version, 2);
    assert_eq!(raw_doc(&db, v3).await.version, 3);
}

/// V1 — a second document *type* numbers independently, rather than continuing
/// the first type's sequence.
#[tokio::test]
async fn version_sequence_is_per_type_not_per_driver() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    seed_driver_document(&db, &driver, LICENSE).await;
    let badge = seed_driver_document(&db, &driver, "PSV_BADGE").await;

    assert_eq!(raw_doc(&db, badge).await.version, 1);
}

/// V2 — resubmitting after a rejection appends; the rejected row keeps its
/// file, its version, and its reason. History is not rewritten.
#[tokio::test]
async fn resubmission_appends_and_leaves_the_old_version_untouched() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "REJECTED", Some("IMAGE_UNREADABLE")).await;
    let before = raw_doc(&db, v1).await;

    let v2 = seed_driver_document(&db, &driver, LICENSE).await;

    let after = raw_doc(&db, v1).await;
    assert_eq!(
        after.file_id, before.file_id,
        "the rejected version's file must never be re-keyed"
    );
    assert_eq!(after.version, before.version);
    assert_eq!(after.status, "REJECTED");
    assert_eq!(after.reason_code.as_deref(), Some("IMAGE_UNREADABLE"));
    assert_eq!(raw_doc(&db, v2).await.version, 2);
}

// -------------------------------------------------------------------- V6 ----

/// V6 — only one version per document can be the live submission, enforced by
/// `unique_active_doc_idx` plus the trigger that clears the previous flag.
#[tokio::test]
async fn only_one_active_version_per_document() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    let v2 = seed_driver_document(&db, &driver, LICENSE).await;

    assert!(!raw_doc(&db, v1).await.is_active, "v1 is superseded");
    assert!(raw_doc(&db, v2).await.is_active);

    let active: i64 = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT count(*) AS n FROM driver_documents
             WHERE driver_id = $1 AND is_active = TRUE
            "#,
            vec![driver.clone().into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap();
    assert_eq!(active, 1);
}

// -------------------------------------------------------------------- V5 ----

/// V5 — the reason requirement lives in the database, so it holds no matter
/// which caller writes the row. This bypasses the handler entirely.
#[tokio::test]
async fn rejection_without_a_reason_code_is_refused_by_the_database() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let id = seed_driver_document(&db, &driver, LICENSE).await;

    let res = db
        .conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver_documents
               SET review_status = 'REJECTED'::document_review_status
             WHERE id = $1
            "#,
            vec![id.into()],
        ))
        .await;

    let err = res.expect_err("CHECK must reject this write").to_string();
    assert!(
        err.contains("reject_requires_reason"),
        "expected the reason CHECK to fire, got: {err}"
    );
    assert_eq!(
        raw_doc(&db, id).await.status,
        "PENDING",
        "the failed write must leave the row alone"
    );
}

/// V5 — a rejection *with* a code is accepted, so the constraint is not simply
/// blocking all rejections.
#[tokio::test]
async fn rejection_with_a_reason_code_is_accepted() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let id = seed_driver_document(&db, &driver, LICENSE).await;

    set_document_review(&db, id, "REJECTED", Some("NAME_MISMATCH")).await;

    let doc = raw_doc(&db, id).await;
    assert_eq!(doc.status, "REJECTED");
    assert_eq!(doc.reason_code.as_deref(), Some("NAME_MISMATCH"));
}

// -------------------------------------------------------------------- V3 ----

/// V3 — the case that used to knock a working driver offline: an approved
/// document must stay the version of record while a replacement is pending.
#[tokio::test]
async fn approved_version_survives_a_pending_replacement() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "APPROVED", None).await;
    seed_driver_document(&db, &driver, LICENSE).await;

    let d = derive(&versions(&db, &driver, LICENSE).await);
    assert_eq!(d.status, DerivedDocStatus::Approved);
    assert_eq!(d.version, Some(1));
    assert_eq!(d.replacement, Some(Replacement::Pending { version: 2 }));
}

/// V3 — approving the replacement moves the record forward.
#[tokio::test]
async fn approving_a_replacement_moves_the_record() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "APPROVED", None).await;
    let v2 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v2, "APPROVED", None).await;

    let d = derive(&versions(&db, &driver, LICENSE).await);
    assert_eq!(d.version, Some(2));
    assert_eq!(d.doc_id, Some(v2));
    assert!(d.replacement.is_none());
}

/// V3 — rejecting the replacement leaves the record on the approved version.
#[tokio::test]
async fn rejecting_a_replacement_leaves_the_record_on_the_approved_version() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "APPROVED", None).await;
    let v2 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v2, "REJECTED", Some("EXPIRED_DOCUMENT")).await;

    let d = derive(&versions(&db, &driver, LICENSE).await);
    assert_eq!(d.status, DerivedDocStatus::Approved);
    assert_eq!(d.version, Some(1));
    assert!(matches!(d.replacement, Some(Replacement::Rejected { .. })));
}

// ---------------------------------------------------- V9 / activation --------

/// V9 — a driver who never resubmitted must produce exactly the blockers they
/// produced before this change. This is the regression guard for the read-path
/// rewrite: there was no existing document test suite to serve as one.
#[tokio::test]
async fn activation_blockers_unchanged_for_a_driver_who_never_resubmitted() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;

    // A bike needs license + good conduct + insurance; no PSV badge, no
    // inspection sticker. Leave them all pending.
    for ty in ["DRIVING_LICENSE", "CERTIFICATE_OF_GOOD_CONDUCT"] {
        seed_driver_document(&db, &driver, ty).await;
    }

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();

    // Photo was never uploaded, and pending documents do not count as approved.
    assert!(
        blockers.iter().any(|b| b.contains("Profile photo")),
        "expected a photo blocker, got {blockers:?}"
    );
    assert!(
        blockers.iter().any(|b| b.contains("not approved")),
        "pending documents must still block, got {blockers:?}"
    );
    assert!(
        blockers.iter().any(|b| b.contains("Identity document")),
        "missing identity docs must still block, got {blockers:?}"
    );
    // A bike must never be asked for PSV documents.
    assert!(
        !blockers.iter().any(|b| b.contains("PSV")),
        "bike class must not require PSV docs, got {blockers:?}"
    );
}

/// V3 at the activation layer — the behaviour change this work is for. A
/// resubmission over an approved document must no longer create a blocker.
#[tokio::test]
async fn resubmission_does_not_reintroduce_an_activation_blocker() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "APPROVED", None).await;

    let before = db.driver_activation_blockers(&driver).await.unwrap();
    assert!(
        !before.iter().any(|b| b.contains("Driving")),
        "approved license should not block, got {before:?}"
    );

    // The driver uploads a renewal. Their license is still approved.
    seed_driver_document(&db, &driver, LICENSE).await;

    let after = db.driver_activation_blockers(&driver).await.unwrap();
    assert_eq!(
        before, after,
        "a pending replacement must not change activation blockers"
    );
}

// -------------------------------------------------------------------- V7 ----

/// V7 — a review only applies from PENDING. A second reviewer acting on a
/// stale screen changes nothing.
#[tokio::test]
async fn reviewing_an_already_reviewed_document_is_refused() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let id = seed_driver_document(&db, &driver, LICENSE).await;

    db.review_document(
        DocKind::Document,
        id,
        DocumentReviewStatus::Approved,
        "admin-one",
        None,
        None,
    )
    .await
    .expect("first review succeeds");

    let second = db
        .review_document(
            DocKind::Document,
            id,
            DocumentReviewStatus::Rejected,
            "admin-two",
            Some(DocumentRejectReason::ImageUnreadable),
            None,
        )
        .await;

    assert_conflict(second, "the losing reviewer must be refused");

    let doc = raw_doc(&db, id).await;
    assert_eq!(doc.status, "APPROVED", "the first decision stands");
    assert_eq!(doc.reviewed_by.as_deref(), Some("admin-one"));
    assert_eq!(doc.reason_code, None, "no reason from the refused write");
}

/// V7 — reviewing a document id that does not exist is an error, not a silent
/// success. The previous implementation returned 200 OK for this.
#[tokio::test]
async fn reviewing_a_missing_document_is_an_error() {
    let db = connect().await;

    let res = db
        .review_document(
            DocKind::Document,
            -1,
            DocumentReviewStatus::Approved,
            "admin",
            None,
            None,
        )
        .await;

    assert_conflict(res, "a missing document must not report success");
}

/// V5 at the service layer — the friendly error in front of the CHECK.
#[tokio::test]
async fn rejecting_without_a_reason_code_is_refused_by_the_service() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let id = seed_driver_document(&db, &driver, LICENSE).await;

    let res = db
        .review_document(
            DocKind::Document,
            id,
            DocumentReviewStatus::Rejected,
            "admin",
            None,
            None,
        )
        .await;

    match res {
        Err(AppError::ValidationError(_)) => {}
        other => panic!("expected a validation error, got: {other:?}"),
    }
    assert_eq!(raw_doc(&db, id).await.status, "PENDING");
}

/// V7 — two admins deciding the same document at the same moment. Exactly one
/// decision is recorded; the loser is told to reload rather than silently
/// overwriting, and no half-written review is left behind.
#[tokio::test]
async fn concurrent_approve_and_reject_resolve_to_one_decision() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let id = seed_driver_document(&db, &driver, LICENSE).await;

    let a = db.review_document(
        DocKind::Document,
        id,
        DocumentReviewStatus::Approved,
        "admin-approve",
        None,
        None,
    );
    let b = db.review_document(
        DocKind::Document,
        id,
        DocumentReviewStatus::Rejected,
        "admin-reject",
        Some(DocumentRejectReason::WrongDocumentType),
        None,
    );
    let (ra, rb) = tokio::join!(a, b);

    let winners = [ra.is_ok(), rb.is_ok()].iter().filter(|w| **w).count();
    assert_eq!(
        winners, 1,
        "exactly one review must win; got approve={ra:?} reject={rb:?}"
    );

    // Whichever won, the row must be internally consistent: a rejection has a
    // reason, an approval has none.
    let doc = raw_doc(&db, id).await;
    match doc.status.as_str() {
        "APPROVED" => {
            assert_eq!(doc.reviewed_by.as_deref(), Some("admin-approve"));
            assert_eq!(doc.reason_code, None);
        }
        "REJECTED" => {
            assert_eq!(doc.reviewed_by.as_deref(), Some("admin-reject"));
            assert_eq!(doc.reason_code.as_deref(), Some("WRONG_DOCUMENT_TYPE"));
        }
        other => panic!("document left in an unexpected state: {other}"),
    }
}

/// V6 — two uploads racing (a double tap, or a client retrying a request that
/// actually succeeded) must not leave two live submissions behind, and must not
/// surface a duplicate-key error to a driver who simply tapped twice.
///
/// Goes through the real upload path rather than the raw fixture, because the
/// graceful handling of the losing insert is the thing under test.
#[tokio::test]
async fn concurrent_uploads_leave_one_active_version() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let upload = |file_id: &'static str| {
        db.save_driver_documents(
            DriverId(driver.clone()),
            DriverDocumentInput {
                file_id,
                nonce: &[0u8],
                encrypted_key: &[0u8],
                expiry: "2030-01-01",
                doc_type: DriverDocumentType::DrivingLicense,
            },
        )
    };

    let (a, b) = tokio::join!(upload("race-a"), upload("race-b"));
    assert!(a.is_ok(), "first upload should succeed: {a:?}");
    assert!(
        b.is_ok(),
        "a double-tapped upload must not surface a duplicate-key error: {b:?}"
    );

    let active: i64 = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT count(*) AS n FROM driver_documents
             WHERE driver_id = $1 AND document_type = $2::driver_document_type
               AND is_active = TRUE
            "#,
            vec![driver.clone().into(), LICENSE.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "n")
        .unwrap();

    assert_eq!(active, 1, "the partial unique index must hold");
}

/// V8 — a document is reachable only through its owner. Two drivers uploading
/// the same document type must not see or affect each other's versions.
#[tokio::test]
async fn documents_are_scoped_to_their_owner() {
    let db = connect().await;
    let driver_a = seed_driver(&db).await;
    let driver_b = seed_driver(&db).await;

    let a_doc = seed_driver_document(&db, &driver_a, LICENSE).await;
    seed_driver_document(&db, &driver_b, LICENSE).await;

    // Each driver's history contains only their own row.
    let a_versions = versions(&db, &driver_a, LICENSE).await;
    assert_eq!(a_versions.len(), 1);
    assert_eq!(a_versions[0].id, a_doc);

    let b_versions = versions(&db, &driver_b, LICENSE).await;
    assert_eq!(b_versions.len(), 1);
    assert_ne!(b_versions[0].id, a_doc);

    // Driver B's upload starts its own sequence rather than continuing A's.
    assert_eq!(b_versions[0].version, 1);
}

/// V2 — a superseded version is terminal too. An admin working from a stale
/// list must not be able to approve a version the driver already replaced.
#[tokio::test]
async fn a_superseded_version_cannot_be_reviewed() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "REJECTED", Some("PARTIAL_DOCUMENT")).await;
    seed_driver_document(&db, &driver, LICENSE).await;

    let res = db
        .review_document(
            DocKind::Document,
            v1,
            DocumentReviewStatus::Approved,
            "admin",
            None,
            None,
        )
        .await;

    assert_conflict(res, "terminal versions are immutable");
    assert_eq!(raw_doc(&db, v1).await.status, "REJECTED");
}

// ---------------------------------------------------------------------------
// The driver-facing list. It has to cover everything a driver can be blocked
// on, which means all three stores — typed documents, identity documents and
// the profile photo — not just the typed table it originally read.
// ---------------------------------------------------------------------------

/// Fetch the driver's own view of one document, by kind and type.
async fn status_of(
    db: &db_store::Database,
    driver_id: &str,
    kind: DriverDocKind,
    doc_type: &str,
) -> DriverDocumentStatus {
    db.driver_document_statuses(driver_id)
        .await
        .expect("statuses")
        .into_iter()
        .find(|d| d.kind == kind && d.document_type == doc_type)
        .unwrap_or_else(|| {
            panic!("no {kind:?} row for {doc_type} in the driver's list")
        })
}

/// A driver with no identity document still has to be told one is expected,
/// otherwise the requirement is invisible until an admin refuses to activate
/// them and nobody can say why.
#[tokio::test]
async fn an_unsubmitted_identity_document_is_still_listed() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Identity, "NationalId").await;

    assert_eq!(row.status, DerivedDocStatus::NotSubmitted);
    assert!(row.required);
    assert!(
        row.doc_id.is_none(),
        "nothing uploaded means no image to serve"
    );
}

/// Identity documents are versioned like typed ones, so the same
/// approved-survives-a-resubmission rule has to hold for them.
#[tokio::test]
async fn identity_documents_appear_with_their_derived_status() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_identity_document(&db, &driver, "national_id", true).await;
    set_identity_review(&db, v1, "APPROVED", None).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Identity, "national_id").await;
    assert_eq!(row.status, DerivedDocStatus::Approved);
    assert_eq!(row.doc_id, Some(v1));
    assert!(row.has_back, "a captured back image must be offered");
    assert_eq!(row.label, "National ID");

    // A replacement arrives and is rejected: the approval still stands, and the
    // refusal is reported alongside it rather than replacing it.
    let v2 = seed_identity_document(&db, &driver, "national_id", false).await;
    set_identity_review(&db, v2, "REJECTED", Some("NAME_MISMATCH")).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Identity, "national_id").await;
    assert_eq!(row.status, DerivedDocStatus::Approved);
    assert_eq!(
        row.doc_id,
        Some(v1),
        "the thumbnail must show the version that is actually approved"
    );
    assert!(matches!(
        row.replacement,
        Some(Replacement::Rejected { .. })
    ));
}

/// Two identity documents of different subtypes are independent records and
/// must not collapse into one row.
#[tokio::test]
async fn identity_subtypes_are_listed_separately() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    seed_identity_document(&db, &driver, "national_id", true).await;
    seed_identity_document(&db, &driver, "passport", false).await;

    let rows = db.driver_document_statuses(&driver).await.expect("statuses");
    let identity: Vec<_> =
        rows.iter().filter(|d| d.kind == DriverDocKind::Identity).collect();

    assert_eq!(identity.len(), 2, "one row per subtype");
    assert!(identity.iter().any(|d| d.document_type == "national_id"));
    assert!(identity.iter().any(|d| d.document_type == "passport"));
}

/// The profile photo is reviewed like a document but has no document row, so it
/// would be missing from the driver's list entirely unless read off `driver`.
#[tokio::test]
async fn the_profile_photo_is_listed_with_its_review_state() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Photo, "ProfilePhoto").await;
    assert_eq!(row.status, DerivedDocStatus::NotSubmitted);

    set_driver_photo(&db, &driver, "REJECTED", Some("IMAGE_UNREADABLE")).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Photo, "ProfilePhoto").await;
    assert_eq!(row.status, DerivedDocStatus::Rejected);
    assert_eq!(
        row.reason_code,
        Some(DocumentRejectReason::ImageUnreadable),
        "a rejected photo must carry the reason the driver has to act on"
    );
    // Versionless: re-uploading overwrites, so there is never a replacement.
    assert!(row.replacement.is_none());
    assert!(row.version.is_none());
}

/// The image a thumbnail shows must be the version whose status is displayed
/// beside it, or a driver looking at "Approved" would be shown the photo that
/// was refused.
#[tokio::test]
async fn the_listed_row_points_at_the_version_its_status_came_from() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let v1 = seed_driver_document(&db, &driver, LICENSE).await;
    set_document_review(&db, v1, "APPROVED", None).await;
    let v2 = seed_driver_document(&db, &driver, LICENSE).await;

    let row =
        status_of(&db, &driver, DriverDocKind::Document, "DrivingLicense")
            .await;

    assert_eq!(row.status, DerivedDocStatus::Approved);
    assert_eq!(row.doc_id, Some(v1));
    assert_ne!(row.doc_id, Some(v2));
    assert!(!row.has_back, "typed documents are single-sided");
}
