//! An approved document cannot be replaced by the driver who owns it.
//!
//! The rule under test: once an admin has approved a document, the version they
//! verified is what the account holds until it nears expiry, expires, or an
//! admin reopens it. Before this existed, a driver could approve-then-swap any
//! document at will and keep their approved standing while doing it — which is
//! the same as never having verified it.
//!
//! These drive the real write paths (`save_driver_documents`,
//! `save_driver_identity_documents`, `set_driver_photo_tx`) rather than
//! asserting on the pure rule, which `doc_status`'s own unit tests already
//! cover. What is being tested here is that the three upload paths actually
//! consult it, and that a refusal arrives as a 409 rather than a 500.

mod common;

use api::queries::docs::{
    Documents, DriverDocumentInput, DriverIdentityInputs,
};
use api::queries::drivers::DriverQueries;
use api::queries::resubmission;
use api::schemas::docs::DriverDocumentType;
use api::types::DriverId;
use chrono::{Duration, Utc};
use common::{
    connect, seed_driver, seed_driver_document, seed_identity_document,
    set_document_expiry, set_document_review, set_driver_photo,
    set_identity_review,
};
use db_store::Database;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

/// Serialises the uploads in this binary.
///
/// The database runs SERIALIZABLE, and `set_document_version()` both reads
/// (`MAX(version)`) and writes (`is_active = FALSE`) on every insert. On the
/// test database `driver_documents` holds a few hundred rows, so the planner
/// picks sequential scans and Postgres escalates those predicate locks to the
/// whole relation — which makes two uploads for *different drivers* conflict
/// and one of them get cancelled as a pivot. Production has neither the small
/// table nor a dozen simultaneous uploaders, and the upload paths retry
/// serialization aborts anyway.
///
/// So this is a fixture problem, not a product one, and it is fixed here rather
/// than by loosening the assertions. Each test still exercises the real write
/// path; they simply do not overlap.
static ONE_UPLOAD_AT_A_TIME: tokio::sync::Mutex<()> =
    tokio::sync::Mutex::const_new(());

/// A date `days` from today, in the `yyyy-MM-dd` the app posts.
fn in_days(days: i64) -> String {
    (Utc::now().date_naive() + Duration::days(days)).to_string()
}

async fn upload_licence(db: &Database, driver_id: &str) -> utils::Result<()> {
    db.save_driver_documents(
        DriverId(driver_id.to_owned()),
        DriverDocumentInput {
            file_id: "file-replacement",
            nonce: &[0],
            encrypted_key: &[0],
            expiry: &in_days(365),
            doc_type: DriverDocumentType::DrivingLicense,
        },
    )
    .await
}

async fn upload_identity(db: &Database, driver_id: &str) -> utils::Result<()> {
    db.save_driver_identity_documents(
        DriverId(driver_id.to_owned()),
        DriverIdentityInputs {
            id_number: "12345678",
            document_subtype: "national_id",
            file_id_front: "front-replacement",
            front_nonce: &[0],
            front_encrypted_key: &[0],
            back_nonce: &[0],
            back_encrypted_key: &[0],
            file_id_back: "back-replacement",
        },
    )
    .await
}

async fn upload_photo(db: &Database, driver_id: &str) -> utils::Result<()> {
    db.set_driver_photo_tx(
        DriverId(driver_id.to_owned()),
        "photo-replacement".to_owned(),
        &[0],
        &[0],
    )
    .await
}

/// A refusal must be a 409 the driver can read, not a 500. The status is the
/// point: `From<AppError> for utils::Error` flattens to `Internal`, so a
/// refusal routed the wrong way arrives as "the server is broken" instead of
/// "you may not do this".
fn assert_refused(result: utils::Result<()>) -> String {
    match result {
        Ok(()) => panic!("expected the upload to be refused"),
        Err(utils::Error::Http(code, message, _)) => {
            assert_eq!(
                code,
                axum::http::StatusCode::CONFLICT,
                "a refusal is a conflict, not {code}"
            );
            message
        }
        Err(other) => panic!("expected a 409 refusal, got {other:?}"),
    }
}

async fn licence_versions(db: &Database, driver_id: &str) -> usize {
    api::schemas::docs::Entity::find()
        .filter(api::schemas::docs::Column::DriverId.eq(driver_id))
        .all(db.conn())
        .await
        .expect("read documents")
        .len()
}

#[tokio::test]
async fn an_approved_document_cannot_be_replaced() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(365)).await;

    let message = assert_refused(upload_licence(&db, &driver).await);

    assert!(
        message.contains("Contact support"),
        "the refusal must point somewhere, got: {message}"
    );
    assert_eq!(
        licence_versions(&db, &driver).await,
        1,
        "the refused upload must not have written a version"
    );
}

/// Expiry does not reopen a document. It keeps its approved status once it
/// lapses, so a rule that unfroze expired documents would leave every driver
/// one expiry date away from swapping one unobserved — and it is the swap, not
/// the lapse, that this guards against. The cost is deliberate: renewals go
/// through an admin.
#[tokio::test]
async fn an_expired_document_is_still_frozen() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(-1)).await;

    assert_refused(upload_licence(&db, &driver).await);
    assert_eq!(
        licence_versions(&db, &driver).await,
        1,
        "the refused upload must not have written a version"
    );
}

/// The same document one day before expiry — there is no grace period, so the
/// answer is identical. This is the case the driver actually hits when their
/// licence is about to run out.
#[tokio::test]
async fn a_document_about_to_expire_is_still_frozen() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(1)).await;

    assert_refused(upload_licence(&db, &driver).await);
}

/// The lock is about approvals, not about uploading in general. A driver told
/// to retake a blurry photo must be able to act on that.
#[tokio::test]
async fn a_rejected_document_can_still_be_fixed() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "REJECTED", Some("IMAGE_UNREADABLE")).await;

    upload_licence(&db, &driver)
        .await
        .expect("a rejected document is the whole reason resubmission exists");
}

/// Onboarding posts each document once and a client retrying after a network
/// error posts it again. Refusing that would break a legitimate retry to solve
/// a problem we do not have.
#[tokio::test]
async fn a_document_awaiting_review_still_accepts_a_retry() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;

    upload_licence(&db, &driver)
        .await
        .expect("a pending document is not frozen");
}

#[tokio::test]
async fn an_admin_unlock_admits_exactly_one_replacement() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(365)).await;

    assert_refused(upload_licence(&db, &driver).await);

    resubmission::grant_unlock(
        db.conn(),
        &driver,
        resubmission::KIND_DOCUMENT,
        "DrivingLicense",
        "admin-uuid",
        Some("driver renewed early"),
    )
    .await
    .expect("grant unlock");

    upload_licence(&db, &driver)
        .await
        .expect("the unlock admits the replacement");

    // Spent. Without this the unlock would be a standing exemption and the
    // freeze would quietly stop meaning anything after the first one.
    let message = assert_refused(upload_licence(&db, &driver).await);
    assert!(!message.is_empty());
    assert!(
        resubmission::open_grant(
            db.conn(),
            &driver,
            resubmission::KIND_DOCUMENT,
            "DrivingLicense"
        )
        .await
        .expect("read grant")
        .is_none(),
        "the grant must be marked used, not left open"
    );
}

#[tokio::test]
async fn unlocking_twice_does_not_bank_two_replacements() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(365)).await;

    let first = resubmission::grant_unlock(
        db.conn(),
        &driver,
        resubmission::KIND_DOCUMENT,
        "DrivingLicense",
        "admin-uuid",
        None,
    )
    .await
    .expect("first unlock");
    let second = resubmission::grant_unlock(
        db.conn(),
        &driver,
        resubmission::KIND_DOCUMENT,
        "DrivingLicense",
        "another-admin",
        None,
    )
    .await
    .expect("second unlock");

    assert_eq!(
        first.id, second.id,
        "the second unlock must return the open grant, not create another"
    );

    upload_licence(&db, &driver).await.expect("one replacement");
    assert_refused(upload_licence(&db, &driver).await);
}

/// An identity document has no expiry, so it never thaws on its own. This is
/// the strictest case of the rule and the one it exists for: a verified ID must
/// not be swappable.
#[tokio::test]
async fn an_approved_identity_document_never_reopens_on_its_own() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_identity_document(&db, &driver, "national_id", true).await;
    set_identity_review(&db, doc, "APPROVED", None).await;

    let message = assert_refused(upload_identity(&db, &driver).await);
    assert!(
        message.contains("Contact support"),
        "with no date to offer, the refusal must point somewhere: {message}"
    );

    resubmission::grant_unlock(
        db.conn(),
        &driver,
        resubmission::KIND_IDENTITY,
        "national_id",
        "admin-uuid",
        Some("driver replaced a lost ID"),
    )
    .await
    .expect("grant unlock");

    upload_identity(&db, &driver)
        .await
        .expect("an admin unlock is the way back");
}

/// The photo is the worst case: it is stored in place with no version history,
/// so replacing an approved one leaves nothing behind to show that the verified
/// face changed.
#[tokio::test]
async fn an_approved_profile_photo_cannot_be_overwritten() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_driver_photo(&db, &driver, "APPROVED", None).await;

    let before = api::schemas::driver::Entity::find_by_id(&driver)
        .one(db.conn())
        .await
        .expect("read driver")
        .expect("driver exists");

    assert_refused(upload_photo(&db, &driver).await);

    let after = api::schemas::driver::Entity::find_by_id(&driver)
        .one(db.conn())
        .await
        .expect("read driver")
        .expect("driver exists");
    assert_eq!(
        before.photo_id, after.photo_id,
        "the approved photo must still be the one on file"
    );
}

/// Replacing a photo has to put it back into review. `review_driver_photo` only
/// acts on a row whose status is Pending, so a replacement that inherited
/// REJECTED would sit there permanently unreviewable — the driver having done
/// exactly what they were asked to.
#[tokio::test]
async fn a_replaced_photo_goes_back_into_review() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_driver_photo(&db, &driver, "REJECTED", Some("IMAGE_UNREADABLE")).await;

    upload_photo(&db, &driver).await.expect("a rejected photo can be retaken");

    let row = api::schemas::driver::Entity::find_by_id(&driver)
        .one(db.conn())
        .await
        .expect("read driver")
        .expect("driver exists");

    assert_eq!(
        row.photo_review_status,
        api::schemas::docs::DocumentReviewStatus::Pending,
        "the new photo is awaiting review"
    );
    assert_eq!(
        row.photo_reason_code, None,
        "the old rejection reason must not follow the driver onto the new photo"
    );
    assert_eq!(row.photo_reviewed_at, None);
}

/// What the app reads to decide whether to offer the button. It has to agree
/// with what the upload path will actually do, or the driver taps Resubmit and
/// gets a 409.
#[tokio::test]
async fn the_documents_list_reports_the_lock() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    // Already lapsed, to pin that expiry buys the driver nothing here either.
    set_document_expiry(&db, doc, &in_days(-1)).await;

    let listed =
        db.driver_document_statuses(&driver).await.expect("list documents");
    let licence = listed
        .iter()
        .find(|d| d.document_type == "DrivingLicense")
        .expect("licence is listed");

    assert!(
        !licence.can_resubmit,
        "an approved licence is frozen, expired or not"
    );

    let identity = listed
        .iter()
        .find(|d| d.kind == api::queries::docs::DriverDocKind::Identity)
        .expect("identity row is listed");
    assert!(
        identity.can_resubmit,
        "nothing submitted yet, so nothing is frozen"
    );
}

/// The dashboard reads `document_key` off the admin list and posts it straight
/// back as the thing to unlock. If the two vocabularies drift, an admin reopens
/// a document, sees a success, and the driver is still refused — a failure with
/// no visible symptom on either side. So they are pinned against each other
/// here rather than by eye.
#[tokio::test]
async fn the_admin_document_key_is_what_an_unlock_is_keyed_on() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    use api::queries::admin::docs::AdminDocuments;

    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(365)).await;
    let identity =
        seed_identity_document(&db, &driver, "national_id", true).await;
    set_identity_review(&db, identity, "APPROVED", None).await;
    set_driver_photo(&db, &driver, "APPROVED", None).await;

    let admin_view =
        db.list_driver_documents(&driver).await.expect("admin document list");

    for row in &admin_view {
        // Exactly what the dashboard will send.
        resubmission::grant_unlock(
            db.conn(),
            &driver,
            row.kind,
            &row.document_key,
            "admin-uuid",
            Some("keyed off the admin list"),
        )
        .await
        .expect("grant unlock");
    }

    // Each upload path must now find the grant the admin list pointed at.
    upload_licence(&db, &driver).await.expect("licence unlocked");
    upload_identity(&db, &driver).await.expect("identity unlocked");
    upload_photo(&db, &driver).await.expect("photo unlocked");
}

#[tokio::test]
async fn an_unlock_shows_up_in_the_documents_list() {
    let _guard = ONE_UPLOAD_AT_A_TIME.lock().await;
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let doc = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, doc, "APPROVED", None).await;
    set_document_expiry(&db, doc, &in_days(365)).await;

    resubmission::grant_unlock(
        db.conn(),
        &driver,
        resubmission::KIND_DOCUMENT,
        "DrivingLicense",
        "admin-uuid",
        None,
    )
    .await
    .expect("grant unlock");

    let listed =
        db.driver_document_statuses(&driver).await.expect("list documents");
    let licence = listed
        .iter()
        .find(|d| d.document_type == "DrivingLicense")
        .expect("licence is listed");

    assert!(
        licence.can_resubmit,
        "an unlocked document must offer the button, or the driver cannot use \
         the grant an admin just made them"
    );
}
