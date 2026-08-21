//! Activation-blocker behaviour that must NOT change.
//!
//! Separate from `documents.rs` on purpose: everything here compiles and passes
//! against the code as it stood *before* the document-versioning work, so it can
//! be run first to establish a baseline and then re-run afterwards. There was no
//! existing document test suite, so "the existing suite still passes" proves
//! nothing on its own — this file is the real regression guard.
//!
//! The one deliberate behaviour change (a pending replacement no longer
//! de-activates a driver with an approved document) is asserted in
//! `documents.rs`, not here.

mod common;

use api::queries::admin::docs::AdminDocuments;

use common::{
    connect, seed_driver, seed_driver_document, seed_vehicle,
    set_document_review,
};

/// A driver with nothing uploaded blocks on every required document.
#[tokio::test]
async fn bare_driver_blocks_on_everything() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();

    assert!(blockers.iter().any(|b| b.contains("Profile photo")));
    assert!(blockers.iter().any(|b| b.contains("Identity document")));
    assert!(blockers.iter().any(|b| b.contains("not uploaded")));
    assert!(blockers.iter().any(|b| b.contains("vehicle category")));
}

/// Pending documents block. Uploading is not approval.
#[tokio::test]
async fn pending_documents_still_block() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;
    seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();
    assert!(
        blockers.iter().any(|b| b.contains("not approved")),
        "a pending document must block, got {blockers:?}"
    );
}

/// A rejected document blocks.
#[tokio::test]
async fn rejected_documents_still_block() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;
    let id = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, id, "REJECTED", Some("IMAGE_UNREADABLE")).await;

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();
    assert!(
        blockers.iter().any(|b| b.contains("not approved")),
        "a rejected document must block, got {blockers:?}"
    );
}

/// An approved document stops blocking. The baseline for the V3 work.
#[tokio::test]
async fn approved_document_stops_blocking() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "boda").await;
    let id = seed_driver_document(&db, &driver, "DRIVING_LICENSE").await;
    set_document_review(&db, id, "APPROVED", None).await;

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();
    assert!(
        !blockers.iter().any(|b| b.contains("Driving")
            || b.contains("Motorcycle")
            || b.contains("Licence")),
        "an approved license must not block, got {blockers:?}"
    );
}

/// Vehicle class still decides which documents are required: a bike is never
/// asked for a PSV badge or an inspection sticker, a car always is.
#[tokio::test]
async fn vehicle_class_still_selects_the_required_document_set() {
    let db = connect().await;

    let bike = seed_driver(&db).await;
    seed_vehicle(&db, &bike, "boda").await;
    let bike_blockers = db.driver_activation_blockers(&bike).await.unwrap();
    assert!(
        !bike_blockers.iter().any(|b| b.contains("PSV")),
        "bike must not require PSV docs, got {bike_blockers:?}"
    );

    let car = seed_driver(&db).await;
    seed_vehicle(&db, &car, "Taxi").await;
    let car_blockers = db.driver_activation_blockers(&car).await.unwrap();
    assert!(
        car_blockers.iter().any(|b| b.contains("PSV")),
        "car must require PSV docs, got {car_blockers:?}"
    );
}

/// The optional KRA PIN never blocks activation, for any class.
#[tokio::test]
async fn optional_documents_never_block() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    seed_vehicle(&db, &driver, "Taxi").await;

    let blockers = db.driver_activation_blockers(&driver).await.unwrap();
    assert!(
        !blockers.iter().any(|b| b.to_uppercase().contains("KRA")),
        "KRA is optional and must never block, got {blockers:?}"
    );
}
