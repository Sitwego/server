//! Stage 0 of DEVICE_IDENTITY: one person, one approved driver account.
//!
//! Needs a REAL PostgreSQL. Almost nothing here is Rust logic — the
//! normalisation is a generated column and the rule itself is a partial unique
//! index, so a mock would assert only that the test agrees with itself. Point
//! `TEST_DATABASE_URL` at a throwaway database.
//!
//! The database is shared between concurrently running tests and persists
//! across runs, so every assertion is scoped to ids the test created, and every
//! ID number below is made unique per test with `unique_id`. Two tests sharing
//! a literal ID number would collide with each other rather than with the thing
//! under test — which is the failure this suite exists to detect.

mod common;

use api::queries::admin::docs::{AdminDocuments, DocKind};
use api::schemas::docs::DocumentReviewStatus;
use redis_store::r_types::AppError;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

use common::{
    connect, seed_driver, seed_identity_document_with_number,
    set_identity_review,
};

/// A national ID number no other test will use.
///
/// Digits only and never leading-zero, because the canonical form strips
/// leading zeros: `0123` and `123` are the same person, and a helper that
/// emitted both would manufacture a collision that means nothing.
fn unique_id(tag: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos() as u64;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tag_digits: u64 = tag.bytes().map(u64::from).sum::<u64>() % 1_000;
    format!(
        "1{:011}{:03}{:04}",
        nanos % 100_000_000_000,
        tag_digits,
        seq
    )
}

/// The generated canonical form of one identity document row.
async fn canonical_of(db: &db_store::Database, doc_id: i64) -> Option<String> {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT id_number_canonical FROM driver_identity_documents \
             WHERE id = $1",
            vec![doc_id.into()],
        ))
        .await
        .expect("read canonical")
        .expect("no such identity document")
        .try_get::<Option<String>>("", "id_number_canonical")
        .expect("decode canonical")
}

/// The person-level key claimed on the driver row.
async fn driver_key(
    db: &db_store::Database,
    driver_id: &str,
    column: &str,
) -> Option<String> {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!("SELECT {column} AS k FROM driver WHERE id = $1"),
            vec![driver_id.into()],
        ))
        .await
        .expect("read driver key")
        .expect("no such driver")
        .try_get::<Option<String>>("", "k")
        .expect("decode driver key")
}

async fn review_status(db: &db_store::Database, doc_id: i64) -> String {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT review_status::text AS s FROM driver_identity_documents \
             WHERE id = $1",
            vec![doc_id.into()],
        ))
        .await
        .expect("read review status")
        .expect("no such identity document")
        .try_get::<String>("", "s")
        .expect("decode review status")
}

async fn approve(db: &db_store::Database, doc_id: i64) -> Result<(), AppError> {
    db.review_document(
        DocKind::Identity,
        doc_id,
        DocumentReviewStatus::Approved,
        "admin-test",
        None,
        None,
    )
    .await
}

// ----------------------------------------------------------- the rule ----

/// The whole point: two people cannot both be approved on one ID number.
///
/// Asserted by attempting the second approval, not by reading the schema — an
/// index that exists but is INVALID, or a hook that never fires, both look
/// fine from the DDL.
#[tokio::test]
async fn a_second_driver_cannot_be_approved_on_the_same_national_id() {
    let db = connect().await;
    let number = unique_id("dup");

    let first = seed_driver(&db).await;
    let first_doc = seed_identity_document_with_number(
        &db,
        &first,
        "national_id",
        true,
        &number,
    )
    .await;
    approve(&db, first_doc).await.expect("first approval must succeed");

    let second = seed_driver(&db).await;
    let second_doc = seed_identity_document_with_number(
        &db,
        &second,
        "national_id",
        true,
        &number,
    )
    .await;

    match approve(&db, second_doc).await {
        Err(AppError::Conflict(_)) => {}
        other => panic!("second approval must conflict, got {other:?}"),
    }
}

/// A collision holds the document for review. It does not reject the driver,
/// deactivate them, or blow up.
#[tokio::test]
async fn a_collision_leaves_the_document_pending_and_the_driver_untouched() {
    let db = connect().await;
    let number = unique_id("pending");

    let first = seed_driver(&db).await;
    let first_doc = seed_identity_document_with_number(
        &db,
        &first,
        "national_id",
        true,
        &number,
    )
    .await;
    approve(&db, first_doc).await.expect("first approval");

    let second = seed_driver(&db).await;
    let second_doc = seed_identity_document_with_number(
        &db,
        &second,
        "national_id",
        true,
        &number,
    )
    .await;
    let err = approve(&db, second_doc).await.expect_err("must conflict");

    assert!(
        matches!(err, AppError::Conflict(_)),
        "a duplicate ID is not a server fault; got {err:?}"
    );
    assert_eq!(
        review_status(&db, second_doc).await,
        "PENDING",
        "the transaction must roll back, leaving the document reviewable"
    );
    assert_eq!(
        driver_key(&db, &second, "national_id_canonical").await,
        None,
        "the losing driver must not have claimed the number"
    );
    assert_eq!(
        driver_key(&db, &first, "national_id_canonical").await.as_deref(),
        Some(number.as_str()),
        "the rightful holder keeps the number"
    );
}

/// The case a naive index on the document table would have broken: a driver
/// replacing a damaged card keeps their number, and must not be blocked by
/// their own earlier approval.
#[tokio::test]
async fn the_same_driver_can_be_reapproved_on_the_same_number() {
    let db = connect().await;
    let number = unique_id("resubmit");
    let driver = seed_driver(&db).await;

    let v1 = seed_identity_document_with_number(
        &db,
        &driver,
        "national_id",
        true,
        &number,
    )
    .await;
    approve(&db, v1).await.expect("first approval");

    let v2 = seed_identity_document_with_number(
        &db,
        &driver,
        "national_id",
        true,
        &number,
    )
    .await;
    approve(&db, v2).await.expect(
        "a driver replacing their own ID card must not collide with themselves",
    );

    assert_eq!(
        driver_key(&db, &driver, "national_id_canonical").await.as_deref(),
        Some(number.as_str())
    );
}

/// Rejected and abandoned applications must not reserve an ID number, or a
/// typo'd application would lock a real person out of the platform.
#[tokio::test]
async fn a_rejected_application_does_not_reserve_the_number() {
    let db = connect().await;
    let number = unique_id("rejected");

    let loser = seed_driver(&db).await;
    let loser_doc = seed_identity_document_with_number(
        &db,
        &loser,
        "national_id",
        true,
        &number,
    )
    .await;
    // Straight to the row, so the arrangement does not depend on the code
    // under test.
    set_identity_review(&db, loser_doc, "REJECTED", Some("NAME_MISMATCH"))
        .await;

    // ...and one that was uploaded and never reviewed at all.
    let abandoned = seed_driver(&db).await;
    seed_identity_document_with_number(
        &db,
        &abandoned,
        "national_id",
        true,
        &number,
    )
    .await;

    let genuine = seed_driver(&db).await;
    let genuine_doc = seed_identity_document_with_number(
        &db,
        &genuine,
        "national_id",
        true,
        &number,
    )
    .await;

    approve(&db, genuine_doc).await.expect(
        "a rejected or unreviewed application must not block a real one",
    );
}

/// National IDs and passports are separate key spaces. A passport number that
/// reads like an ID number belongs to a different person's namespace.
#[tokio::test]
async fn passport_and_national_id_are_independent_namespaces() {
    let db = connect().await;
    let number = unique_id("namespace");

    let id_holder = seed_driver(&db).await;
    let id_doc = seed_identity_document_with_number(
        &db,
        &id_holder,
        "national_id",
        true,
        &number,
    )
    .await;
    approve(&db, id_doc).await.expect("national id approval");

    let passport_holder = seed_driver(&db).await;
    let passport_doc = seed_identity_document_with_number(
        &db,
        &passport_holder,
        "passport",
        true,
        &number,
    )
    .await;
    approve(&db, passport_doc)
        .await
        .expect("a passport must not collide with a national ID");

    assert_eq!(
        driver_key(&db, &passport_holder, "passport_no_canonical")
            .await
            .as_deref(),
        Some(number.as_str())
    );
    assert_eq!(
        driver_key(&db, &passport_holder, "national_id_canonical").await,
        None,
        "a passport must not be written into the national ID column"
    );
}

/// Two drivers cannot share a passport number either — the bypass that
/// enforcing only the national ID would have left open.
#[tokio::test]
async fn a_second_driver_cannot_be_approved_on_the_same_passport() {
    let db = connect().await;
    let number = format!("AK{}", unique_id("passport"));

    let first = seed_driver(&db).await;
    let first_doc = seed_identity_document_with_number(
        &db, &first, "passport", true, &number,
    )
    .await;
    approve(&db, first_doc).await.expect("first approval");

    let second = seed_driver(&db).await;
    let second_doc = seed_identity_document_with_number(
        &db, &second, "passport", true, &number,
    )
    .await;

    match approve(&db, second_doc).await {
        Err(AppError::Conflict(_)) => {}
        other => panic!("duplicate passport must conflict, got {other:?}"),
    }
}

// -------------------------------------------------------- normalisation ----

/// The acceptance case from DEVICE_IDENTITY §0.2. Without this, the index
/// catches roughly nothing: Kenyan ID numbers arrive with leading zeros eaten
/// by spreadsheets, spaces inserted by hand, and O/0 and I/1 confused by
/// whoever transcribed the card.
#[tokio::test]
async fn spacing_leading_zeros_and_letter_confusion_all_normalise_alike() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let forms = ["01234567", "1234567", "1 234 567", "I234567", "l234567"];
    let mut seen = Vec::new();
    for form in forms {
        let doc = seed_identity_document_with_number(
            &db,
            &driver,
            "national_id",
            true,
            form,
        )
        .await;
        seen.push((form, canonical_of(&db, doc).await));
    }

    for (form, canonical) in &seen {
        assert_eq!(
            canonical.as_deref(),
            Some("1234567"),
            "{form} must normalise to 1234567"
        );
    }
}

/// Passport letters are real. Folding O to 0 there would invent collisions
/// between unrelated people, so only case and punctuation are normalised.
#[tokio::test]
async fn passport_normalisation_keeps_letters() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let doc = seed_identity_document_with_number(
        &db,
        &driver,
        "passport",
        true,
        "ak-012 3456",
    )
    .await;

    assert_eq!(
        canonical_of(&db, doc).await.as_deref(),
        Some("AK0123456"),
        "uppercase and strip punctuation, but keep the letters and the zero"
    );
}

/// A number that normalises to nothing is not a key, and must not become one —
/// otherwise every driver who typed junk would collide with every other.
#[tokio::test]
async fn a_number_that_normalises_to_nothing_never_collides() {
    let db = connect().await;

    let first = seed_driver(&db).await;
    let first_doc = seed_identity_document_with_number(
        &db,
        &first,
        "national_id",
        true,
        "---",
    )
    .await;
    assert_eq!(
        canonical_of(&db, first_doc).await,
        None,
        "punctuation-only must normalise to NULL, not to an empty string"
    );
    approve(&db, first_doc).await.expect("first approval");

    let second = seed_driver(&db).await;
    let second_doc = seed_identity_document_with_number(
        &db,
        &second,
        "national_id",
        true,
        "  ",
    )
    .await;
    approve(&db, second_doc)
        .await
        .expect("two unusable numbers must not collide with each other");

    assert_eq!(
        driver_key(&db, &second, "national_id_canonical").await,
        None,
        "an unusable number must not be claimed as a key"
    );
}

// ------------------------------------------------------------- DI5 guard ----

/// Reviewing a TYPED document must be completely unaffected by any of this.
/// The hook is scoped to identity documents, and this is the assertion that
/// says so rather than the comment claiming it.
#[tokio::test]
async fn typed_document_review_is_untouched() {
    use common::seed_driver_document;

    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;

    db.review_document(
        DocKind::Document,
        doc,
        DocumentReviewStatus::Approved,
        "admin-test",
        None,
        None,
    )
    .await
    .expect("approving a typed document must not touch identity uniqueness");

    assert_eq!(
        driver_key(&db, &driver, "national_id_canonical").await,
        None,
        "a licence approval must not claim an identity key"
    );
}
