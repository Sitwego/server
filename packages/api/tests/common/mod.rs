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

use std::sync::Arc;

use api::schemas::promotions::{
    self, PromotionChannel, PromotionDiscountType, PromotionStatus,
};
use db_store::{ConnectOptions, Database};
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

/// A rider profile row, since redemptions FK onto `profile`. No customer row
/// and no device id, so this rider has no identity anchors.
pub async fn seed_rider(db: &Database) -> String {
    seed_rider_with_identity(db, None, None).await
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
        code: ActiveValue::Set(format!("SWG-{}", &id[10..].to_uppercase())),
        name: ActiveValue::Set("integration test campaign".to_string()),
        description: ActiveValue::Set(None),
        discount_type: ActiveValue::Set(spec.discount_type),
        value: ActiveValue::Set(spec.value),
        max_discount: ActiveValue::Set(spec.max_discount),
        min_fare: ActiveValue::Set(spec.min_fare),
        ride_types: ActiveValue::Set(spec.ride_types),
        valid_from: ActiveValue::Set(now - chrono::Duration::days(1)),
        valid_until: ActiveValue::Set(now + chrono::Duration::days(30)),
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
        created_at: ActiveValue::Set(now),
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
