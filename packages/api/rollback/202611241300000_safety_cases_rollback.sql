-- Manual rollback for migrations/202611241300000_safety_cases.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202611241300000;
--
-- DESTROYS every driver safety case. To roll the feature back, turn the driver
-- switches off in the dashboard instead; older builds ignore these tables.

BEGIN;

ALTER TABLE safety_config
    DROP CONSTRAINT IF EXISTS safety_config_driver_limits_ck,
    DROP COLUMN IF EXISTS case_retention_days,
    DROP COLUMN IF EXISTS location_retention_days,
    DROP COLUMN IF EXISTS numbers_verified_by,
    DROP COLUMN IF EXISTS numbers_verified_at,
    DROP COLUMN IF EXISTS emergency_numbers,
    DROP COLUMN IF EXISTS standard_ack_after_s,
    DROP COLUMN IF EXISTS high_ack_after_s,
    DROP COLUMN IF EXISTS delayed_sos_page_max_s,
    DROP COLUMN IF EXISTS page_out_of_hours,
    DROP COLUMN IF EXISTS staffed_hours,
    DROP COLUMN IF EXISTS response_owner,
    DROP COLUMN IF EXISTS driver_reports_enabled,
    DROP COLUMN IF EXISTS driver_sos_enabled;
DROP TABLE IF EXISTS safety_case_locations;
DROP TABLE IF EXISTS safety_case_statements;
DROP TABLE IF EXISTS safety_case_events;
DROP TABLE IF EXISTS safety_submissions;
DROP TABLE IF EXISTS safety_cases;

COMMIT;
