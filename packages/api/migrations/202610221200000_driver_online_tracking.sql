-- Driver online sessions and the activity intervals inside them.
--
-- A SESSION runs from the server accepting `go-online` to the server ending
-- it: `go-offline`, an admin eviction, a logout, or the reaper finding the
-- driver's pings gone for longer than the grace period. Within a session the
-- driver is in exactly one ACTIVITY at a time: AVAILABLE, TO_PICKUP,
-- WAITING_AT_PICKUP or ON_TRIP. Each change closes one interval and opens the
-- next in the same transaction (see `queries::online_tracking`), so the
-- intervals tile the session with no overlaps.
--
-- All timestamps are server time in UTC. Reports split them into
-- Africa/Nairobi days at read time; nothing is pre-aggregated, and an open
-- interval is measured up to "now" when read rather than updated every second.
--
-- Nothing here is backfilled. `driver_activity_tracking_meta.started_at` is
-- when reliable tracking began; reports mark earlier days as uncovered rather
-- than guessing them from ride history.
--
-- Kinds are TEXT + CHECK, as in `safety_incidents`.

CREATE TABLE driver_online_sessions (
    id                       VARCHAR(26) PRIMARY KEY,
    driver_id                VARCHAR(26) NOT NULL,
    started_at               TIMESTAMPTZ NOT NULL,
    started_reason           VARCHAR(16) NOT NULL,
    ended_at                 TIMESTAMPTZ,
    end_reason               VARCHAR(16),
    -- The end time was worked out after the fact (the last ping before the
    -- device disappeared), not observed as an event.
    end_inferred             BOOLEAN NOT NULL DEFAULT FALSE,
    -- Durable heartbeat watermark, advanced by the reaper from the driver's
    -- cached location. Survives Redis key loss and backend restarts.
    last_seen_at             TIMESTAMPTZ NOT NULL,
    -- The driver (or an admin) asked to go offline while a ride was open: the
    -- ride is still tracked, and the session ends when it does.
    offline_requested_at     TIMESTAMPTZ,
    offline_requested_reason VARCHAR(16),
    created_at               TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    CONSTRAINT driver_online_sessions_started_reason_ck CHECK (started_reason IN (
        'go_online', 'ride_event', 'reconciled'
    )),
    CONSTRAINT driver_online_sessions_end_reason_ck CHECK (end_reason IS NULL OR end_reason IN (
        'driver_offline', 'stale_heartbeat', 'admin_evicted', 'logout'
    )),
    CONSTRAINT driver_online_sessions_offline_reason_ck CHECK (
        offline_requested_reason IS NULL OR offline_requested_reason IN (
            'driver_offline', 'admin_evicted', 'logout'
        )
    ),
    CONSTRAINT driver_online_sessions_ended_ck
        CHECK ((ended_at IS NULL) = (end_reason IS NULL)),
    CONSTRAINT driver_online_sessions_order_ck
        CHECK (ended_at IS NULL OR ended_at >= started_at)
);

-- At most one open session per driver.
CREATE UNIQUE INDEX driver_online_sessions_open_uq
    ON driver_online_sessions (driver_id)
    WHERE ended_at IS NULL;

CREATE INDEX driver_online_sessions_driver_started_idx
    ON driver_online_sessions (driver_id, started_at);

-- Report scans by period across drivers (the admin list).
CREATE INDEX driver_online_sessions_started_idx
    ON driver_online_sessions (started_at);

CREATE TABLE driver_activity_intervals (
    id              BIGSERIAL PRIMARY KEY,
    session_id      VARCHAR(26) NOT NULL REFERENCES driver_online_sessions(id),
    driver_id       VARCHAR(26) NOT NULL,
    state           VARCHAR(20) NOT NULL,
    ride_request_id VARCHAR(26) REFERENCES ride_requests(id),
    started_at      TIMESTAMPTZ NOT NULL,
    ended_at        TIMESTAMPTZ,
    end_reason      VARCHAR(16),
    end_inferred    BOOLEAN NOT NULL DEFAULT FALSE,
    -- Set while a ride interval's pings have gone quiet. The trip is never
    -- completed or cancelled on that account; reports count the time after
    -- the last ping as unknown until pings resume or the ride really ends.
    gap_detected_at TIMESTAMPTZ,
    -- A gap was seen at some point during this interval.
    had_gap         BOOLEAN NOT NULL DEFAULT FALSE,

    CONSTRAINT driver_activity_intervals_state_ck CHECK (state IN (
        'AVAILABLE', 'TO_PICKUP', 'WAITING_AT_PICKUP', 'ON_TRIP'
    )),
    CONSTRAINT driver_activity_intervals_ride_ck
        CHECK ((state = 'AVAILABLE') = (ride_request_id IS NULL)),
    CONSTRAINT driver_activity_intervals_end_reason_ck CHECK (end_reason IS NULL OR end_reason IN (
        'accepted', 'arrived', 'trip_started', 'ride_completed',
        'ride_canceled', 'session_ended', 'reconciled'
    )),
    CONSTRAINT driver_activity_intervals_ended_ck
        CHECK ((ended_at IS NULL) = (end_reason IS NULL)),
    CONSTRAINT driver_activity_intervals_order_ck
        CHECK (ended_at IS NULL OR ended_at >= started_at),
    -- A retried accept, arrive or start can never record a second interval.
    CONSTRAINT driver_activity_intervals_ride_state_uq
        UNIQUE (ride_request_id, state)
);

-- At most one open interval per driver.
CREATE UNIQUE INDEX driver_activity_intervals_open_uq
    ON driver_activity_intervals (driver_id)
    WHERE ended_at IS NULL;

CREATE INDEX driver_activity_intervals_driver_started_idx
    ON driver_activity_intervals (driver_id, started_at);

CREATE INDEX driver_activity_intervals_session_idx
    ON driver_activity_intervals (session_id);

CREATE TABLE driver_activity_tracking_meta (
    id         VARCHAR(16) PRIMARY KEY DEFAULT 'default',
    started_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

INSERT INTO driver_activity_tracking_meta (id) VALUES ('default');
