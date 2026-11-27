-- Share my trip: links a driver sends to someone they trust.
--
-- Only the SHA-256 of a token is kept; the token itself is shown to the
-- driver once. Nothing here holds a position or a name. Rows are deleted 30
-- days after they were made (`trip_share_sweep`).

CREATE TABLE trip_shares (
    id             VARCHAR(26) PRIMARY KEY,
    ride_id        VARCHAR(26) NOT NULL REFERENCES ride_requests(id) ON DELETE CASCADE,
    driver_id      VARCHAR(26) NOT NULL,
    token_hash     CHAR(64)    NOT NULL UNIQUE,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Set by the server when the link is made; never extended.
    expires_at     TIMESTAMPTZ NOT NULL,
    revoked_at     TIMESTAMPTZ,
    revoke_reason  VARCHAR(16),
    last_viewed_at TIMESTAMPTZ,
    views          INT NOT NULL DEFAULT 0,
    CONSTRAINT trip_shares_revoke_ck CHECK (
        (revoked_at IS NULL AND revoke_reason IS NULL)
        OR (revoked_at IS NOT NULL AND revoke_reason IN ('driver', 'ride_ended'))
    ),
    CONSTRAINT trip_shares_expiry_ck CHECK (expires_at > created_at)
);

CREATE INDEX trip_shares_ride_idx ON trip_shares (ride_id);
CREATE INDEX trip_shares_live_driver_idx
    ON trip_shares (driver_id) WHERE revoked_at IS NULL;
