-- A driver well off the planned route during a trip, for long enough to count.
--
-- One row per deviation. Written when the server confirms one (more than
-- `route_deviation_off_m` off for `route_deviation_confirm_secs`), closed when
-- the driver is back on the route or the trip is over. The fixes between are
-- not kept: only where it began and the furthest point.

CREATE TABLE ride_route_deviations (
    id               VARCHAR(26) PRIMARY KEY,
    ride_id          VARCHAR(26) NOT NULL REFERENCES ride_requests(id) ON DELETE CASCADE,
    driver_id        VARCHAR(26) NOT NULL,
    customer_id      VARCHAR(26) NOT NULL,
    -- The first fix off the route, by the phone's clock.
    started_at       TIMESTAMPTZ NOT NULL,
    -- When the server decided it counts.
    confirmed_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- The latest fix known to be off the route, by the phone's clock.
    last_off_at      TIMESTAMPTZ NOT NULL,
    max_distance_m   REAL NOT NULL,
    -- Deleted after `safety_config.location_retention_days`.
    start_lat        DOUBLE PRECISION,
    start_lng        DOUBLE PRECISION,
    max_lat          DOUBLE PRECISION,
    max_lng          DOUBLE PRECISION,
    rider_notified_at TIMESTAMPTZ,
    ended_at         TIMESTAMPTZ,
    end_reason       VARCHAR(16),
    CONSTRAINT ride_route_deviations_end_ck CHECK (
        (ended_at IS NULL AND end_reason IS NULL)
        OR (ended_at IS NOT NULL AND end_reason IN ('back_on_route', 'ride_ended'))
    )
);

-- One open deviation per trip, whatever races two location updates run.
CREATE UNIQUE INDEX ride_route_deviations_open_uq
    ON ride_route_deviations (ride_id) WHERE ended_at IS NULL;
CREATE INDEX ride_route_deviations_ride_idx ON ride_route_deviations (ride_id);
CREATE INDEX ride_route_deviations_started_idx
    ON ride_route_deviations (started_at DESC);
