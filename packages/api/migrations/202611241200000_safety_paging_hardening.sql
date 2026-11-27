-- Safety paging hardening: nobody may be left waiting in silence.
--
-- Additive only: every new column has a default, so a build from before this
-- migration keeps working against it.
--
--  * `repage_every_s`: an unacknowledged incident is paged again this often,
--    every due tier, until a person acknowledges it.
--  * `stall_reminder_after_s`: an acknowledged incident on which no agent has
--    done anything for this long is brought back to on-call.
--  * Test pages record whether a person ANSWERED. Going live needs a recent
--    one per tier (see `safety::readiness`).
--  * A location sample without a device time is stored at the time it was
--    received. `sampled_at_known` says which: an agent must never read an old
--    fix as a current one.
--
-- BEFORE DEPLOYING: resolve incidents left open or acknowledged, or on-call
-- will be paged about them:
--   SELECT id, status, opened_at FROM safety_incidents
--   WHERE status NOT IN ('watching', 'resolved') AND NOT is_drill;

ALTER TABLE safety_config
    ADD COLUMN repage_every_s         INT NOT NULL DEFAULT 300,
    ADD COLUMN stall_reminder_after_s INT NOT NULL DEFAULT 600,
    -- The page lock lasts 60 s, so anything shorter could not be honoured.
    ADD CONSTRAINT safety_config_repage_ck CHECK (repage_every_s >= 60),
    ADD CONSTRAINT safety_config_stall_ck CHECK (stall_reminder_after_s >= 60);

ALTER TABLE safety_oncall
    ADD COLUMN last_test_sent_at TIMESTAMPTZ,
    -- The Twilio call whose outcome is still being checked.
    ADD COLUMN last_test_call_id VARCHAR(64),
    ADD COLUMN last_test_ok_at   TIMESTAMPTZ,
    ADD COLUMN last_test_result  VARCHAR(64);

ALTER TABLE safety_incident_locations
    ADD COLUMN sampled_at_known BOOLEAN NOT NULL DEFAULT FALSE;

-- The sweep that asks whether recent page calls were answered.
CREATE INDEX safety_incident_events_paged_idx
    ON safety_incident_events (created_at)
    WHERE kind = 'paged';
