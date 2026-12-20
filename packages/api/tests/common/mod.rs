// Each integration test binary compiles this module separately and uses only
// the helpers it needs, so anything used by one binary looks dead to the
// others. That is a limitation of Rust's tests/common layout, not unused code.
#![allow(dead_code)]

//! Shared harness for the promotion integration tests.
//!
//! These tests need a REAL PostgreSQL with PostGIS — the invariants under test
//! (row locking, partial unique indexes, CHECK constraints, the per-rider
//! trigger) are enforced by the database, so a mock would test nothing that
//! matters. Point `TEST_DATABASE_URL` at a throwaway database.
//!
//! Every fixture below is uniquely keyed, and tests run concurrently against
//! ONE shared database that also persists between runs. So a test must only
//! assert about rows it created itself: anything phrased as "the best campaign"
//! or "how many campaigns exist" will be answered by whatever another test —
//! or a previous run — happened to leave behind. Filter to your own ids.

use std::sync::{Arc, LazyLock};

use api::APIContext;
use api::config::config::Config;
use api::queries::standby::{self, AreaInput, SaveArea};
use api::schemas::promotions::{
    self, PromotionChannel, PromotionDiscountType, PromotionStatus,
};
use db_store::{ConnectOptions, Database};
use redis_store::{RedisConfig, RedisConnectionPool};
use sea_orm::{ActiveValue, ConnectionTrait, DbBackend, Statement};
use utils::{executor::Executor, gen_strings::ulid_string};

/// Connection string for the test database. Defaults to the same local
/// instance the CI job provisions.
pub fn test_database_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| {
            "postgres://postgres:postgres@127.0.0.1:5432/sitwego_test"
                .to_string()
        })
}

/// Opens a pooled connection to the test database.
///
/// The pool is sized generously because the concurrency tests deliberately
/// fire many simultaneous reservations; too small a pool would serialise them
/// in the client and quietly stop testing what they claim to test.
pub async fn connect() -> Arc<Database> {
    let mut opts = ConnectOptions::new(test_database_url());
    opts.max_connections(64).min_connections(4);
    Arc::new(
        Database::new(opts, Executor)
            .await
            .expect("connect to test database (is TEST_DATABASE_URL set?)"),
    )
}

/// Connects to a Redis for the tests that need one (session revocation caches
/// there). `TEST_REDIS_PORT` overrides the port so a scratch instance can be
/// used instead of a developer's real one.
pub async fn connect_redis() -> Arc<RedisConnectionPool> {
    let port = std::env::var("TEST_REDIS_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(6379);
    Arc::new(
        RedisConnectionPool::new(RedisConfig {
            host: "127.0.0.1".to_string(),
            port,
            ..Default::default()
        })
        .await
        .expect("connect to test Redis (is one running?)"),
    )
}

/// The API's configuration with every optional feature at its default, pointed
/// at the test database and Redis.
pub fn test_config() -> Config {
    let redis_port =
        std::env::var("TEST_REDIS_PORT").unwrap_or_else(|_| "6379".into());
    let database_url = test_database_url();
    let vars = [
        ("DATABASE_URL", database_url.as_str()),
        ("DATABASE_MAX_CONNECTIONS", "10"),
        ("ORIGIN", "http://localhost"),
        ("APP_ENV", "test"),
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", redis_port.as_str()),
        ("REDIS_POOL_SIZE", "5"),
        ("REDIS_PARTITION", "0"),
        ("RECONNECT_MAX_ATTEMPTS", "3"),
        ("RECONNECT_DELAY", "100"),
        ("EXP_TTL", "600"),
        ("DEFAULT_TTL", "600"),
        ("DEFAULT_HASH_TTL", "600"),
        ("STREAM_READ_COUNT", "10"),
        ("PORT", "0"),
        ("KMS_KEY_ID", "test"),
        ("BUCKET", "test"),
        ("JWT_SECRETE_KEY", "test"),
        ("AWS_REGION", "test"),
        ("AWS_ACCESS_KEY_ID", "test"),
        ("AWS_SECRET_ACCESS_KEY", "test"),
        // Nothing listens here: no test may send a real push or message.
        ("GORUSH_URL", "http://127.0.0.1:9"),
        ("TWILIO_ACCOUNT_SID", "test"),
        ("TWILIO_AUTH_TOKEN", "test"),
        ("TWILIO_VERIFY_SERVICE_SID", "test"),
        ("OTP_API_KEY", "test"),
    ];
    envy::from_iter(vars.map(|(k, v)| (k.to_string(), v.to_string())))
        .expect("test config")
}

/// Runs a test on one runtime shared by the whole binary, so that its tests can
/// also share one `test_context`: each holds 50 Redis connections and about
/// 700 MB.
pub fn run<F: Future>(test: F) -> F::Output {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(|| tokio::runtime::Runtime::new().expect("test runtime"));
    RUNTIME.block_on(test)
}

/// A whole API context, for tests that go through handlers or dispatch.
pub async fn test_context(
    configure: impl FnOnce(&mut Config),
) -> Arc<APIContext> {
    static ROUTES: std::sync::Once = std::sync::Once::new();
    // SAFETY: every test sets the same value before its context exists, and
    // nothing else in this binary writes the environment. The address refuses
    // connections; an offer goes out without an ETA then.
    ROUTES.call_once(|| unsafe {
        std::env::set_var("ROUTES_API_URL", "http://127.0.0.1:9");
    });
    let (tx, _) = tokio::sync::mpsc::channel(10);
    let (r_tx, _) = tokio::sync::mpsc::channel(10);
    let (stats_tx, _) = tokio::sync::mpsc::channel(10);
    let mut config = test_config();
    configure(&mut config);
    APIContext::new(config, tx, r_tx, stats_tx).await.expect("test context")
}

/// A rider profile row, since redemptions FK onto `profile`. No customer row
/// and no device id, so this rider has no identity anchors.
pub async fn seed_rider(db: &Database) -> String {
    seed_rider_with_identity(db, None, None).await
}

/// A profile plus the `driver` row that hangs off it.
///
/// Needed wherever money reaches a driver's wallet: `driver_wallets.driver_id`
/// FKs `driver(id)`, not `profile(id)`, so a profile-only fixture cannot be
/// credited. Every real driver has both rows — that is how they log in — so
/// this closes a gap in the fixtures, not one in production.
pub async fn seed_driver(db: &Database) -> String {
    let id = seed_rider(db).await;
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO driver (id, password, email_hash, phone_hash)
            VALUES ($1, 'x', $2, $3)
            ON CONFLICT (id) DO NOTHING
            "#,
            vec![
                id.clone().into(),
                format!("driver-email-{id}").into(),
                format!("driver-phone-{id}").into(),
            ],
        ))
        .await
        .expect("seed driver");
    id
}

/// An active Standby area of 3 km around a point.
pub async fn seed_standby_area(db: &Database, lat: f64, lon: f64) -> String {
    let area = AreaInput {
        name: format!("Area {}", ulid_string()),
        lat,
        lon,
        radius_m: 3_000,
        active: true,
    };
    match standby::save_area(db, None, &area).await.expect("save area") {
        SaveArea::Saved(id) => id,
        other => panic!("{other:?}"),
    }
}

/// A driver who can be alerted at any hour for `area_id`.
pub async fn seed_standby_driver(
    db: &Database,
    area_id: &str,
    category: &str,
) -> String {
    let id = seed_driver(db).await;
    for sql in [
        "UPDATE driver SET activated = TRUE WHERE id = $1",
        "UPDATE profile SET device_token = 'token-' || id, \
             push_permission = TRUE WHERE id = $1",
        "INSERT INTO driver_standby (driver_id, enabled, enabled_at) \
         VALUES ($1, TRUE, NOW())",
        "INSERT INTO driver_standby_slots \
         VALUES ($1, 127, 0, 1440)",
    ] {
        exec(db, sql, vec![id.as_str().into()]).await;
    }
    exec(
        db,
        "INSERT INTO driver_standby_areas (driver_id, area_id) \
         VALUES ($1, $2)",
        vec![id.as_str().into(), area_id.into()],
    )
    .await;
    seed_vehicle(db, &id, category).await;
    exec(
        db,
        "INSERT INTO vehicle_category_mappings \
             (vehicle_id, category, driver_id, is_active) \
         SELECT id, $2::vehicle_category, driver_id, TRUE FROM vehicle \
         WHERE driver_id = $1",
        vec![id.as_str().into(), category.into()],
    )
    .await;
    id
}

pub async fn exec(db: &Database, sql: &str, values: Vec<sea_orm::Value>) {
    db.conn()
        .execute(sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect(sql);
}

/// Insert one version of a typed driver document, exactly the way the upload
/// handler does (`queries::docs::save_driver_documents`).
///
/// `is_active` is set explicitly because the SQL default is FALSE and the
/// `auto_version_before_insert` trigger only *clears* the flag on older rows —
/// it never sets it. A fixture that omitted it would produce a row no read path
/// can see, which looks like a logic bug rather than a fixture bug.
///
/// `doc_type` is the DB enum token (e.g. `"DRIVING_LICENSE"`), not the Rust
/// variant name the save route parses. Returns the new row id; `version` is
/// assigned by the trigger, so callers must read it back rather than assume.
pub async fn seed_driver_document(
    db: &Database,
    driver_id: &str,
    doc_type: &str,
) -> i64 {
    let file_id = format!("file-{}", ulid_string());
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO driver_documents
                (driver_id, document_type, file_id, nonce, encrypted_key,
                 metadata, is_active)
            VALUES ($1, $2::driver_document_type, $3, '\x00'::bytea,
                    '\x00'::bytea, '{"expiry":"2030-01-01"}'::jsonb, TRUE)
            RETURNING id
            "#,
            vec![driver_id.into(), doc_type.into(), file_id.into()],
        ))
        .await
        .expect("seed driver document")
        .expect("insert returned no row");
    row.try_get::<i64>("", "id").expect("read document id")
}

/// A vehicle row, which is what `driver_vehicle_class` reads to decide whether
/// the PSV badge / inspection sticker apply. Without one the class defaults to
/// `Car`, the strictest document set.
pub async fn seed_vehicle(db: &Database, driver_id: &str, vehicle_type: &str) {
    let id = ulid_string();
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO vehicle
                (id, driver_id, vehicle_type, make, model, y_manufacturing,
                 plate_number, capacity, color)
            VALUES ($1, $2, $3, 'Toyota', 'Vitz', 2015, $4, 4, 'white')
            "#,
            vec![
                id.into(),
                driver_id.into(),
                vehicle_type.into(),
                // plate_number is varchar(20); a full ULID would overflow it.
                format!("P-{}", &driver_id[..8]).into(),
            ],
        ))
        .await
        .expect("seed vehicle");
}

/// Set a document's review state directly, bypassing the review handler.
///
/// Used to build a starting state for a test without asserting anything about
/// how it got there. Rejections must pass a `reason_code` or the V5 CHECK will
/// (correctly) refuse the row.
pub async fn set_document_review(
    db: &Database,
    doc_id: i64,
    status: &str,
    reason_code: Option<&str>,
) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver_documents
               SET review_status = $2::document_review_status,
                   reason_code   = $3::document_reject_reason,
                   reviewed_at   = NOW(),
                   reviewed_by   = 'test-admin'
             WHERE id = $1
            "#,
            vec![doc_id.into(), status.into(), reason_code.into()],
        ))
        .await
        .expect("set document review");
}

/// Rewrite a document's expiry, which `seed_driver_document` fixes at
/// 2030-01-01.
///
/// The resubmission lock is decided against this date, so a test about the
/// renewal window has to be able to place it relative to today rather than
/// pick a literal and go stale.
pub async fn set_document_expiry(db: &Database, doc_id: i64, expiry: &str) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver_documents
               SET metadata = jsonb_build_object('expiry', $2::text)
             WHERE id = $1
            "#,
            vec![doc_id.into(), expiry.into()],
        ))
        .await
        .expect("set document expiry");
}

/// A rider with the identity anchors the first-ride abuse controls key on:
/// `customer.phone_hash` and `profile.client_device_id`. Pass the same values
/// for two riders to model one person with two accounts.
pub async fn seed_rider_with_identity(
    db: &Database,
    phone_hash: Option<&str>,
    device_id: Option<&str>,
) -> String {
    let id = ulid_string();
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO profile (id, nonce, encrypted_key, contact_data,
                                 first_name, last_name, gender,
                                 client_device_id)
            VALUES ($1, '\x00', '\x00', '\x00', 'Test', 'Rider',
                    'unspecified', $2)
            "#,
            vec![id.clone().into(), device_id.into()],
        ))
        .await
        .expect("seed rider profile");

    // The customer row carries phone_hash; only created when one is supplied,
    // so seed_rider() models a rider the anchors cannot identify.
    if let Some(phone_hash) = phone_hash {
        db.conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"
                INSERT INTO customer (id, password, email_hash, phone_hash)
                VALUES ($1, 'x', $2, $3)
                "#,
                vec![
                    id.clone().into(),
                    format!("email-{id}").into(),
                    phone_hash.into(),
                ],
            ))
            .await
            .expect("seed customer");
    }

    id
}

/// Options for a test campaign. Defaults are permissive so each test only
/// states the rule it is actually exercising.
pub struct PromotionSpec {
    pub discount_type: PromotionDiscountType,
    pub value: i64,
    pub max_discount: Option<i64>,
    pub min_fare: i64,
    pub ride_types: Vec<String>,
    pub max_total_redemptions: Option<i32>,
    pub max_per_rider: i32,
    pub first_ride_only: bool,
    pub budget_cap: Option<i64>,
    pub status: PromotionStatus,
    pub channel: PromotionChannel,
    pub auto_apply: bool,
    /// When the campaign stops being valid. `None` = 30 days out.
    ///
    /// Two offers worth the same amount are ranked by this, so a test about
    /// ties has to be able to set it exactly — "30 days from now" evaluated
    /// twice differs by microseconds, which would settle the tie by accident.
    pub valid_until: Option<chrono::DateTime<chrono::FixedOffset>>,
    /// When the campaign was created. `None` = now. The tie-break below
    /// `valid_until` is newest-first.
    pub created_at: Option<chrono::DateTime<chrono::FixedOffset>>,
}

impl Default for PromotionSpec {
    fn default() -> Self {
        Self {
            discount_type: PromotionDiscountType::FixedAmount,
            value: 50,
            max_discount: None,
            min_fare: 0,
            ride_types: vec![],
            max_total_redemptions: None,
            max_per_rider: 1,
            first_ride_only: false,
            budget_cap: None,
            status: PromotionStatus::Active,
            channel: PromotionChannel::SitwegoApp,
            auto_apply: false,
            valid_until: None,
            created_at: None,
        }
    }
}

/// Inserts a campaign and returns its id. The code is derived from the id so
/// concurrent test runs never collide on the unique index.
pub async fn seed_promotion(db: &Database, spec: PromotionSpec) -> String {
    use sea_orm::EntityTrait;

    let id = ulid_string();
    let now = chrono::Utc::now().fixed_offset();
    let model = promotions::ActiveModel {
        id: ActiveValue::Set(id.clone()),
        // The ULID's trailing 16 characters are its random component; the
        // leading 10 are a millisecond timestamp and collide freely between
        // tests that start in the same millisecond.
        code: ActiveValue::Set(format!("SWG-{}", id[10..].to_uppercase())),
        name: ActiveValue::Set("integration test campaign".to_string()),
        description: ActiveValue::Set(None),
        discount_type: ActiveValue::Set(spec.discount_type),
        value: ActiveValue::Set(spec.value),
        max_discount: ActiveValue::Set(spec.max_discount),
        min_fare: ActiveValue::Set(spec.min_fare),
        ride_types: ActiveValue::Set(spec.ride_types),
        valid_from: ActiveValue::Set(now - chrono::Duration::days(1)),
        valid_until: ActiveValue::Set(
            spec.valid_until.unwrap_or(now + chrono::Duration::days(30)),
        ),
        max_total_redemptions: ActiveValue::Set(spec.max_total_redemptions),
        max_per_rider: ActiveValue::Set(spec.max_per_rider),
        first_ride_only: ActiveValue::Set(spec.first_ride_only),
        budget_cap: ActiveValue::Set(spec.budget_cap),
        budget_spent: ActiveValue::Set(0),
        redemption_count: ActiveValue::Set(0),
        status: ActiveValue::Set(spec.status),
        auto_apply: ActiveValue::Set(spec.auto_apply),
        stackable: ActiveValue::Set(false),
        channel: ActiveValue::Set(spec.channel),
        created_by: ActiveValue::Set("test-admin".to_string()),
        created_at: ActiveValue::Set(spec.created_at.unwrap_or(now)),
        updated_at: ActiveValue::Set(now),
    };

    promotions::Entity::insert(model)
        .exec(db.conn())
        .await
        .expect("seed promotion");
    id
}

/// Creates the `location` + `ride_requests` rows a ride needs, returning the
/// shared booking id. `ride.id` FKs `ride_requests.id`, so a ride cannot exist
/// without this chain.
pub async fn seed_ride_request(
    db: &Database,
    rider_id: &str,
    driver_id: &str,
    fare: i64,
    status: &str,
) -> String {
    let ride_id = ulid_string();
    let from_id = ulid_string();
    let to_id = ulid_string();

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO location (id, lat, lon)
            VALUES ($1, -1.286389, 36.817223), ($2, -1.300000, 36.800000)
            "#,
            vec![from_id.clone().into(), to_id.clone().into()],
        ))
        .await
        .expect("seed locations");

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO ride_requests
                (id, driver_id, customer_id, fare, from_location_id,
                 to_location_id, created_at, updated_at, request_status)
            VALUES ($1, $2, $3, $4, $5, $6, NOW(), NOW(), $7::ride_request_status)
            "#,
            vec![
                ride_id.clone().into(),
                driver_id.into(),
                rider_id.into(),
                fare.into(),
                from_id.into(),
                to_id.into(),
                status.into(),
            ],
        ))
        .await
        .expect("seed ride request");

    ride_id
}

/// Promotes a seeded ride request into a `ride` row (what `start_ride` does),
/// so completion-path and ride-history tests have something to read.
pub async fn seed_ride(
    db: &Database,
    ride_id: &str,
    rider_id: &str,
    driver_id: &str,
    fare: i64,
    status: &str,
) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO ride
                (id, customer_id, status, driver_id, otp, tracking_url, fare,
                 trip_start_time, created_at, updated_at, traveled_distance,
                 safety_alert_triggered)
            VALUES ($1, $2, $3, $4, '1234', '', $5, NOW(), NOW(), NOW(), 0, false)
            "#,
            vec![
                ride_id.into(),
                rider_id.into(),
                status.into(),
                driver_id.into(),
                fare.into(),
            ],
        ))
        .await
        .expect("seed ride");
}

/// Records the `ride_fare` snapshot that `create_ride` writes at trip start:
/// the base estimate plus every surcharge, with `total` their sum.
///
/// This is the row that carries a waiting charge. `ride.fare` never does —
/// `start_ride` copies the bare estimate into it — so a test that only seeds a
/// ride row is testing a ride on which no surcharge exists.
pub async fn seed_ride_fare(
    db: &Database,
    ride_id: &str,
    base: i64,
    surcharges: &[(&str, i64)],
) {
    let mut components = serde_json::json!({ "estimated_fare": base });
    let mut total = base;
    for (key, amount) in surcharges {
        components[*key] = serde_json::json!(amount);
        total += *amount;
    }

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO ride_fare
                (id, ride_id, components, total, status, recorded_at)
            VALUES ($1, $2, $3::jsonb, $4, 'estimated', NOW())
            "#,
            vec![
                ulid_string().into(),
                ride_id.into(),
                components.to_string().into(),
                total.into(),
            ],
        ))
        .await
        .expect("seed ride fare");
}

/// Backdates a reservation so the reaper considers it stale without the test
/// having to wait out the TTL.
pub async fn age_reservation(db: &Database, ride_id: &str, minutes: i64) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE promotion_redemptions
               SET reserved_at = NOW() - ($2 || ' minutes')::interval
             WHERE ride_id = $1
            "#,
            vec![ride_id.into(), minutes.to_string().into()],
        ))
        .await
        .expect("age reservation");
}

/// Reads a campaign's current counters.
pub async fn promotion(db: &Database, id: &str) -> promotions::Model {
    use sea_orm::EntityTrait;
    promotions::Entity::find_by_id(id)
        .one(db.conn())
        .await
        .expect("load promotion")
        .expect("promotion exists")
}

/// One version of an identity document. `with_back` controls whether a back
/// image was captured — the column is NOT NULL, so "no back" is the empty
/// string rather than NULL, and the read path has to tell those apart.
pub async fn seed_identity_document(
    db: &Database,
    driver_id: &str,
    subtype: &str,
    with_back: bool,
) -> i64 {
    seed_identity_document_with_number(
        db, driver_id, subtype, with_back, "12345678",
    )
    .await
}

/// As [`seed_identity_document`], but with the ID number spelled out.
///
/// The identity-uniqueness tests need to control the number itself — that is
/// the thing under test — while every other caller only needs *an* identity
/// document and should not have to care.
pub async fn seed_identity_document_with_number(
    db: &Database,
    driver_id: &str,
    subtype: &str,
    with_back: bool,
    id_number: &str,
) -> i64 {
    let front = format!("front-{}", ulid_string());
    let back = if with_back {
        format!("back-{}", ulid_string())
    } else {
        String::new()
    };
    let row = db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO driver_identity_documents
                (driver_id, id_number, document_subtype, file_id_front,
                 front_nonce, front_encrypted_key, back_nonce,
                 back_encrypted_key, file_id_back, is_active)
            VALUES ($1, $5, $2, $3, '\x00'::bytea, '\x00'::bytea,
                    '\x00'::bytea, '\x00'::bytea, $4, TRUE)
            RETURNING id
            "#,
            vec![
                driver_id.into(),
                subtype.into(),
                front.into(),
                back.into(),
                id_number.into(),
            ],
        ))
        .await
        .expect("seed identity document")
        .expect("insert returned no row");
    row.try_get::<i64>("", "id").expect("read identity id")
}

/// Set an identity document's review columns directly, bypassing the service
/// layer so a test can arrange a state without depending on the code under test.
pub async fn set_identity_review(
    db: &Database,
    doc_id: i64,
    status: &str,
    reason_code: Option<&str>,
) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver_identity_documents
               SET review_status = $2::document_review_status,
                   reason_code = $3::document_reject_reason,
                   reviewed_at = now()
             WHERE id = $1
            "#,
            vec![doc_id.into(), status.into(), reason_code.into()],
        ))
        .await
        .expect("set identity review");
}

/// Give a driver a profile photo in a chosen review state.
pub async fn set_driver_photo(
    db: &Database,
    driver_id: &str,
    status: &str,
    reason_code: Option<&str>,
) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver
               SET photo_id = $2,
                   photo_nonce = '\x00'::bytea,
                   photo_encrypted_key = '\x00'::bytea,
                   photo_review_status = $3::document_review_status,
                   photo_reason_code = $4::document_reject_reason,
                   photo_reviewed_at = now()
             WHERE id = $1
            "#,
            vec![
                driver_id.into(),
                format!("photo-{}", ulid_string()).into(),
                status.into(),
                reason_code.into(),
            ],
        ))
        .await
        .expect("set driver photo");
}
