//! Stage 0 of DEVICE_IDENTITY: one person, one approved driver account.
//!
//! Phone-number uniqueness cannot see the case that costs the most — the same
//! person returning with a new SIM, a new handset and a new email address. The
//! national ID number can, and it is the only document number this schema
//! actually stores.
//!
//! The rule is enforced by two partial unique indexes on `driver`
//! (`driver_national_id_canonical_uniq`, `driver_passport_no_canonical_uniq`)
//! and by nothing else. There is deliberately no "is this number taken?" check
//! in front of the write:
//!
//!   * It would not be authoritative anyway. Two admins approving two accounts
//!     in the same second is exactly when the rule matters, and that is exactly
//!     when a read-then-write races.
//!   * `review_document` runs at SERIALIZABLE. A SELECT over the canonical
//!     column takes a predicate lock on an index that, on a table this size,
//!     lives in a single page — so every concurrent approval of an *unrelated*
//!     driver became a `40001 could not serialize access`. Since
//!     `Database::retry_on_serialization_error` never actually retries, that
//!     surfaced to the admin as a 500. The pre-check bought a nicer error
//!     message and cost correctness under concurrency.
//!
//! The canonical form is computed by Postgres, as a generated column on
//! `driver_identity_documents` (migration
//! `202608211200000_driver_identity_canonical.sql`). Nothing here normalises
//! anything: a second implementation in Rust would drift from the one the
//! indexes are built on, and a drifted normaliser is an index that silently
//! stops matching.

use db_store::Database;
use sea_orm::{
    ConnectionTrait, DbBackend, FromQueryResult, SqlErr, Statement, Value,
};
use utils::Result;

/// Approving this document would hand a second driver an ID number another
/// driver already holds.
///
/// Carried out of the transaction inside `utils::Error::Internal` and recovered
/// with `downcast_ref`. Deliberately carries only the document id: the
/// canonical number is personal data and has no business travelling in an error
/// value that something may later log.
#[derive(Debug, thiserror::Error)]
#[error("identity document {doc_id} carries a number another driver holds")]
pub struct IdentityCollision {
    pub doc_id: i64,
}

/// Claims the identity number on the driver row, or fails with
/// [`IdentityCollision`] if another driver already holds it.
///
/// Call inside the approving transaction. A collision then rolls the approval
/// back and leaves the document `PENDING`, which is the outcome we want:
/// the document stays in the review queue for a human, and nothing about the
/// driver's account changes. Claiming afterwards, in its own transaction, would
/// let an approval stand with no number claimed — and an index nothing writes
/// to guards nothing.
///
/// One statement, on purpose. Every additional read inside a SERIALIZABLE
/// transaction is another predicate lock and another way for two unrelated
/// approvals to abort each other.
///
/// Re-approving the same number for the same driver is a no-op: the row already
/// holds that value, and the key is on the driver rather than on document
/// versions. That is what lets a driver replace a damaged ID card — same
/// number, new version — without colliding with their own earlier approval.
pub(crate) async fn claim_identity_key<C: ConnectionTrait>(
    conn: &C,
    doc_id: i64,
) -> Result<()> {
    conn.execute(Statement::from_sql_and_values(
        DbBackend::Postgres,
        // The CASE arms write the column that does not apply back to itself, so
        // approving a passport cannot blank a national ID. A document whose
        // number normalises to NULL (blank, punctuation only) matches nothing
        // and updates no row -- it is not a key, and the partial indexes
        // exclude it for the same reason.
        r#"
        UPDATE driver d
           SET national_id_canonical = CASE
                   WHEN i.document_subtype = 'national_id'
                   THEN i.id_number_canonical
                   ELSE d.national_id_canonical
               END,
               passport_no_canonical = CASE
                   WHEN i.document_subtype = 'passport'
                   THEN i.id_number_canonical
                   ELSE d.passport_no_canonical
               END
          FROM driver_identity_documents i
         WHERE i.id = $1
           AND d.id = i.driver_id
           AND i.id_number_canonical IS NOT NULL
        "#,
        vec![Value::BigInt(Some(doc_id))],
    ))
    .await
    .map_err(|err| {
        // Matched on SQLSTATE via `sql_err`, never on the index name: the name
        // is a schema detail a later migration may change, the SQLSTATE is in
        // the standard.
        if matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) {
            utils::Error::Internal(anyhow::Error::new(IdentityCollision {
                doc_id,
            }))
        } else {
            utils::Error::Database(err)
        }
    })?;

    Ok(())
}

/// The two accounts involved in a collision, for the operator log.
#[derive(Debug, FromQueryResult)]
pub(crate) struct CollisionDetails {
    /// The driver whose approval was refused.
    pub claimant_id: String,
    /// `national_id` or `passport`.
    pub subtype: String,
    /// The driver already holding the number, if still resolvable.
    pub holder_id: Option<String>,
}

/// Names both accounts behind a collision.
///
/// Runs AFTER the approving transaction has rolled back, on a plain connection,
/// because the aborted transaction can no longer be read from — and because
/// doing it here keeps the read out of the SERIALIZABLE path, where it was
/// causing unrelated approvals to abort.
///
/// Best-effort: resolving a collision is a manual job either way, and failing
/// to name the other account must not turn a 409 into a 500.
pub(crate) async fn collision_details(
    db: &Database,
    doc_id: i64,
) -> Option<CollisionDetails> {
    CollisionDetails::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        SELECT i.driver_id AS claimant_id,
               i.document_subtype AS subtype,
               d.id AS holder_id
          FROM driver_identity_documents i
          LEFT JOIN driver d
            ON (i.document_subtype = 'national_id'
                AND d.national_id_canonical = i.id_number_canonical)
             OR (i.document_subtype = 'passport'
                AND d.passport_no_canonical = i.id_number_canonical)
         WHERE i.id = $1
         LIMIT 1
        "#,
        vec![Value::BigInt(Some(doc_id))],
    ))
    .one(db.conn())
    .await
    .ok()
    .flatten()
}
