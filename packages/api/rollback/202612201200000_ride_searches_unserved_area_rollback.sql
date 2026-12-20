-- Manual rollback for migrations/202612201200000_ride_searches_unserved_area.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612201200000;
--
-- Roll the API back first: the build that came with this migration writes
-- these columns on every search. Loses the recorded areas.

BEGIN;

ALTER TABLE ride_searches
    DROP CONSTRAINT IF EXISTS ride_searches_unserved_area_check,
    DROP COLUMN IF EXISTS unserved_lat,
    DROP COLUMN IF EXISTS unserved_lon;

COMMIT;
