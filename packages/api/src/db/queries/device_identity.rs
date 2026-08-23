//! Stage 1 of DEVICE_IDENTITY: record which handset a driver logs in from.
//!
//! LOG-ONLY, and that is a design constraint rather than an implementation
//! stage that will be tidied up later. Nothing in this module blocks a login,
//! refuses an approval, or changes anything a driver can see. It exists to
//! answer a question — does one-person-many-accounts abuse actually happen here,
//! and at what rate — that Stage 0's national-ID rule cannot answer, because
//! account sharing and document-borrowing ban evasion both use a genuine ID
//! belonging to a real, different person.
//!
//! Stage 2 reads what this collects and decides whether enforcement is worth
//! its false-positive cost. "Keep logging, build nothing" is an acceptable and
//! expected outcome.
//!
//! ## What is stored
//!
//! `HMAC-SHA256(pepper, "android:" || ssaid)` and nothing else. The raw
//! identifier never reaches a column or a log line — see
//! [`utils::hashing_algo::device_hash`] for why a keyed hash rather than a
//! plain one. Every function here takes the hash already computed, so the raw
//! identifier cannot reach the database layer even by accident.

use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement, Value};
use utils::gen_strings::ulid_string;

/// Records the handset a driver just logged in from.
///
/// Overwrites freely. Stage 1 keeps no history and creates no binding: a driver
/// who logs in on a new phone simply takes the new hash, with no review, no
/// support ticket and no effect on their ability to work. Anything else would
/// be enforcement, which is not this stage's job.
///
/// iOS is dropped in SQL rather than in Rust. `getAndroidId()` returns
/// something unrelated on iOS, and storing it would quietly pollute the dataset
/// with values that are not device identities at all. The check reads
/// `profile.client_device_type`, the same field the push path uses to pick a
/// platform.
///
/// Returns whether a hash was actually written, which is what the tests assert
/// on. Errors are the caller's to swallow: see the call site in
/// `api::captain::login_driver`.
pub async fn record_device_hash<C: ConnectionTrait>(
    conn: &C,
    driver_id: &str,
    device_hash: &[u8],
) -> utils::Result<bool> {
    let res = conn
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE driver d
               SET device_hash = $2,
                   device_seen_at = NOW()
              FROM profile p
             WHERE d.id = $1
               AND p.id = d.id
               AND COALESCE(LOWER(p.client_device_type), '') NOT LIKE '%ios%'
            "#,
            vec![
                Value::String(Some(Box::new(driver_id.to_string()))),
                Value::Bytes(Some(Box::new(device_hash.to_vec()))),
            ],
        ))
        .await?;

    Ok(res.rows_affected() == 1)
}

/// The other drivers already holding a device hash.
#[derive(Debug, FromQueryResult)]
struct SharingDriver {
    id: String,
}

/// One recorded collision, for logging and for the tests.
#[derive(Debug, Clone)]
pub struct DeviceCollision {
    pub driver_id: String,
    pub other_driver_ids: Vec<String>,
}

/// Looks for other activated drivers sharing this driver's handset and, if any
/// exist, appends exactly one `device_collisions` row.
///
/// Call AFTER the driver has been activated. It does not gate activation and
/// cannot: the caller approves the driver either way, and this returning `Err`
/// must never turn a completed activation into a failed request.
///
/// Returns `None` when there is nothing to record — no hash on this driver, or
/// nobody else sharing it — which is the overwhelmingly common case.
pub async fn record_activation_collision(
    db: &Database,
    driver_id: &str,
) -> utils::Result<Option<DeviceCollision>> {
    // One statement, because "who else has this hash" is only meaningful
    // relative to the hash this driver has right now. Reading the hash first
    // and querying for it second would let a login in between answer a
    // question about a handset this driver no longer uses.
    //
    // `activated` is the bar for "another approved driver": it is the flag this
    // very endpoint sets, and the one the referral programme already treats as
    // the KYC-approved event. The driver being activated is excluded by id --
    // activation happens before this runs, so they would otherwise match
    // themselves.
    let others =
        SharingDriver::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            SELECT other.id
              FROM driver me
              JOIN driver other
                ON other.device_hash = me.device_hash
               AND other.id <> me.id
             WHERE me.id = $1
               AND me.device_hash IS NOT NULL
               AND other.activated IS TRUE
             ORDER BY other.id
            "#,
            vec![Value::String(Some(Box::new(driver_id.to_string())))],
        ))
        .all(db.conn())
        .await?;

    if others.is_empty() {
        return Ok(None);
    }

    let other_ids: Vec<String> = others.into_iter().map(|d| d.id).collect();

    // Exactly one row per collision event, however many drivers share the
    // handset -- the array carries the plurality.
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            INSERT INTO device_collisions
                (id, device_hash, driver_id, other_driver_ids, context)
            SELECT $1, d.device_hash, d.id, $3, 'kyc_approval'
              FROM driver d
             WHERE d.id = $2
               AND d.device_hash IS NOT NULL
            "#,
            vec![
                Value::String(Some(Box::new(ulid_string()))),
                Value::String(Some(Box::new(driver_id.to_string()))),
                other_ids.clone().into(),
            ],
        ))
        .await?;

    Ok(Some(DeviceCollision {
        driver_id: driver_id.to_string(),
        other_driver_ids: other_ids,
    }))
}

/// What happens when a driver is activated from a handset another activated
/// driver already uses.
///
/// Runtime-switchable via `DEVICE_ENFORCEMENT_MODE`. It is an env var, so
/// flipping it needs a restart — not a deploy, which is the distinction that
/// matters when the rule turns out to be too tight at 2am.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnforcementMode {
    /// Detect nothing. The kill switch, for if the check itself misbehaves —
    /// it also stops the data collection Stage 2 depends on, so it is not the
    /// default.
    Off,
    /// Detect and record, activate anyway. Stage 1's behaviour exactly, and the
    /// default: deploying Stage 3 must not start blocking anyone on its own.
    #[default]
    Shadow,
    /// Detect, record, and refuse the activation. Requires a Stage 2 finding
    /// that says the abuse is real and worth the false positives.
    Enforce,
}

impl EnforcementMode {
    /// Parses the configured value, defaulting to [`Shadow`](Self::Shadow).
    ///
    /// An unrecognised value falls back to `Shadow` with a warning rather than
    /// to `Enforce`: a typo in an environment variable must never be the reason
    /// drivers start being refused.
    pub fn from_config(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Self::Off,
            "enforce" => Self::Enforce,
            "shadow" | "" => Self::Shadow,
            other => {
                tracing::warn!(
                    "DEVICE_ENFORCEMENT_MODE={other:?} is not one of \
                     off|shadow|enforce; falling back to shadow"
                );
                Self::Shadow
            }
        }
    }

    pub fn blocks(self) -> bool {
        matches!(self, Self::Enforce)
    }

    pub fn detects(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Marks this driver's open collisions resolved.
///
/// Called when an activation SUCCEEDS. An admin looked at both accounts and
/// decided this one is genuine, so the clock on that collision stops — which is
/// what makes time-to-resolution measurable without inventing a workflow for
/// it. Best-effort: a metric must not be able to fail an activation.
pub async fn resolve_open_collisions(
    db: &Database,
    driver_id: &str,
) -> utils::Result<u64> {
    let res = db
        .conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE device_collisions
               SET resolved_at = NOW()
             WHERE driver_id = $1
               AND resolved_at IS NULL
            "#,
            vec![Value::String(Some(Box::new(driver_id.to_string())))],
        ))
        .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod mode_tests {
    use super::EnforcementMode;

    #[test]
    fn the_default_does_not_block() {
        assert_eq!(EnforcementMode::default(), EnforcementMode::Shadow);
        assert!(!EnforcementMode::default().blocks());
        assert!(EnforcementMode::default().detects());
    }

    #[test]
    fn parses_the_three_modes() {
        assert_eq!(EnforcementMode::from_config("off"), EnforcementMode::Off);
        assert_eq!(
            EnforcementMode::from_config("shadow"),
            EnforcementMode::Shadow
        );
        assert_eq!(
            EnforcementMode::from_config("ENFORCE"),
            EnforcementMode::Enforce
        );
        assert_eq!(
            EnforcementMode::from_config("  enforce  "),
            EnforcementMode::Enforce
        );
    }

    /// A typo must not be the reason drivers start being refused.
    #[test]
    fn an_unknown_value_falls_back_to_shadow() {
        assert_eq!(
            EnforcementMode::from_config("enforcing"),
            EnforcementMode::Shadow
        );
        assert_eq!(EnforcementMode::from_config(""), EnforcementMode::Shadow);
    }

    /// Off stops detecting, which stops the Stage 2 dataset. Deliberate, and
    /// deliberately not the default.
    #[test]
    fn off_detects_nothing() {
        assert!(!EnforcementMode::Off.detects());
        assert!(!EnforcementMode::Off.blocks());
    }
}
