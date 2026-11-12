-- Counters behind the driver's acceptance rate (AR) and cancellation rate (CR).
--
-- The existing columns cannot carry these: total_rides_assigned is no longer
-- written by anything, and rides_cancelled counts offers the driver let time
-- out as well as rides they cancelled. All three start at zero together, so
-- both rates always describe the same period: from this migration onwards.
--
--   AR = offers_accepted / offers_received
--   CR = accepted_rides_cancelled / offers_accepted
ALTER TABLE driver_stats
    ADD COLUMN offers_received INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN offers_accepted INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN accepted_rides_cancelled INTEGER NOT NULL DEFAULT 0;
