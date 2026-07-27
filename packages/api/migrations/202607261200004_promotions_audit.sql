-- Ride discounts (promotions) — admin audit trail.
--
-- Every admin mutation of a campaign or a redemption writes one row here with
-- the actor, the action and the before/after state. The admin BFF authenticates
-- the human and keeps its own audit log, but the core must be able to answer
-- "who paused this campaign / who reversed this redemption" from its own data —
-- the BFF is a separate service with a separate database.
--
-- The actor is the id the BFF forwards in `X-Acting-Admin`; it is stored as free
-- text (not an FK) because admin users live in the BFF, not here.

CREATE TABLE promotions_audit (
    id             VARCHAR(26)  PRIMARY KEY,
    actor          TEXT         NOT NULL,
    -- e.g. 'promotion.create', 'promotion.activate', 'redemption.reverse'.
    action         TEXT         NOT NULL,
    promotion_id   VARCHAR(26)  REFERENCES promotions(id) ON DELETE SET NULL,
    redemption_id  VARCHAR(26)  REFERENCES promotion_redemptions(id) ON DELETE SET NULL,
    -- Full row state either side of the change; NULL `before` means a create.
    before_state   JSONB,
    after_state    JSONB,
    -- Mandatory for reversals, optional elsewhere.
    reason         TEXT,
    created_at     TIMESTAMPTZ  NOT NULL DEFAULT NOW(),

    CONSTRAINT audit_targets_something CHECK (
        promotion_id IS NOT NULL OR redemption_id IS NOT NULL
    )
);

CREATE INDEX idx_promotions_audit_promotion ON promotions_audit (promotion_id, created_at DESC);
CREATE INDEX idx_promotions_audit_actor ON promotions_audit (actor, created_at DESC);
