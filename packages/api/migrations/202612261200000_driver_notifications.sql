-- Outbox for what a driver is told about their account: activation and
-- document rejections.
--
-- A row is written in the same transaction as the decision it reports, one per
-- channel, so a rolled-back decision notifies nobody and a restart loses
-- nothing. `jobs::driver_notifications` delivers them. No device token, email
-- address or image reference is ever stored here.

CREATE TABLE driver_notifications (
    id              BIGSERIAL    PRIMARY KEY,
    driver_id       VARCHAR(26)  NOT NULL REFERENCES driver(id) ON DELETE CASCADE,
    kind            VARCHAR(32)  NOT NULL,
    channel         VARCHAR(8)   NOT NULL,
    -- The decision being reported: one activation, or one reviewed version of
    -- one document.
    event_key       VARCHAR(128) NOT NULL,
    payload         JSONB        NOT NULL DEFAULT '{}'::jsonb,
    status          VARCHAR(8)   NOT NULL DEFAULT 'pending',
    attempts        INT          NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ  NOT NULL DEFAULT NOW(),
    -- A short code, never a provider's message: those can quote an address.
    last_error      VARCHAR(64),
    created_at      TIMESTAMPTZ  NOT NULL DEFAULT NOW(),
    completed_at    TIMESTAMPTZ,

    CONSTRAINT driver_notifications_event_uq UNIQUE (event_key, channel),
    CONSTRAINT driver_notifications_kind_ck
        CHECK (kind IN ('DRIVER_ACTIVATED', 'DRIVER_DOCUMENT_REJECTED')),
    CONSTRAINT driver_notifications_channel_ck
        CHECK (channel IN ('push', 'email')),
    CONSTRAINT driver_notifications_status_ck
        CHECK (status IN ('pending', 'sent', 'skipped', 'failed')),
    CONSTRAINT driver_notifications_completed_ck
        CHECK ((status = 'pending') = (completed_at IS NULL))
);

CREATE INDEX driver_notifications_due_idx
    ON driver_notifications (next_attempt_at) WHERE status = 'pending';
CREATE INDEX driver_notifications_driver_idx
    ON driver_notifications (driver_id);
