-- Manual rollback for the Stage 0 identity-uniqueness migrations:
--   migrations/202608211200000_driver_identity_canonical.sql
--   migrations/202608211200001_driver_national_id_uniq.sql
--   migrations/202608211200002_driver_passport_no_uniq.sql
--
-- This file deliberately lives OUTSIDE `migrations/`. The runner
-- (packages/api/src/migrations.rs:43) only ever calls `apply` -- there is no
-- revert path -- and every migration in this repo is the irreversible "simple"
-- kind, so a paired `.down.sql` would make MigrationSource::resolve reject the
-- whole directory for mixing reversible and simple migrations.
--
-- Run by hand, then delete the rows so a later redeploy re-applies cleanly:
--
--   DELETE FROM _sqlx_migrations WHERE version IN
--     (202608211200000, 202608211200001, 202608211200002);
--
-- NOTHING IS LOST. `driver_identity_documents.id_number` -- the value the
-- driver actually submitted -- is never written by these migrations and is not
-- touched here. Everything dropped below is derived from it and is recomputed
-- by re-applying the migrations.
--
-- Rolling back turns the control OFF: after this runs, two drivers can again
-- hold the same national ID. That is the point of a rollback, but it is worth
-- saying out loud.
--
-- The index drops are CONCURRENTLY and so cannot run inside a transaction --
-- which is why this file has no BEGIN/COMMIT, unlike the other rollback here.
-- Run the statements one at a time.

DROP INDEX CONCURRENTLY IF EXISTS driver_national_id_canonical_uniq;

DROP INDEX CONCURRENTLY IF EXISTS driver_passport_no_canonical_uniq;

ALTER TABLE driver
    DROP COLUMN IF EXISTS national_id_canonical,
    DROP COLUMN IF EXISTS passport_no_canonical;

ALTER TABLE driver_identity_documents
    DROP COLUMN IF EXISTS id_number_canonical;
