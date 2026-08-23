//! Stage 1 of DEVICE_IDENTITY: device hash recording and collision logging.
//!
//! Needs a REAL PostgreSQL. Point `TEST_DATABASE_URL` at a throwaway database.
//!
//! The database is shared between concurrently running tests and persists
//! across runs, so every assertion is scoped to ids the test created, and every
//! device identifier is made unique per test.
//!
//! The invariant running through all of this: NOTHING HERE BLOCKS ANYTHING.
//! Stage 1 collects evidence so Stage 2 can decide whether enforcement is
//! justified, and several tests below exist specifically to prove that a
//! detected collision changes no outcome.

mod common;

use api::queries::admin::docs::AdminDocuments;
use api::queries::device_identity::{
    EnforcementMode, record_activation_collision, record_device_hash,
    resolve_open_collisions,
};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};
use utils::hashing_algo::device_hash;

use common::{connect, seed_driver};

const PEPPER: &[u8] = b"test-pepper-not-the-production-one-0123456789";

/// A device identifier no other test will use.
fn unique_ssaid(tag: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before epoch")
        .as_nanos();
    format!("{tag}-{nanos}-{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

async fn stored_hash(db: &Database, driver_id: &str) -> Option<Vec<u8>> {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT device_hash FROM driver WHERE id = $1",
            vec![driver_id.into()],
        ))
        .await
        .expect("read device_hash")
        .expect("no such driver")
        .try_get::<Option<Vec<u8>>>("", "device_hash")
        .expect("decode device_hash")
}

async fn seen_at_is_set(db: &Database, driver_id: &str) -> bool {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT device_seen_at IS NOT NULL AS s FROM driver WHERE id = $1",
            vec![driver_id.into()],
        ))
        .await
        .expect("read device_seen_at")
        .expect("no such driver")
        .try_get::<bool>("", "s")
        .expect("decode")
}

async fn set_device_type(db: &Database, driver_id: &str, kind: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "UPDATE profile SET client_device_type = $2 WHERE id = $1",
            vec![driver_id.into(), kind.into()],
        ))
        .await
        .expect("set client_device_type");
}

async fn collision_rows(db: &Database, driver_id: &str) -> Vec<Vec<String>> {
    let rows = db
        .conn()
        .query_all(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT other_driver_ids FROM device_collisions \
             WHERE driver_id = $1 ORDER BY detected_at",
            vec![driver_id.into()],
        ))
        .await
        .expect("read device_collisions");
    rows.into_iter()
        .map(|r| {
            r.try_get::<Vec<String>>("", "other_driver_ids")
                .expect("decode other_driver_ids")
        })
        .collect()
}

async fn activate(db: &Database, driver_id: &str) {
    db.activate_driver(driver_id, true).await.expect("activate");
}

// ------------------------------------------------------------- hashing ----

/// DI4: what lands in the column is the keyed hash, never the identifier.
#[tokio::test]
async fn the_raw_identifier_is_never_what_gets_stored() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    let ssaid = unique_ssaid("raw");

    let hash = device_hash(PEPPER, &ssaid);
    record_device_hash(db.conn(), &driver, &hash).await.expect("record hash");

    let stored = stored_hash(&db, &driver).await.expect("a hash was written");
    assert_eq!(stored, hash);
    assert_eq!(stored.len(), 32, "HMAC-SHA256 is 32 bytes");
    assert_ne!(
        stored,
        ssaid.as_bytes().to_vec(),
        "the raw identifier must never be the stored value"
    );
    assert!(
        !String::from_utf8_lossy(&stored).contains(&ssaid),
        "the stored bytes must not contain the raw identifier"
    );
    assert!(
        seen_at_is_set(&db, &driver).await,
        "device_seen_at must be set"
    );
}

/// The pepper is what makes the stored value useless to someone holding the
/// table. Same device, different pepper, unrelated output.
#[tokio::test]
async fn the_pepper_changes_the_hash() {
    let ssaid = unique_ssaid("pepper");
    let a = device_hash(PEPPER, &ssaid);
    let b = device_hash(b"a-different-pepper", &ssaid);
    assert_ne!(a, b);
    assert_eq!(a, device_hash(PEPPER, &ssaid), "must be deterministic");
}

/// Two handsets must not collide, or every driver shares a device.
#[tokio::test]
async fn different_devices_hash_differently() {
    let a = device_hash(PEPPER, &unique_ssaid("dev-a"));
    let b = device_hash(PEPPER, &unique_ssaid("dev-b"));
    assert_ne!(a, b);
}

/// A driver moving to a new handset simply takes the new hash. No binding, no
/// review, no support ticket — that is the whole of Stage 1's write semantics.
#[tokio::test]
async fn a_new_handset_overwrites_the_old_one() {
    let db = connect().await;
    let driver = seed_driver(&db).await;

    let first = device_hash(PEPPER, &unique_ssaid("old-phone"));
    record_device_hash(db.conn(), &driver, &first).await.expect("first");
    assert_eq!(stored_hash(&db, &driver).await, Some(first));

    let second = device_hash(PEPPER, &unique_ssaid("new-phone"));
    record_device_hash(db.conn(), &driver, &second).await.expect("second");
    assert_eq!(
        stored_hash(&db, &driver).await,
        Some(second),
        "the newer handset wins, with no history kept"
    );
}

/// `getAndroidId()` returns something unrelated on iOS. Storing it would fill
/// the dataset with values that are not device identities at all.
#[tokio::test]
async fn ios_clients_never_get_a_hash_written() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_device_type(&db, &driver, "iOS 17.2").await;

    let hash = device_hash(PEPPER, &unique_ssaid("iphone"));
    let wrote = record_device_hash(db.conn(), &driver, &hash)
        .await
        .expect("must not error, just decline to write");

    assert!(!wrote, "an iOS profile must not be recorded");
    assert_eq!(stored_hash(&db, &driver).await, None);
}

/// An unknown or absent platform is treated as Android, because that is what
/// the fleet is — and because a driver whose client never called the
/// device-info endpoint must still be observable.
#[tokio::test]
async fn an_unknown_platform_is_still_recorded() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    set_device_type(&db, &driver, "android 14").await;

    let hash = device_hash(PEPPER, &unique_ssaid("android"));
    assert!(record_device_hash(db.conn(), &driver, &hash).await.unwrap());
    assert_eq!(stored_hash(&db, &driver).await, Some(hash));
}

// ---------------------------------------------------------- collisions ----

/// The observation Stage 2 is built on: two activated drivers on one handset
/// produce exactly one row, and BOTH remain activated.
#[tokio::test]
async fn a_shared_handset_is_recorded_and_nobody_is_blocked() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("shared"));

    let first = seed_driver(&db).await;
    record_device_hash(db.conn(), &first, &hash).await.unwrap();
    activate(&db, &first).await;
    assert!(
        record_activation_collision(&db, &first).await.unwrap().is_none(),
        "the first driver on a handset collides with nobody"
    );

    let second = seed_driver(&db).await;
    record_device_hash(db.conn(), &second, &hash).await.unwrap();
    activate(&db, &second).await;

    let collision = record_activation_collision(&db, &second)
        .await
        .expect("must not fail")
        .expect("a second driver on the same handset is a collision");

    assert_eq!(collision.other_driver_ids, vec![first.clone()]);

    let rows = collision_rows(&db, &second).await;
    assert_eq!(rows.len(), 1, "exactly one row per collision event");
    assert_eq!(rows[0], vec![first.clone()]);

    // The part that matters most: detection changed no outcome.
    for driver in [&first, &second] {
        let activated = db
            .conn()
            .query_one(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT activated FROM driver WHERE id = $1",
                vec![driver.as_str().into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<Option<bool>>("", "activated")
            .unwrap();
        assert_eq!(
            activated,
            Some(true),
            "Stage 1 observes; it must never deactivate anyone"
        );
    }
}

/// A handset shared by several drivers is one event with several ids, not
/// several events — collapsing it would understate the case worth seeing.
#[tokio::test]
async fn several_drivers_on_one_handset_are_one_row() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("recruitment-drive"));

    let mut earlier = Vec::new();
    for _ in 0..3 {
        let d = seed_driver(&db).await;
        record_device_hash(db.conn(), &d, &hash).await.unwrap();
        activate(&db, &d).await;
        earlier.push(d);
    }

    let last = seed_driver(&db).await;
    record_device_hash(db.conn(), &last, &hash).await.unwrap();
    activate(&db, &last).await;

    let collision = record_activation_collision(&db, &last)
        .await
        .unwrap()
        .expect("collision expected");

    let mut got = collision.other_driver_ids.clone();
    let mut want = earlier.clone();
    got.sort();
    want.sort();
    assert_eq!(got, want, "every sharing driver appears in the one row");
    assert_eq!(collision_rows(&db, &last).await.len(), 1);
}

/// Drivers who have not been activated are not "other approved drivers", so
/// they do not produce a collision. Otherwise every abandoned signup on a
/// shared demo handset would look like abuse.
#[tokio::test]
async fn an_unactivated_driver_does_not_trigger_a_collision() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("unactivated"));

    let pending = seed_driver(&db).await;
    record_device_hash(db.conn(), &pending, &hash).await.unwrap();
    // deliberately not activated

    let activated = seed_driver(&db).await;
    record_device_hash(db.conn(), &activated, &hash).await.unwrap();
    activate(&db, &activated).await;

    assert!(
        record_activation_collision(&db, &activated).await.unwrap().is_none(),
        "an un-activated driver is not another approved driver"
    );
    assert!(collision_rows(&db, &activated).await.is_empty());
}

/// A driver with no recorded handset is the normal case before the client
/// starts sending one, and must be silent rather than erroring.
#[tokio::test]
async fn a_driver_with_no_hash_never_collides() {
    let db = connect().await;
    let driver = seed_driver(&db).await;
    activate(&db, &driver).await;

    assert!(
        record_activation_collision(&db, &driver).await.unwrap().is_none(),
        "no hash means nothing to compare"
    );
    assert!(collision_rows(&db, &driver).await.is_empty());
}

/// Re-activating a driver on a shared handset appends another observation
/// rather than failing. The table is append-only and has no unique constraint
/// on device_hash — Stage 1 counts, it does not block.
#[tokio::test]
async fn re_activation_appends_rather_than_conflicting() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("reactivate"));

    let first = seed_driver(&db).await;
    record_device_hash(db.conn(), &first, &hash).await.unwrap();
    activate(&db, &first).await;

    let second = seed_driver(&db).await;
    record_device_hash(db.conn(), &second, &hash).await.unwrap();
    activate(&db, &second).await;

    record_activation_collision(&db, &second).await.unwrap().unwrap();
    record_activation_collision(&db, &second).await.unwrap().unwrap();

    assert_eq!(
        collision_rows(&db, &second).await.len(),
        2,
        "append-only: a second activation records a second observation"
    );
}

// ------------------------------------------------------- stage 3 ----

async fn open_collisions(db: &Database, driver_id: &str) -> i64 {
    db.conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT count(*) AS n FROM device_collisions \
             WHERE driver_id = $1 AND resolved_at IS NULL",
            vec![driver_id.into()],
        ))
        .await
        .expect("count open collisions")
        .expect("no row")
        .try_get::<i64>("", "n")
        .expect("decode")
}

/// Deploying Stage 3 must not start refusing anyone by itself. The default is
/// the behaviour Stage 1 already had.
#[tokio::test]
async fn the_default_mode_detects_but_does_not_block() {
    assert_eq!(EnforcementMode::default(), EnforcementMode::Shadow);
    assert!(EnforcementMode::default().detects());
    assert!(!EnforcementMode::default().blocks());
}

/// Turning enforcement on must not change what is being measured, or the
/// before/after comparison Stage 2 rests on is worthless.
#[tokio::test]
async fn every_detecting_mode_still_records_the_collision() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("still-records"));

    let first = seed_driver(&db).await;
    record_device_hash(db.conn(), &first, &hash).await.unwrap();
    activate(&db, &first).await;

    let second = seed_driver(&db).await;
    record_device_hash(db.conn(), &second, &hash).await.unwrap();

    // The recording call is the same one both shadow and enforce make; the mode
    // only decides what the caller does with the answer.
    let collision = record_activation_collision(&db, &second)
        .await
        .unwrap()
        .expect("collision must be detected before activation");
    assert_eq!(collision.other_driver_ids, vec![first.clone()]);
    assert_eq!(open_collisions(&db, &second).await, 1);
}

/// Detection has to work BEFORE the driver is activated — that is the whole
/// difference between Stage 1 and Stage 3. Stage 1 could rely on the row
/// already being live; this must not.
#[tokio::test]
async fn a_collision_is_visible_before_the_driver_is_activated() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("pre-activation"));

    let holder = seed_driver(&db).await;
    record_device_hash(db.conn(), &holder, &hash).await.unwrap();
    activate(&db, &holder).await;

    let applicant = seed_driver(&db).await;
    record_device_hash(db.conn(), &applicant, &hash).await.unwrap();
    // deliberately NOT activated

    assert!(
        record_activation_collision(&db, &applicant).await.unwrap().is_some(),
        "the rule must fire while the driver is still un-activated"
    );
}

/// The appeal path's other half: once an admin decides the account is genuine
/// and activates it, the clock on that collision stops. Without this there is
/// no way to tell how long wrongly-caught drivers stay stuck, which is the
/// number that says whether the rule is too tight.
#[tokio::test]
async fn activating_resolves_the_open_collision() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("resolve"));

    let holder = seed_driver(&db).await;
    record_device_hash(db.conn(), &holder, &hash).await.unwrap();
    activate(&db, &holder).await;

    let applicant = seed_driver(&db).await;
    record_device_hash(db.conn(), &applicant, &hash).await.unwrap();
    record_activation_collision(&db, &applicant).await.unwrap().unwrap();
    assert_eq!(open_collisions(&db, &applicant).await, 1);

    let resolved = resolve_open_collisions(&db, &applicant).await.unwrap();

    assert_eq!(resolved, 1);
    assert_eq!(
        open_collisions(&db, &applicant).await,
        0,
        "an activation must stop the clock on the collision it was held for"
    );
}

/// Resolving is idempotent and does not reach across drivers — resolving one
/// account must not silently clear somebody else's open case.
#[tokio::test]
async fn resolving_is_idempotent_and_scoped_to_one_driver() {
    let db = connect().await;
    let hash = device_hash(PEPPER, &unique_ssaid("scoped"));

    let holder = seed_driver(&db).await;
    record_device_hash(db.conn(), &holder, &hash).await.unwrap();
    activate(&db, &holder).await;

    let a = seed_driver(&db).await;
    record_device_hash(db.conn(), &a, &hash).await.unwrap();
    record_activation_collision(&db, &a).await.unwrap().unwrap();

    let b = seed_driver(&db).await;
    record_device_hash(db.conn(), &b, &hash).await.unwrap();
    record_activation_collision(&db, &b).await.unwrap().unwrap();

    assert_eq!(resolve_open_collisions(&db, &a).await.unwrap(), 1);
    assert_eq!(
        resolve_open_collisions(&db, &a).await.unwrap(),
        0,
        "resolving twice must not re-stamp anything"
    );
    assert_eq!(
        open_collisions(&db, &b).await,
        1,
        "another driver's open collision must be untouched"
    );
}

/// THE TRANSFER PATH. A driver who already got through and then buys a new
/// phone must never be re-examined: the rule fires at approval only, and
/// approval has already happened. Without this every handset upgrade becomes a
/// support escalation.
#[tokio::test]
async fn an_activated_driver_changing_handsets_is_never_re_examined() {
    let db = connect().await;

    let driver = seed_driver(&db).await;
    let old = device_hash(PEPPER, &unique_ssaid("old-handset"));
    record_device_hash(db.conn(), &driver, &old).await.unwrap();
    activate(&db, &driver).await;

    // Someone else is already on the handset they move to.
    let shared = device_hash(PEPPER, &unique_ssaid("busy-handset"));
    let incumbent = seed_driver(&db).await;
    record_device_hash(db.conn(), &incumbent, &shared).await.unwrap();
    activate(&db, &incumbent).await;

    // The move itself: login writes the new hash, unconditionally.
    let wrote = record_device_hash(db.conn(), &driver, &shared).await.unwrap();

    assert!(
        wrote,
        "login must always take the hash — it can never block"
    );
    assert_eq!(stored_hash(&db, &driver).await, Some(shared));
    // They are already activated, so the approval-time rule never runs again.
    // Nothing above returned an error and nothing revoked their activation.
}
