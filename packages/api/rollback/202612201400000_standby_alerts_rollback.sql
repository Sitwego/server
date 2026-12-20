-- Manual rollback for migrations/202612201400000_standby_alerts.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612201400000;
--
-- To stop the checks, set DRIVER_STANDBY_ALERTS=off instead. This deletes
-- their history. Drivers' Standby choices are not touched.

BEGIN;

DROP TABLE IF EXISTS standby_alerts;
DROP TABLE IF EXISTS standby_checks;

COMMIT;
