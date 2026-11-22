-- Ride funnel: deliberate searches -> booking requested -> driver accepted ->
-- ride completed. See `crate::ride_funnel`.
--
-- `ride_searches` holds one row per deliberate search. The rider app makes
-- the id once, when the rider confirms a pickup and destination, and sends it
-- on every estimate call for that search, retries included. The primary key
-- is the dedupe: a retry or a re-render of the estimate screen lands on the
-- same row. `created_at` is the server's clock at the first call.
--
-- `ride_booking_attempts` holds one row per accepted /send-ride-request call.
-- A rider may resend under the same ride id once a search has ended, so one
-- ride id (and one search) can have several attempts. Milestones are written
-- in the same transaction as the change they record (accept, completion,
-- cancel), and never cleared: a cancel after acceptance keeps `accepted_at`.
--
-- Nothing is backfilled. No earlier record says which estimate a booking came
-- from, and bookings that never reached a driver left no row at all, so any
-- backfill would be a guess. `ride_funnel_tracking_meta.started_at` is when
-- recording began. Kinds are TEXT + CHECK, as in `safety_incidents`.

CREATE TABLE ride_searches (
    id              TEXT PRIMARY KEY
                    CHECK (id ~ '^[A-Za-z0-9-]{16,64}$'),
    rider_id        TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- What the rider saw. Only ever moves up the ranking
    -- pending < error < no_availability < options_returned, so a retry that
    -- succeeds replaces an earlier failure, and a late failure never hides
    -- options the rider already saw.
    outcome         TEXT NOT NULL DEFAULT 'pending'
                    CHECK (outcome IN ('pending', 'error', 'no_availability',
                                       'options_returned')),
    options_count   INTEGER,
    -- Estimate calls made under this id: 1 plus retries and re-renders.
    calls           INTEGER NOT NULL DEFAULT 1,
    last_call_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_ride_searches_created_at ON ride_searches (created_at);
CREATE INDEX idx_ride_searches_rider_created
    ON ride_searches (rider_id, created_at);

CREATE TABLE ride_booking_attempts (
    id                  BIGSERIAL PRIMARY KEY,
    ride_id             VARCHAR(26) NOT NULL,
    -- NULL for older app builds that send no search id, and for a search id
    -- that is unknown or belongs to another rider.
    search_id           TEXT REFERENCES ride_searches (id),
    rider_id            TEXT NOT NULL,
    vehicle_category    TEXT,
    requested_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- First acceptance. Kept through a later cancellation.
    accepted_at         TIMESTAMPTZ,
    accepted_driver_id  VARCHAR(26),
    ended_at            TIMESTAMPTZ,
    end_state           TEXT
                        CHECK (end_state IN ('completed', 'no_acceptance',
                                             'cancelled_before_acceptance',
                                             'cancelled_after_acceptance')),
    -- Dispatch result for no_acceptance (no_drivers, max_attempts,
    -- deadline, channel_closed); the cancel reason for cancellations.
    end_detail          TEXT,
    -- customer | driver | admin. NULL when the cancel route did not say.
    cancelled_by        TEXT,
    CHECK ((ended_at IS NULL) = (end_state IS NULL))
);

-- "The current attempt for this ride id" is the newest one.
CREATE INDEX idx_ride_booking_attempts_ride
    ON ride_booking_attempts (ride_id, requested_at DESC, id DESC);
CREATE INDEX idx_ride_booking_attempts_search
    ON ride_booking_attempts (search_id) WHERE search_id IS NOT NULL;
CREATE INDEX idx_ride_booking_attempts_requested
    ON ride_booking_attempts (requested_at);

CREATE TABLE ride_funnel_tracking_meta (
    id         VARCHAR(16) PRIMARY KEY DEFAULT 'default',
    started_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

INSERT INTO ride_funnel_tracking_meta (id) VALUES ('default');
