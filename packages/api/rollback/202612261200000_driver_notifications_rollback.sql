-- Manual rollback for migrations/202612261200000_driver_notifications.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612261200000;
--
-- Pending activation and document-rejection notices are lost: drivers are not
-- told about decisions made before the rollback.

BEGIN;

DROP TABLE IF EXISTS driver_notifications;

COMMIT;
