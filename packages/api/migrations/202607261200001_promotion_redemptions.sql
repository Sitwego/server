-- Ride discounts (promotions) — table 2 of 4.
--
-- One row per attempt to use a promotion on a ride. The lifecycle is:
--
--     reserved ──► applied    (ride completed, discount settled)
--              └─► released   (ride cancelled / no driver / expired / reversed)
--
-- A `reserved` row HOLDS budget: it is counted against budget_cap and the
-- redemption caps from the moment it is inserted, so a booking in flight can
-- never be overtaken by another rider. Every reserved row must terminate in
-- exactly one of applied/released — the reaper (every 5 min) enforces that for
-- orphans, which matters here because dispatch has no "no driver found"
-- terminal ride status to hook.
--
-- Money columns are BIGINT WHOLE KES, as in `promotions`.

CREATE TYPE redemption_state AS ENUM (
    'reserved',
    'applied',
    'released'
);

CREATE TYPE redemption_release_reason AS ENUM (
    'ride_cancelled_rider',
    'ride_cancelled_driver',
    'no_driver_found',
    'expired_reservation',
    'admin_reversal'
);

CREATE TABLE promotion_redemptions (
    id                  VARCHAR(26)                PRIMARY KEY,
    promotion_id        VARCHAR(26)                NOT NULL
                        REFERENCES promotions(id),
    rider_id            VARCHAR(26)                NOT NULL
                        REFERENCES profile(id) ON DELETE CASCADE,

    -- The ride/search request id (they share one ULID). Deliberately NOT a
    -- foreign key: the id is minted by the rider app and reserved against at
    -- booking, while the ride_requests row is written later by dispatch and
    -- the ride row later still at trip start. An FK would make the reservation
    -- depend on rows that do not exist yet.
    ride_id             VARCHAR(26),

    state               redemption_state           NOT NULL DEFAULT 'reserved',

    -- Computed at reservation against the ESTIMATED fare.
    estimated_discount  BIGINT                     NOT NULL CHECK (estimated_discount >= 0),
    -- Computed at settlement against the ACTUAL final fare (surge, detours and
    -- waiting time can move the fare after booking).
    final_discount      BIGINT                     CHECK (final_discount IS NULL OR final_discount >= 0),
    original_fare       BIGINT                     CHECK (original_fare IS NULL OR original_fare >= 0),
    final_fare          BIGINT                     CHECK (final_fare IS NULL OR final_fare >= 0),

    release_reason      redemption_release_reason,

    -- Identity anchors snapshotted at reservation, so a rider who deletes and
    -- recreates their account cannot re-qualify for a first-ride offer. Both
    -- are nullable: an older client may not report a device id.
    phone_hash          TEXT,
    device_id           TEXT,

    reserved_at         TIMESTAMPTZ                NOT NULL DEFAULT NOW(),
    resolved_at         TIMESTAMPTZ,

    -- A resolved row must say when, and a released row must say why.
    CONSTRAINT redemption_resolution_consistent CHECK (
        (state = 'reserved' AND resolved_at IS NULL AND release_reason IS NULL)
        OR (state = 'applied' AND resolved_at IS NOT NULL AND release_reason IS NULL)
        OR (state = 'released' AND resolved_at IS NOT NULL AND release_reason IS NOT NULL)
    )
);

-- D3: at most ONE promotion per ride, enforced by the database rather than by
-- application logic. Partial because a reservation may briefly predate having
-- a ride id, and because released rows must not block a retry on the same ride.
CREATE UNIQUE INDEX idx_redemptions_one_per_ride
    ON promotion_redemptions (ride_id)
    WHERE ride_id IS NOT NULL AND state <> 'released';

-- Budget/cap accounting scans and the reaper sweep.
CREATE INDEX idx_redemptions_promotion_state
    ON promotion_redemptions (promotion_id, state);

-- Per-rider cap counting inside the reservation transaction.
CREATE INDEX idx_redemptions_rider_promotion
    ON promotion_redemptions (rider_id, promotion_id);

-- Reaper: find stale reservations cheaply.
CREATE INDEX idx_redemptions_reserved_at
    ON promotion_redemptions (reserved_at)
    WHERE state = 'reserved';

-- First-ride abuse control: match a new account against prior redemptions
-- sharing a phone or device.
CREATE INDEX idx_redemptions_phone_hash
    ON promotion_redemptions (phone_hash)
    WHERE phone_hash IS NOT NULL;
CREATE INDEX idx_redemptions_device_id
    ON promotion_redemptions (device_id)
    WHERE device_id IS NOT NULL;

-- Belt-and-braces per-rider cap (D5).
--
-- The authoritative check is the counting query inside the reservation
-- transaction, which is serialized by SELECT ... FOR UPDATE on the promotion
-- row. A partial unique index cannot express "at most max_per_rider rows"
-- because the limit is per-promotion configuration, so the general case is
-- enforced by that locked re-count, with this trigger as a second line of
-- defence against a sequential regression (a future code path that inserts a
-- redemption without going through reserve_promotion).
--
-- NOTE: this trigger is NOT by itself a concurrency guard, and must not be
-- mistaken for one. It counts COMMITTED rows, so simultaneous transactions do
-- not see each other's pending inserts and would all pass it. Verified: with
-- the row lock removed, 20 concurrent bookings by one rider all slipped past
-- this trigger. The lock is what makes the cap hold; this catches the
-- single-threaded mistakes the lock cannot.
CREATE OR REPLACE FUNCTION enforce_max_per_rider() RETURNS TRIGGER AS $$
DECLARE
    cap   INTEGER;
    taken INTEGER;
BEGIN
    SELECT max_per_rider INTO cap
      FROM promotions
     WHERE id = NEW.promotion_id;

    SELECT count(*) INTO taken
      FROM promotion_redemptions
     WHERE promotion_id = NEW.promotion_id
       AND rider_id = NEW.rider_id
       AND state <> 'released'
       AND id <> NEW.id;

    IF taken >= cap THEN
        RAISE EXCEPTION
            'per-rider redemption cap reached for promotion % (rider %, cap %)',
            NEW.promotion_id, NEW.rider_id, cap
            USING ERRCODE = 'unique_violation';
    END IF;

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER trg_redemptions_max_per_rider
    BEFORE INSERT ON promotion_redemptions
    FOR EACH ROW
    EXECUTE FUNCTION enforce_max_per_rider();
