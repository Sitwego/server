-- Standby alerts (`crate::standby::alerts`): which drivers were, or in a dry
-- run would have been, told about a request nobody was online to take.
--
-- Deleted after 90 days by `jobs::standby_retention`. No rider, pickup or push
-- token is stored; `request_id` leads to the booking attempt while that exists.

-- One row each time a request that found no driver was looked at. The ones
-- that alerted nobody matter as much: they say why.
CREATE TABLE standby_checks (
    id                  BIGSERIAL PRIMARY KEY,
    request_id          VARCHAR(26) NOT NULL,
    -- 1 when the shortage began, 2 for the follow-up.
    batch               SMALLINT NOT NULL CHECK (batch IN (1, 2)),
    mode                TEXT NOT NULL CHECK (mode IN ('dry_run', 'live')),
    checked_at          TIMESTAMPTZ NOT NULL,
    -- How much longer the rider's search had to run.
    seconds_left        INTEGER NOT NULL,
    -- The requested categories, comma separated. Empty: any.
    vehicle_categories  TEXT NOT NULL,
    -- The nearest area holding the pickup. NULL: in none of them.
    area_id             VARCHAR(26) REFERENCES standby_areas(id),
    outcome             TEXT NOT NULL
                        CHECK (outcome IN ('alerted', 'nobody_eligible',
                                           'outside_areas', 'too_late',
                                           'repeat')),
    -- Drivers on Standby for the area, and how many of them could be alerted.
    on_standby          INTEGER NOT NULL DEFAULT 0,
    eligible            INTEGER NOT NULL DEFAULT 0,
    -- Why the others could not: {"reason": drivers}, one reason each.
    held_back           JSONB NOT NULL DEFAULT '{}'
);

CREATE INDEX standby_checks_request_idx ON standby_checks (request_id);
CREATE INDEX standby_checks_checked_at_idx ON standby_checks (checked_at);

CREATE TABLE standby_alerts (
    id          VARCHAR(26) PRIMARY KEY,
    check_id    BIGINT NOT NULL REFERENCES standby_checks(id) ON DELETE CASCADE,
    request_id  VARCHAR(26) NOT NULL,
    driver_id   VARCHAR(26) NOT NULL REFERENCES driver(id) ON DELETE CASCADE,
    area_id     VARCHAR(26) NOT NULL REFERENCES standby_areas(id),
    mode        TEXT NOT NULL CHECK (mode IN ('dry_run', 'live')),
    created_at  TIMESTAMPTZ NOT NULL,
    -- A driver hears about a request once, whatever is retried. A dry run
    -- never uses up a real alert, here or in the limits.
    UNIQUE (request_id, driver_id, mode)
);

-- A driver's cooldown and daily limit.
CREATE INDEX standby_alerts_driver_idx
    ON standby_alerts (driver_id, mode, created_at DESC);
CREATE INDEX standby_alerts_check_idx ON standby_alerts (check_id);
