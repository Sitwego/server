-- Stage 3 of DEVICE_IDENTITY: enforcement, and the number that tells you
-- whether the rule is too tight.
--
-- Stage 1 recorded collisions and did nothing about them. Stage 3 can refuse
-- the activation instead — which makes the question "how long does a driver who
-- was wrongly caught stay stuck?" the one that matters. A rule nobody can get
-- out of is worse than no rule, and without this column there is no way to
-- measure it.
--
-- `resolved_at` is stamped when a driver with an open collision is
-- SUCCESSFULLY activated — by an admin looking at the two accounts and deciding
-- this one is genuine. So time-to-resolution falls out of the existing workflow
-- rather than needing a new one:
--
--   SELECT count(*)                                   AS resolved,
--          avg(resolved_at - detected_at)             AS mean_time_to_resolve,
--          max(resolved_at - detected_at)             AS worst
--     FROM device_collisions
--    WHERE resolved_at IS NOT NULL;
--
--   -- and the ones still stuck:
--   SELECT count(*), min(detected_at)
--     FROM device_collisions WHERE resolved_at IS NULL;
--
-- A row that is never resolved is a driver who never came back, which is the
-- expensive kind of false positive and the reason to watch the second query.

ALTER TABLE device_collisions
    ADD COLUMN resolved_at TIMESTAMPTZ;

-- The open-collisions read is "which are still unresolved", so that is the
-- shape the index takes.
CREATE INDEX idx_device_collisions_unresolved
    ON device_collisions (detected_at DESC)
 WHERE resolved_at IS NULL;
