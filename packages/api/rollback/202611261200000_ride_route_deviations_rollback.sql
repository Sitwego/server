-- Manual rollback for migrations/202611261200000_ride_route_deviations.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202611261200000;
--
-- DESTROYS every recorded route deviation. To stop detection without losing
-- them, set ROUTE_DEVIATION_ENABLED=false instead; older builds ignore the table.

BEGIN;
DROP TABLE IF EXISTS ride_route_deviations;
COMMIT;
