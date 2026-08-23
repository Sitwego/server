-- Stage 1 of DEVICE_IDENTITY: record which handset a driver logs in from.
--
-- LOG-ONLY. Nothing here blocks, rejects or deactivates anything, and no
-- driver-visible behaviour changes. The point is to find out whether the abuse
-- this would guard against actually exists before building a guard for it:
-- account sharing (one subscription, several drivers) and document-borrowing
-- ban evasion (a deactivated driver re-registering on a relative's genuine ID)
-- are both invisible to the national-ID rule Stage 0 added, because in both
-- cases the ID really is a different person's.
--
-- Stage 2 reads what this collects and decides whether enforcement is worth its
-- false-positive cost. If the answer is no, the right outcome is to keep
-- logging and build nothing.
--
-- WHAT IS STORED IS NOT THE DEVICE ID.
--
-- `device_hash` is HMAC-SHA256(server pepper, 'android:' || SSAID) -- keyed,
-- never a bare digest. An Android SSAID is a 64-bit value, so an unkeyed hash
-- of one is reversible by enumerating the whole space; anyone with a copy of
-- this table would recover every raw identifier. The pepper lives only in the
-- server's environment (DEVICE_HASH_PEPPER), which is what makes these bytes
-- useless without it. The raw identifier is never written to a column or a log
-- line. See utils::hashing_algo::device_hash.
--
-- WHY ON `driver` AND NOT ON `profile`
--
-- There is no device table in this schema -- push identity is three loose
-- columns on `profile` (device_token, client_device_type, client_device_id),
-- one row per profile. `profile` is shared with riders, and this is a driver
-- fraud control: it belongs beside the other person-level keys Stage 0 put on
-- `driver` (national_id_canonical, passport_no_canonical), which is also where
-- any future enforcement would read it from.

ALTER TABLE driver
    ADD COLUMN device_hash    BYTEA,
    ADD COLUMN device_seen_at TIMESTAMPTZ;

-- ------------------------------------------------------------ collisions ----
-- Append-only. One row per detected collision, written at activation and never
-- updated or deleted by the application.
--
-- DELIBERATELY NO UNIQUE CONSTRAINT ON device_hash. Stage 1 counts; it does not
-- block. A unique index here would turn observation into enforcement by
-- accident, which is the entire thing this staging exists to prevent.
--
-- IDs are ULIDs in CHAR(26), not uuid, matching the rest of the schema.
-- `driver_id` is unbounded VARCHAR to match `driver.id`.

CREATE TABLE device_collisions (
    id               VARCHAR(26)  PRIMARY KEY,
    device_hash      BYTEA        NOT NULL,
    -- The driver being activated when the collision was noticed.
    driver_id        VARCHAR      NOT NULL REFERENCES driver(id) ON DELETE CASCADE,
    -- Everyone else already holding that hash. Plural because a shared handset
    -- at a recruitment drive can produce several at once, and collapsing them
    -- to one would understate exactly the case worth understanding.
    other_driver_ids TEXT[]       NOT NULL,
    detected_at      TIMESTAMPTZ  NOT NULL DEFAULT NOW(),
    -- Where it was noticed. Only 'kyc_approval' is written in Stage 1;
    -- 'login' is reserved so adding that detector later needs no migration.
    context          TEXT         NOT NULL
                     CHECK (context IN ('kyc_approval', 'login')),
    metadata         JSONB        NOT NULL DEFAULT '{}'
);

-- Stage 2's questions are "how many in the last 30 days" and "over how many
-- distinct devices", so detected_at is the axis every read scans on.
CREATE INDEX idx_device_collisions_detected_at
    ON device_collisions (detected_at DESC);

CREATE INDEX idx_device_collisions_driver
    ON device_collisions (driver_id);

-- RETENTION: 12 months.
--
-- A device identifier tied to an identified driver is personal data under
-- Kenya's Data Protection Act 2019, and collecting it only to log it does not
-- exempt it. Nothing here reaches 12 months old until 12 months from now, so
-- the reaper is deliberately not built yet -- but it is owed before then:
--
--   DELETE FROM device_collisions WHERE detected_at < NOW() - INTERVAL '12 months';
