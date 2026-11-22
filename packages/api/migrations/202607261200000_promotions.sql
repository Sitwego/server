-- Ride discounts (promotions) — table 1 of 4.
--
-- A promotion is a PLATFORM-FUNDED discount campaign: it reduces what the
-- rider pays and never what the driver earns. The delta is recorded as a
-- marketing liability (see platform_funded_credits) and settled against the
-- driver's subscription balance. This is load-bearing for the zero-commission
-- promise — see docs/promotions.md.
--
-- Money columns are BIGINT WHOLE KES (not cents): every fare in this system is
-- whole shillings (booking fares are i32 and rounded to the nearest ten), so
-- shillings are the natural minor unit here and integer math stays exact.
-- The one exception is `value` for a percentage promotion, which holds BASIS
-- POINTS (2500 = 25%).
--
-- IDs are ULIDs in VARCHAR(26), matching the rest of the schema.

CREATE TYPE promotion_discount_type AS ENUM (
    'percentage',
    'fixed_amount',
    'flat_fare'
);

CREATE TYPE promotion_status AS ENUM (
    'draft',
    'active',
    'paused',
    'expired',
    'exhausted'
);

-- Which booking channel may redeem. v1 ships sitwego_app only: cross-network
-- (Beckn BAP) discount settlement is an unresolved policy question and is
-- rejected explicitly in the reservation transaction, not by accident.
CREATE TYPE promotion_channel AS ENUM (
    'sitwego_app',
    'beckn_bap',
    'any'
);

CREATE TABLE promotions (
    id                    VARCHAR(26)              PRIMARY KEY,

    -- Stored uppercase + trimmed. The CHECK makes that an invariant of the
    -- table rather than a convention the writers have to remember.
    code                  TEXT                     NOT NULL UNIQUE
                          CHECK (code = upper(btrim(code)) AND length(code) > 0),
    name                  TEXT                     NOT NULL,
    description           TEXT,

    discount_type         promotion_discount_type  NOT NULL,
    -- Basis points when discount_type = 'percentage', whole KES otherwise.
    value                 BIGINT                   NOT NULL CHECK (value >= 0),
    -- Cap on a percentage discount. Required for percentage promotions: an
    -- uncapped percentage on an anomalous fare can drain a campaign budget in
    -- one ride.
    max_discount          BIGINT                   CHECK (max_discount IS NULL OR max_discount >= 0),
    CONSTRAINT promotions_percentage_needs_cap CHECK (
        discount_type <> 'percentage' OR max_discount IS NOT NULL
    ),

    -- Minimum ORIGINAL fare for the promotion to apply.
    min_fare              BIGINT                   NOT NULL DEFAULT 0 CHECK (min_fare >= 0),

    -- VehicleCategory values ('Swift', 'Standard', …). Empty array = all
    -- categories. Kept as TEXT[] rather than vehicle_category[] so adding a
    -- category doesn't require rewriting stored campaign rows.
    ride_types            TEXT[]                   NOT NULL DEFAULT '{}',

    valid_from            TIMESTAMPTZ              NOT NULL,
    valid_until           TIMESTAMPTZ              NOT NULL,
    CONSTRAINT promotions_valid_window CHECK (valid_until > valid_from),

    max_total_redemptions INTEGER                  CHECK (max_total_redemptions IS NULL OR max_total_redemptions > 0),
    max_per_rider         INTEGER                  NOT NULL DEFAULT 1 CHECK (max_per_rider > 0),
    first_ride_only       BOOLEAN                  NOT NULL DEFAULT false,

    -- NULL budget_cap = uncapped spend. Strongly discouraged; the admin UI
    -- warns, and an uncapped campaign can only be stopped by pausing it.
    budget_cap            BIGINT                   CHECK (budget_cap IS NULL OR budget_cap >= 0),
    budget_spent          BIGINT                   NOT NULL DEFAULT 0 CHECK (budget_spent >= 0),
    redemption_count      INTEGER                  NOT NULL DEFAULT 0 CHECK (redemption_count >= 0),

    -- Optional service-area restriction, checked with ST_Covers against the
    -- pickup point. PostGIS is already enabled (see pre_init.sql); H3 cells
    -- were considered and rejected — no second geo system for this.
    geo_scope_polygon     GEOGRAPHY(POLYGON, 4326),

    status                promotion_status         NOT NULL DEFAULT 'draft',
    -- Applies with no code entered (e.g. a first-ride offer).
    auto_apply            BOOLEAN                  NOT NULL DEFAULT false,

    -- Forward-compatibility only. v1 allows at most ONE promotion per ride;
    -- the CHECK makes an accidental `true` impossible rather than trusting the
    -- application to keep rejecting it.
    stackable             BOOLEAN                  NOT NULL DEFAULT false
                          CHECK (stackable = false),

    channel               promotion_channel        NOT NULL DEFAULT 'sitwego_app',

    -- Admin who created the campaign (actor id forwarded by the admin BFF).
    created_by            VARCHAR(26)              NOT NULL,
    created_at            TIMESTAMPTZ              NOT NULL DEFAULT NOW(),
    updated_at            TIMESTAMPTZ              NOT NULL DEFAULT NOW()
);

-- Code lookup is the hot path (rider validation + booking). Case-insensitive
-- so a lowercase entry can never create a second campaign shadowing another.
CREATE UNIQUE INDEX idx_promotions_code_upper ON promotions (upper(code));

-- The "what can this rider use right now" scan only ever looks at live rows.
CREATE INDEX idx_promotions_active ON promotions (valid_from, valid_until)
    WHERE status = 'active';

-- Auto-apply candidate selection at booking time.
CREATE INDEX idx_promotions_auto_apply ON promotions (status)
    WHERE auto_apply AND status = 'active';

CREATE INDEX idx_promotions_geo ON promotions USING GIST (geo_scope_polygon);
