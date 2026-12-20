-- Manual rollback for migrations/202612201300000_driver_standby.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612201300000;
--
-- To stop the feature, set DRIVER_STANDBY_ENABLED=false instead: that keeps
-- every driver's choices. This deletes them. Roll the API back first, as the
-- build that came with this migration reads `profile.push_permission`.

BEGIN;

DROP TABLE IF EXISTS driver_standby_slots;
DROP TABLE IF EXISTS driver_standby_areas;
DROP TABLE IF EXISTS driver_standby;
DROP TABLE IF EXISTS standby_areas;
DROP INDEX IF EXISTS profile_device_token_idx;
ALTER TABLE profile DROP COLUMN IF EXISTS push_permission;

COMMIT;
