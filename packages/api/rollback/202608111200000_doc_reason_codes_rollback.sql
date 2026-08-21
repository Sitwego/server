-- Manual rollback for migrations/202608111200000_doc_reason_codes.sql
--
-- This file deliberately lives OUTSIDE `migrations/`. The runner
-- (packages/api/src/migrations.rs:43) only ever calls `apply` — there is no
-- revert path — and every migration in this repo is the irreversible "simple"
-- kind, so adding a paired `.down.sql` would make MigrationSource::resolve
-- reject the whole directory for mixing reversible and simple migrations.
--
-- Run by hand, inside a transaction, then delete the migration's row from
-- _sqlx_migrations so a later redeploy re-applies it cleanly:
--
--   DELETE FROM _sqlx_migrations WHERE version = 202608111200000;
--
-- Nothing is lost by rolling back: `reject_reason` / `photo_reject_reason` were
-- never stopped being written, so the free-text reason survives on every row.
-- Only the structured code and note are discarded.

BEGIN;

ALTER TABLE driver_documents
    DROP CONSTRAINT IF EXISTS driver_documents_reject_requires_reason;
ALTER TABLE driver_identity_documents
    DROP CONSTRAINT IF EXISTS driver_identity_documents_reject_requires_reason;
ALTER TABLE driver
    DROP CONSTRAINT IF EXISTS driver_photo_reject_requires_reason;

DROP INDEX IF EXISTS idx_driver_documents_approved;
DROP INDEX IF EXISTS idx_driver_identity_documents_approved;

-- Fold any note written after the migration back into the free-text column, so
-- a rollback does not silently drop reasons that only ever existed as a note.
UPDATE driver_documents
   SET reject_reason = COALESCE(reject_reason, reason_note)
 WHERE review_status = 'REJECTED';
UPDATE driver_identity_documents
   SET reject_reason = COALESCE(reject_reason, reason_note)
 WHERE review_status = 'REJECTED';
UPDATE driver
   SET photo_reject_reason = COALESCE(photo_reject_reason, photo_reason_note)
 WHERE photo_review_status = 'REJECTED';

ALTER TABLE driver_documents
    DROP COLUMN IF EXISTS reason_code,
    DROP COLUMN IF EXISTS reason_note;
ALTER TABLE driver_identity_documents
    DROP COLUMN IF EXISTS reason_code,
    DROP COLUMN IF EXISTS reason_note;
ALTER TABLE driver
    DROP COLUMN IF EXISTS photo_reason_code,
    DROP COLUMN IF EXISTS photo_reason_note;

DROP TYPE IF EXISTS document_reject_reason;

COMMIT;
