-- Manual rollback for migrations/202611201200000_ride_funnel.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202611201200000;
--
-- Loses every recorded search and booking attempt; nothing else reads them.
-- Export first if the history matters:
--
--   \copy ride_searches TO 'ride_searches.csv' CSV HEADER
--   \copy ride_booking_attempts TO 'ride_booking_attempts.csv' CSV HEADER

BEGIN;

DROP TABLE IF EXISTS ride_booking_attempts;
DROP TABLE IF EXISTS ride_searches;
DROP TABLE IF EXISTS ride_funnel_tracking_meta;

COMMIT;
