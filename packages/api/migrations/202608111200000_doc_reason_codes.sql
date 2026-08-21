-- Structured rejection reasons for driver documents.
--
-- `reject_reason` has been free text since 202606041200000_doc_review_status.sql.
-- Free text cannot be localized (the driver app ships Swahili next) and cannot be
-- counted, so admins get a code and an optional note instead. The old column is
-- KEPT and still written, so every existing reader keeps working untouched.
--
-- Two other things ride along, both required by the versioning work:
--   * the reason requirement moves from handler code into a CHECK, so no row can
--     ever hold REJECTED with no reason regardless of which caller wrote it;
--   * a partial index on approved rows, because activation now resolves a
--     document by its newest APPROVED version rather than by `is_active` — a
--     pending replacement must stop de-activating a working driver.
--
-- Order matters: columns, then backfill, then CHECK. Adding the constraint
-- first would fail against production rows that are already REJECTED.

CREATE TYPE document_reject_reason AS ENUM (
  'IMAGE_UNREADABLE',
  'PARTIAL_DOCUMENT',
  'WRONG_DOCUMENT_TYPE',
  'EXPIRED_DOCUMENT',
  'NAME_MISMATCH',
  'OTHER'
);

-- ---------------------------------------------------------------- columns ----

ALTER TABLE driver_documents
    ADD COLUMN reason_code document_reject_reason,
    ADD COLUMN reason_note TEXT;

ALTER TABLE driver_identity_documents
    ADD COLUMN reason_code document_reject_reason,
    ADD COLUMN reason_note TEXT;

-- The profile photo lives on `driver` (one per driver), not in a documents
-- table, so it carries its own parallel set of review columns.
ALTER TABLE driver
    ADD COLUMN photo_reason_code document_reject_reason,
    ADD COLUMN photo_reason_note TEXT;

-- --------------------------------------------------------------- backfill ----
-- Existing rejections become OTHER and keep their wording verbatim in the note,
-- so no admin's explanation is lost and the driver still sees what they wrote.

UPDATE driver_documents
   SET reason_code = 'OTHER',
       reason_note = reject_reason
 WHERE review_status = 'REJECTED'
   AND reason_code IS NULL;

UPDATE driver_identity_documents
   SET reason_code = 'OTHER',
       reason_note = reject_reason
 WHERE review_status = 'REJECTED'
   AND reason_code IS NULL;

UPDATE driver
   SET photo_reason_code = 'OTHER',
       photo_reason_note = photo_reject_reason
 WHERE photo_review_status = 'REJECTED'
   AND photo_reason_code IS NULL;

-- ------------------------------------------------------------- constraints ---
-- V5: a rejection without a reason is unrepresentable, enforced here rather
-- than in the handler so it holds for every writer including manual SQL.

ALTER TABLE driver_documents
    ADD CONSTRAINT driver_documents_reject_requires_reason
    CHECK (review_status <> 'REJECTED' OR reason_code IS NOT NULL);

ALTER TABLE driver_identity_documents
    ADD CONSTRAINT driver_identity_documents_reject_requires_reason
    CHECK (review_status <> 'REJECTED' OR reason_code IS NOT NULL);

ALTER TABLE driver
    ADD CONSTRAINT driver_photo_reject_requires_reason
    CHECK (photo_review_status <> 'REJECTED' OR photo_reason_code IS NOT NULL);

-- ------------------------------------------------------------------ index ----
-- V3: "the approved version of record" is the highest-versioned APPROVED row,
-- which is what activation and the driver-facing status now read. Not
-- CONCURRENTLY — the migration runner wraps each file in a transaction.

CREATE INDEX idx_driver_documents_approved
    ON driver_documents (driver_id, document_type, version DESC)
    WHERE review_status = 'APPROVED';

CREATE INDEX idx_driver_identity_documents_approved
    ON driver_identity_documents (driver_id, document_subtype, version DESC)
    WHERE review_status = 'APPROVED';
