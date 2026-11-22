-- One row per ride that has had a rider-facing display snapshot (Android Live
-- Updates). It is the single revision domain for realtime, push and the
-- snapshot endpoint, the terminal tombstone, and the delivery ledger the
-- reaper retries from. See docs/live-updates/README.md.
CREATE TABLE ride_display_state (
    ride_id               VARCHAR(26) PRIMARY KEY
                          REFERENCES ride_requests(id) ON DELETE CASCADE,
    rider_id              VARCHAR(26) NOT NULL,
    revision              BIGINT      NOT NULL DEFAULT 0,
    -- ride_requests.request_status as the latest revision saw it.
    seen_status           TEXT,
    terminal              BOOLEAN     NOT NULL DEFAULT FALSE,
    -- Server time of the "arrived" tap from the driver app; the status column
    -- does not record it.
    driver_arrived_at     TIMESTAMPTZ,
    assignment_id         VARCHAR(26),
    driver_display        JSONB,
    -- Newest revision that must reach the device (a lifecycle change), and the
    -- newest one handed to the push gateway.
    must_deliver_revision BIGINT      NOT NULL DEFAULT 0,
    dispatched_revision   BIGINT      NOT NULL DEFAULT 0,
    dispatch_attempts     INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at       TIMESTAMPTZ,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX ride_display_state_live_idx
    ON ride_display_state (ride_id) WHERE NOT terminal;

CREATE INDEX ride_display_state_pending_idx
    ON ride_display_state (next_attempt_at)
 WHERE dispatched_revision < must_deliver_revision;
