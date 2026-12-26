-- Manual rollback for migrations/202612251200000_standby_area_shapes.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202612251200000;
--
-- Areas loaded as shapes then fall back to their circle (lat, lon, radius_m),
-- which only roughly matches the ward or zone. Deactivate them first if that
-- would alert drivers for pickups outside the real boundary.

BEGIN;

DROP INDEX IF EXISTS standby_areas_shape_idx;
ALTER TABLE standby_areas DROP COLUMN IF EXISTS shape;

COMMIT;
