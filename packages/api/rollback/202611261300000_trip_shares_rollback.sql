-- Manual rollback for migrations/202611261300000_trip_shares.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202611261300000;
--
-- Ends every share link at once. To stop sharing without this, set
-- TRIP_SHARE_ENABLED=false instead; older builds ignore the table.

BEGIN;
DROP TABLE IF EXISTS trip_shares;
COMMIT;
