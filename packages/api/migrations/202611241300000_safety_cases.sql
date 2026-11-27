-- Driver safety cases: SOS and reports, with or without a trip.
--
-- Separate from `safety_incidents` on purpose. A rider incident is one row per
-- ride, always has a ride and a rider, and is read by builds already deployed;
-- loosening that would break the rider's emergency button on a rollback. The
-- paging, rota, settings and dashboard are shared; these tables are not.

CREATE TABLE safety_cases (
    id                VARCHAR(26) PRIMARY KEY,
    -- What the driver and the agent read out to each other.
    reference         VARCHAR(12) NOT NULL UNIQUE,
    kind              VARCHAR(8)  NOT NULL,
    category          VARCHAR(32) NOT NULL,
    severity          VARCHAR(16) NOT NULL,
    status            VARCHAR(16) NOT NULL DEFAULT 'new',
    reporter_id       VARCHAR(26) NOT NULL REFERENCES profile(id),
    -- Absent when it happened outside a trip.
    ride_id           VARCHAR(26) REFERENCES ride_requests(id),
    -- Names, plate and place labels at the time. Never phone numbers.
    snapshot          JSONB NOT NULL,
    -- When the driver acted, corrected for the device's clock, and when we
    -- got it. Apart when it waited on the phone.
    triggered_at      TIMESTAMPTZ NOT NULL,
    received_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    delayed           BOOLEAN NOT NULL DEFAULT FALSE,
    -- The driver pressed "I'm safe". Never closes the case.
    driver_safe_at    TIMESTAMPTZ,
    is_drill          BOOLEAN NOT NULL DEFAULT FALSE,
    assigned_admin    VARCHAR(64),
    assigned_name     VARCHAR(80),
    acknowledged_at   TIMESTAMPTZ,
    -- Escalation is not a status: an escalated case is still new,
    -- acknowledged or being investigated.
    escalation_level  SMALLINT NOT NULL DEFAULT 0,
    escalated_at      TIMESTAMPTZ,
    escalation_reason VARCHAR(200),
    outcome           VARCHAR(32),
    police_reference  VARCHAR(64),
    resolved_at       TIMESTAMPTZ,
    reopen_count      INT NOT NULL DEFAULT 0,
    -- The start of the current paging round: receipt, or the last re-open.
    opened_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Kept past its retention period, for example for the police.
    legal_hold        BOOLEAN NOT NULL DEFAULT FALSE,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    CONSTRAINT safety_cases_kind_ck CHECK (kind IN ('sos', 'report')),
    CONSTRAINT safety_cases_category_ck CHECK (category IN (
        'sos', 'harassment', 'threat', 'crash', 'unsafe_pickup_dropoff',
        'identity_vehicle_mismatch', 'other'
    )),
    CONSTRAINT safety_cases_kind_category_ck
        CHECK ((kind = 'sos') = (category = 'sos')),
    CONSTRAINT safety_cases_severity_ck
        CHECK (severity IN ('critical', 'high', 'standard')),
    CONSTRAINT safety_cases_sos_severity_ck
        CHECK (kind <> 'sos' OR severity = 'critical'),
    CONSTRAINT safety_cases_status_ck CHECK (status IN (
        'new', 'acknowledged', 'investigating', 'resolved'
    )),
    CONSTRAINT safety_cases_outcome_ck CHECK (outcome IS NULL OR outcome IN (
        'driver_safe', 'police_involved', 'medical', 'action_taken',
        'no_action', 'false_alarm', 'other'
    )),
    CONSTRAINT safety_cases_outcome_iff_resolved_ck
        CHECK ((status = 'resolved') = (outcome IS NOT NULL)),
    CONSTRAINT safety_cases_resolved_at_ck
        CHECK ((status = 'resolved') = (resolved_at IS NOT NULL)),
    CONSTRAINT safety_cases_acknowledged_ck
        CHECK (status NOT IN ('acknowledged', 'investigating')
               OR acknowledged_at IS NOT NULL),
    CONSTRAINT safety_cases_escalation_ck
        CHECK (escalation_level BETWEEN 0 AND 3
               AND (escalation_level = 0) = (escalated_at IS NULL))
);

-- One SOS at a time per driver: pressing again adds to the open one.
CREATE UNIQUE INDEX safety_cases_open_sos_uq
    ON safety_cases (reporter_id)
    WHERE kind = 'sos' AND status <> 'resolved';

CREATE INDEX safety_cases_queue_idx
    ON safety_cases (severity, opened_at)
    WHERE status <> 'resolved' AND NOT is_drill;

CREATE INDEX safety_cases_reporter_idx
    ON safety_cases (reporter_id, received_at DESC);

-- Every submission the app has made, and the case it landed on. The app keeps
-- one id per press or form across taps, retries and restarts, so a repeat
-- finds its row here and gets the same receipt.
CREATE TABLE safety_submissions (
    reporter_id   VARCHAR(26) NOT NULL REFERENCES profile(id),
    submission_id UUID        NOT NULL,
    case_id       VARCHAR(26) NOT NULL REFERENCES safety_cases(id) ON DELETE CASCADE,
    kind          VARCHAR(8)  NOT NULL,
    triggered_at  TIMESTAMPTZ NOT NULL,
    received_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (reporter_id, submission_id),
    CONSTRAINT safety_submissions_kind_ck
        CHECK (kind IN ('sos', 'report', 'details'))
);

CREATE INDEX safety_submissions_case_idx ON safety_submissions (case_id);

-- Append-only timeline and audit trail, as `safety_incident_events` is for
-- riders. Holds no free text and no coordinates: those are below, where they
-- can be encrypted and expired on their own.
CREATE TABLE safety_case_events (
    id         BIGSERIAL PRIMARY KEY,
    case_id    VARCHAR(26) NOT NULL REFERENCES safety_cases(id) ON DELETE CASCADE,
    actor_type VARCHAR(16) NOT NULL,
    actor_id   VARCHAR(64),
    kind       VARCHAR(32) NOT NULL,
    data       JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT safety_case_events_actor_ck
        CHECK (actor_type IN ('driver', 'admin', 'system'))
);

CREATE INDEX safety_case_events_case_idx ON safety_case_events (case_id, id);
CREATE INDEX safety_case_events_paged_idx
    ON safety_case_events (created_at) WHERE kind = 'paged';

-- What the driver wrote and what agents noted, encrypted under KMS.
CREATE TABLE safety_case_statements (
    id            BIGSERIAL PRIMARY KEY,
    case_id       VARCHAR(26) NOT NULL REFERENCES safety_cases(id) ON DELETE CASCADE,
    author_type   VARCHAR(16) NOT NULL,
    author_id     VARCHAR(64) NOT NULL,
    purpose       VARCHAR(16) NOT NULL,
    ciphertext    BYTEA NOT NULL,
    nonce         BYTEA NOT NULL,
    encrypted_key BYTEA NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT safety_case_statements_author_ck
        CHECK (author_type IN ('driver', 'admin')),
    CONSTRAINT safety_case_statements_purpose_ck
        CHECK (purpose IN ('report', 'details', 'note', 'resolution'))
);

CREATE INDEX safety_case_statements_case_idx
    ON safety_case_statements (case_id, id);

-- The driver's last known position. `sampled_at` is when the phone took the
-- fix; NULL when it did not say, so its age is unknown.
CREATE TABLE safety_case_locations (
    id          BIGSERIAL PRIMARY KEY,
    case_id     VARCHAR(26) NOT NULL REFERENCES safety_cases(id) ON DELETE CASCADE,
    lat         DOUBLE PRECISION NOT NULL,
    lng         DOUBLE PRECISION NOT NULL,
    accuracy_m  REAL,
    sampled_at  TIMESTAMPTZ,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT safety_case_locations_lat_ck CHECK (lat BETWEEN -90 AND 90),
    CONSTRAINT safety_case_locations_lng_ck CHECK (lng BETWEEN -180 AND 180)
);

CREATE INDEX safety_case_locations_case_idx
    ON safety_case_locations (case_id, id);

-- Both driver switches start off. Send SOS also needs a response owner and
-- staffed hours, checked when it is turned on.
ALTER TABLE safety_config
    ADD COLUMN driver_sos_enabled      BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN driver_reports_enabled  BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN response_owner          VARCHAR(80),
    -- {"mon": [["06:00", "22:00"]], ...}, Africa/Nairobi. NULL: not decided.
    ADD COLUMN staffed_hours           JSONB,
    ADD COLUMN page_out_of_hours       BOOLEAN NOT NULL DEFAULT TRUE,
    -- A later SOS than this joins the urgent queue without ringing anyone.
    ADD COLUMN delayed_sos_page_max_s  INT NOT NULL DEFAULT 7200,
    ADD COLUMN high_ack_after_s        INT NOT NULL DEFAULT 3600,
    ADD COLUMN standard_ack_after_s    INT NOT NULL DEFAULT 86400,
    ADD COLUMN emergency_numbers       JSONB NOT NULL DEFAULT
        '[{"label": "Police", "number": "999"}, {"label": "Police", "number": "112"}, {"label": "Police", "number": "911"}]',
    ADD COLUMN numbers_verified_at     TIMESTAMPTZ,
    ADD COLUMN numbers_verified_by     VARCHAR(64),
    ADD COLUMN location_retention_days INT NOT NULL DEFAULT 90,
    ADD COLUMN case_retention_days     INT NOT NULL DEFAULT 730,
    ADD CONSTRAINT safety_config_driver_limits_ck CHECK (
        delayed_sos_page_max_s >= 0 AND high_ack_after_s > 0
        AND standard_ack_after_s > 0 AND location_retention_days > 0
        AND case_retention_days >= location_retention_days
    );
