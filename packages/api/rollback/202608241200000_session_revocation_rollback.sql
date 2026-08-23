-- Manual rollback for migrations/202608241200000_session_revocation.sql
--
-- Outside `migrations/` for the same reason as the others here: the runner only
-- ever calls `apply`, and mixing reversible with simple migrations makes
-- MigrationSource::resolve reject the directory.
--
--   DELETE FROM _sqlx_migrations WHERE version = 202608241200000;
--
-- THIS UN-REVOKES EVERY REVOKED SESSION. Dropping the column does not just
-- remove the feature, it silently makes every token that was cut off valid
-- again for the remainder of its 90 days — including any revoked because a
-- handset was stolen. If that is a concern, rotate JWT_SECRETE_KEY instead,
-- which invalidates everything for everyone.
--
-- Capture the list first if you may want to re-apply it:
--   \copy (SELECT id, tokens_valid_from FROM profile
--           WHERE tokens_valid_from IS NOT NULL) TO 'revoked.csv' CSV HEADER

BEGIN;

ALTER TABLE profile DROP COLUMN IF EXISTS tokens_valid_from;

COMMIT;
