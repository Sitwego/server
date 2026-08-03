-- Ride discounts — let the audit trail outlive what it audits.
--
-- `promotions_audit` shipped with two contradictory rules:
--
--   promotion_id  ... REFERENCES promotions(id) ON DELETE SET NULL
--   CHECK (promotion_id IS NOT NULL OR redemption_id IS NOT NULL)
--
-- Every campaign-level audit row (promotion.create / update / activate /
-- pause) has a NULL redemption_id. Deleting the campaign fires ON DELETE SET
-- NULL, which tries to null the only non-NULL target column, and the CHECK
-- then rejects the resulting row — so the DELETE fails outright:
--
--   ERROR: new row for relation "promotions_audit" violates check constraint
--          "audit_targets_something"
--
-- The net effect was that a campaign became undeletable the moment anyone
-- touched it, and the ON DELETE SET NULL that was meant to preserve history
-- could never actually fire.
--
-- The fix is to drop both foreign keys and keep the ids as plain text. That
-- matches the reasoning already applied to `actor` in the original migration:
-- an audit row records what happened, and must not be rewritten — or made
-- undeletable — by the later lifecycle of its subject. Keeping a dangling id
-- is the correct outcome for an audit trail; the row still says which campaign
-- the action was against, even after that campaign is gone.
--
-- The CHECK stays: an audit row that names no target at all is still a bug.

ALTER TABLE promotions_audit
    DROP CONSTRAINT IF EXISTS promotions_audit_promotion_id_fkey,
    DROP CONSTRAINT IF EXISTS promotions_audit_redemption_id_fkey;

-- The columns are no longer foreign keys, so the lookups the admin UI does
-- ("show me this campaign's history") need their own index.
CREATE INDEX IF NOT EXISTS idx_promotions_audit_redemption
    ON promotions_audit (redemption_id, created_at DESC)
    WHERE redemption_id IS NOT NULL;
