-- Safety incidents: the rider's emergency button reaching a person on call.
--
-- Spec: mobility-customer docs/safety/emergency-incidents.md (phase 1).
--
-- ONE INCIDENT PER RIDE
--
-- Every trigger on a ride (the safety sheet opened, the alert pressed) lands on
-- the same row as a timeline event, and a new alert after the incident was
-- closed RE-OPENS it rather than creating a second one. The agent then sees the
-- whole history of that ride in one place, and a burst of presses can never
-- fan out into a burst of incidents. `reopen_count` numbers the paging rounds,
-- so a re-opened incident pages every tier again.
--
-- Statuses are TEXT + CHECK rather than a Postgres enum: they are read and
-- written through raw SQL, and adding one later is a one-line constraint swap
-- instead of an ALTER TYPE that cannot run inside a transaction.

CREATE TABLE safety_incidents (
    id               VARCHAR(26) PRIMARY KEY,
    ride_id          VARCHAR(26) NOT NULL UNIQUE REFERENCES ride_requests(id),
    rider_id         VARCHAR(26) NOT NULL,
    driver_id        VARCHAR(26),
    first_source     VARCHAR(32) NOT NULL,
    last_source      VARCHAR(32) NOT NULL,
    status           VARCHAR(16) NOT NULL DEFAULT 'watching',
    -- Phase 3 rider drills: never paged, never in the queue.
    is_drill         BOOLEAN NOT NULL DEFAULT FALSE,
    -- Names, plate, vehicle, pickup/drop and ride status at the moment the
    -- incident was created. Phone numbers are deliberately NOT copied here:
    -- they stay encrypted on `profile` and are decrypted per admin read.
    snapshot         JSONB NOT NULL,
    -- Admin users live in the BFF's Supabase: a UUID, not a ULID.
    assigned_admin   VARCHAR(64),
    -- First name the BFF forwards on acknowledge, shown to the rider.
    assigned_name    VARCHAR(80),
    outcome          VARCHAR(32),
    summary          TEXT,
    police_reference VARCHAR(64),
    reopen_count     INT NOT NULL DEFAULT 0,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    opened_at        TIMESTAMPTZ,
    acknowledged_at  TIMESTAMPTZ,
    resolved_at      TIMESTAMPTZ,

    CONSTRAINT safety_incidents_status_ck CHECK (status IN (
        'watching', 'open', 'acknowledged', 'in_progress', 'rider_safe',
        'resolved'
    )),
    CONSTRAINT safety_incidents_outcome_ck CHECK (outcome IS NULL OR outcome IN (
        'rider_safe', 'police_involved', 'medical', 'false_alarm',
        'driver_actioned', 'other'
    )),
    -- Resolved exactly when an outcome is recorded; a re-open clears both.
    CONSTRAINT safety_incidents_outcome_iff_resolved_ck
        CHECK ((status = 'resolved') = (outcome IS NOT NULL)),
    -- Anything past `watching` has been opened at least once.
    CONSTRAINT safety_incidents_opened_ck
        CHECK (status = 'watching' OR opened_at IS NOT NULL)
);

-- The admin queue and the escalator: live incidents by age.
CREATE INDEX safety_incidents_queue_idx
    ON safety_incidents (status, opened_at)
    WHERE NOT is_drill;

-- Append-only timeline and audit trail. Every trigger, page, failed page and
-- admin action is a row here; nothing is ever updated or deleted.
CREATE TABLE safety_incident_events (
    id          BIGSERIAL PRIMARY KEY,
    incident_id VARCHAR(26) NOT NULL REFERENCES safety_incidents(id),
    actor_type  VARCHAR(16) NOT NULL,
    actor_id    VARCHAR(64),
    kind        VARCHAR(32) NOT NULL,
    data        JSONB,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    CONSTRAINT safety_incident_events_actor_ck
        CHECK (actor_type IN ('rider', 'admin', 'system', 'contact'))
);

CREATE INDEX safety_incident_events_incident_idx
    ON safety_incident_events (incident_id, id);

-- Rider position pings while an incident is live.
CREATE TABLE safety_incident_locations (
    id          BIGSERIAL PRIMARY KEY,
    incident_id VARCHAR(26) NOT NULL REFERENCES safety_incidents(id),
    lat         DOUBLE PRECISION NOT NULL,
    lng         DOUBLE PRECISION NOT NULL,
    accuracy_m  REAL,
    recorded_at TIMESTAMPTZ NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    CONSTRAINT safety_incident_locations_lat_ck CHECK (lat BETWEEN -90 AND 90),
    CONSTRAINT safety_incident_locations_lng_ck CHECK (lng BETWEEN -180 AND 180)
);

CREATE INDEX safety_incident_locations_incident_idx
    ON safety_incident_locations (incident_id, recorded_at);

-- The on-call rota, paged by SMS. Tier 1 is paged at once, tier 2 when an
-- incident goes unacknowledged past `escalate_tier2_after_s`, tier 3 past
-- `escalate_tier3_after_s`. An MVP: a real schedule can replace it later.
CREATE TABLE safety_oncall (
    id         SERIAL PRIMARY KEY,
    name       TEXT NOT NULL,
    phone      VARCHAR(16) NOT NULL,
    tier       SMALLINT NOT NULL,
    active     BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    CONSTRAINT safety_oncall_tier_ck CHECK (tier BETWEEN 1 AND 3),
    -- E.164, which is what Africa's Talking expects.
    CONSTRAINT safety_oncall_phone_ck CHECK (phone ~ '^\+[1-9][0-9]{7,14}$')
);

-- Behaviour and timings, editable from the admin dashboard so tuning them
-- needs no deploy. Keyed by region (Namma Yatri keys the same idea by city);
-- one `default` row for now.
--
-- `enabled` is what the rider app reads to decide whether it may tell a rider
-- "Sitwego Safety has been alerted". It starts FALSE: going live is a
-- deliberate act, after the go-live checklist in the spec. The server still
-- accepts and pages every alert it receives regardless — dropping one would
-- be worse than an unexpected page.
CREATE TABLE safety_config (
    region                 VARCHAR(32) PRIMARY KEY,
    enabled                BOOLEAN NOT NULL DEFAULT FALSE,
    emergency_number       VARCHAR(16) NOT NULL DEFAULT '999',
    support_line           VARCHAR(16),
    escalate_tier2_after_s INT NOT NULL DEFAULT 90,
    escalate_tier3_after_s INT NOT NULL DEFAULT 180,
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_by             VARCHAR(64),

    CONSTRAINT safety_config_escalation_ck CHECK (
        escalate_tier2_after_s > 0
        AND escalate_tier3_after_s > escalate_tier2_after_s
    )
);

INSERT INTO safety_config (region) VALUES ('default');

-- Context for the agent only. It must never throttle, delay or block the
-- alert button: a rider who pressed it ten times by mistake is still paged the
-- eleventh time.
ALTER TABLE profile
    ADD COLUMN safety_false_alarm_count INT NOT NULL DEFAULT 0;
