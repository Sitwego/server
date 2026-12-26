-- Manual rollback for migrations/202612211200000_standby_live_alerts.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612211200000;
--
-- To stop alerts, pause them or set DRIVER_STANDBY_ALERTS=off instead. This
-- deletes what became of each alert. Drivers' choices are not touched.

BEGIN;

DROP TABLE IF EXISTS standby_control;
ALTER TABLE standby_checks DROP COLUMN IF EXISTS after_declines;
ALTER TABLE standby_alerts
    DROP COLUMN IF EXISTS sent_at,
    DROP COLUMN IF EXISTS expires_at,
    DROP COLUMN IF EXISTS result,
    DROP COLUMN IF EXISTS detail,
    DROP COLUMN IF EXISTS opened_at,
    DROP COLUMN IF EXISTS offered_at;

COMMIT;
