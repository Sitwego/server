-- Manual rollback for migrations/202611241200000_safety_paging_hardening.sql
--
--   DELETE FROM _sqlx_migrations WHERE version = 202611241200000;
--
-- Not needed to roll the binary back: older builds ignore these columns. Loses
-- test-page results and which location samples carried a device time.

BEGIN;

DROP INDEX IF EXISTS safety_incident_events_paged_idx;
ALTER TABLE safety_incident_locations DROP COLUMN IF EXISTS sampled_at_known;
ALTER TABLE safety_oncall
    DROP COLUMN IF EXISTS last_test_result,
    DROP COLUMN IF EXISTS last_test_ok_at,
    DROP COLUMN IF EXISTS last_test_call_id,
    DROP COLUMN IF EXISTS last_test_sent_at;
ALTER TABLE safety_config
    DROP CONSTRAINT IF EXISTS safety_config_stall_ck,
    DROP CONSTRAINT IF EXISTS safety_config_repage_ck,
    DROP COLUMN IF EXISTS stall_reminder_after_s,
    DROP COLUMN IF EXISTS repage_every_s;

COMMIT;
