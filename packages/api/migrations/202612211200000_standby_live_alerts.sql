-- Sending Standby alerts, and what came of them. See
-- `crate::standby::alerts`. Nothing is sent unless DRIVER_STANDBY_ALERTS is
-- `live`.

ALTER TABLE standby_alerts
    -- When it went to the push provider, and until when it means anything:
    -- the end of the rider's search.
    ADD COLUMN sent_at     TIMESTAMPTZ,
    ADD COLUMN expires_at  TIMESTAMPTZ,
    -- What the provider answered, which is not proof of delivery. `unknown`:
    -- it may have gone out, so it isn't sent again. `withdrawn`: no longer
    -- wanted just before sending. NULL: a dry run, or the server stopped
    -- before sending.
    ADD COLUMN result      TEXT CHECK (result IN ('accepted', 'failed',
                                                  'unknown', 'withdrawn')),
    -- Why it failed or was withdrawn.
    ADD COLUMN detail      TEXT,
    -- The driver first opened it.
    ADD COLUMN opened_at   TIMESTAMPTZ,
    -- Dispatch then offered this driver the same request.
    ADD COLUMN offered_at  TIMESTAMPTZ;

-- Drivers had already declined the request, or let it time out: it did have
-- some supply to begin with.
ALTER TABLE standby_checks
    ADD COLUMN after_declines BOOLEAN NOT NULL DEFAULT FALSE;

-- The one switch that takes effect without a restart. Checked before every
-- send, so it also stops alerts already chosen.
CREATE TABLE standby_control (
    id             BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    alerts_paused  BOOLEAN NOT NULL DEFAULT FALSE,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

INSERT INTO standby_control DEFAULT VALUES;
