-- Driver Standby: a driver who is off shift can ask to be told when riders
-- need one. See `crate::standby`.
--
-- Nobody is opted in by this migration, and nothing here makes a driver
-- available for rides: presence stays with the dispatch pool and
-- `driver_online_sessions`.

-- The pickup areas a driver can choose from: a centre and a radius, kept by
-- admins. An area is retired by making it inactive, never deleted, so the
-- drivers who chose it keep a choice that still means something.
CREATE TABLE standby_areas (
    id          VARCHAR(26) PRIMARY KEY,
    name        TEXT NOT NULL CHECK (name = btrim(name) AND name <> ''),
    lat         DOUBLE PRECISION NOT NULL CHECK (lat BETWEEN -90 AND 90),
    lon         DOUBLE PRECISION NOT NULL CHECK (lon BETWEEN -180 AND 180),
    radius_m    INTEGER NOT NULL CHECK (radius_m BETWEEN 200 AND 20000),
    active      BOOLEAN NOT NULL DEFAULT TRUE,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX standby_areas_name_uq ON standby_areas (lower(name));

-- One row per driver who ever answered Standby. No row: never asked, so off.
CREATE TABLE driver_standby (
    driver_id         VARCHAR(26) PRIMARY KEY
                      REFERENCES driver(id) ON DELETE CASCADE,
    -- The driver's own standing choice. Only they turn it on; going online or
    -- offline turns it off and leaves the areas and hours alone.
    enabled           BOOLEAN NOT NULL DEFAULT FALSE,
    -- Goes up with every change, so an edit made from an old copy is refused.
    version           INTEGER NOT NULL DEFAULT 0,
    enabled_at        TIMESTAMPTZ,
    first_enabled_at  TIMESTAMPTZ,
    -- Dismissed the introduction without turning it on.
    declined_at       TIMESTAMPTZ,
    -- What last turned it off.
    off_reason        VARCHAR(16)
                      CHECK (off_reason IN ('driver', 'went_online',
                                            'went_offline')),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (NOT enabled OR (enabled_at IS NOT NULL AND off_reason IS NULL))
);

CREATE TABLE driver_standby_areas (
    driver_id  VARCHAR(26) NOT NULL
               REFERENCES driver_standby(driver_id) ON DELETE CASCADE,
    area_id    VARCHAR(26) NOT NULL REFERENCES standby_areas(id),
    PRIMARY KEY (area_id, driver_id)
);

CREATE INDEX driver_standby_areas_driver_idx
    ON driver_standby_areas (driver_id);

-- Weekly hours, Africa/Nairobi. `days` has bit 0 for Monday to bit 6 for
-- Sunday and names the day a slot STARTS. Minutes are from midnight; an end
-- before the start runs into the next day, and 1440 is midnight at the end of
-- the day.
CREATE TABLE driver_standby_slots (
    driver_id  VARCHAR(26) NOT NULL
               REFERENCES driver_standby(driver_id) ON DELETE CASCADE,
    days       SMALLINT NOT NULL CHECK (days BETWEEN 1 AND 127),
    start_min  SMALLINT NOT NULL CHECK (start_min BETWEEN 0 AND 1439),
    end_min    SMALLINT NOT NULL CHECK (end_min BETWEEN 1 AND 1440),
    PRIMARY KEY (driver_id, days, start_min, end_min),
    CHECK (start_min <> end_min)
);

-- Whether the phone last said it may show notifications. NULL: never said, as
-- in builds from before the app reported it.
ALTER TABLE profile ADD COLUMN push_permission BOOLEAN;

-- Finds the previous owner when a phone's push token moves to another account.
CREATE INDEX profile_device_token_idx
    ON profile (device_token) WHERE device_token IS NOT NULL;
