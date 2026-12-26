-- Manual rollback for migrations/202612221200000_standby_accepted_categories.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612221200000;
--
-- Standby then alerts drivers for every category assigned to them again.

BEGIN;

ALTER TABLE driver_standby DROP COLUMN IF EXISTS accepted_categories;

COMMIT;
