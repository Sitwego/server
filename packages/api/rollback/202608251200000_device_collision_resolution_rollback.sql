-- Manual rollback for migrations/202608251200000_device_collision_resolution.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202608251200000;
--
-- Loses the resolution timestamps, and with them the only measure of how long
-- wrongly-caught drivers stayed blocked. The collisions themselves survive.
-- Capture it first if enforcement was ever on:
--
--   \copy (SELECT id, detected_at, resolved_at FROM device_collisions
--           WHERE resolved_at IS NOT NULL) TO 'resolutions.csv' CSV HEADER

BEGIN;

DROP INDEX IF EXISTS idx_device_collisions_unresolved;

ALTER TABLE device_collisions DROP COLUMN IF EXISTS resolved_at;

COMMIT;
