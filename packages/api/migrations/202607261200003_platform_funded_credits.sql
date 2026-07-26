-- Ride discounts (promotions) — table 4 of 4: the marketing liability ledger.
--
-- This table is what makes D1/D2 auditable. For every discounted ride:
--
--     rider paid       ride.fare            (final, discounted)
--     driver earned    ride.original_fare   (full)
--     platform owes    amount = original_fare - fare
--
-- The credit is applied against the driver's SUBSCRIPTION balance
-- (subscriptions.amount_due), not the wallet: driver_wallets holds real payout
-- cash (referral rewards), while a promotion credit offsets what the driver
-- owes us. amount_due is allowed to go negative — that is a carry-forward
-- credit which the nightly accrual (update_due_amount) then bills against
-- naturally.
--
-- One row per ride (UNIQUE ride_id): settlement is retried by the reaper and
-- may run twice, so this is the idempotency anchor, matching the convention
-- used by wallet_transactions (reference, reference_id).

CREATE TYPE credit_settlement_state AS ENUM (
    'pending',
    'applied_to_subscription',
    'written_off'
);

CREATE TABLE platform_funded_credits (
    id                VARCHAR(26)              PRIMARY KEY,
    ride_id           VARCHAR(26)              NOT NULL UNIQUE
                      REFERENCES ride(id) ON DELETE CASCADE,
    driver_id         VARCHAR(26)              NOT NULL
                      REFERENCES profile(id) ON DELETE CASCADE,
    promotion_id      VARCHAR(26)              NOT NULL
                      REFERENCES promotions(id),
    redemption_id     VARCHAR(26)              NOT NULL
                      REFERENCES promotion_redemptions(id),

    -- Whole KES, always positive: this is money owed TO the driver.
    amount            BIGINT                   NOT NULL CHECK (amount > 0),

    settlement_state  credit_settlement_state  NOT NULL DEFAULT 'pending',
    -- Reserved for a future invoicing model; there is no invoice table today,
    -- so this stays NULL and settlement is a direct amount_due offset.
    settled_invoice_id VARCHAR(26),

    created_at        TIMESTAMPTZ              NOT NULL DEFAULT NOW(),
    settled_at        TIMESTAMPTZ,

    CONSTRAINT credit_settled_has_timestamp CHECK (
        settlement_state = 'pending' OR settled_at IS NOT NULL
    )
);

-- "What did the platform fund for this driver / this campaign" — the two
-- reporting axes (driver reconciliation, campaign cost).
CREATE INDEX idx_credits_driver ON platform_funded_credits (driver_id);
CREATE INDEX idx_credits_promotion ON platform_funded_credits (promotion_id);
CREATE INDEX idx_credits_pending ON platform_funded_credits (settlement_state)
    WHERE settlement_state = 'pending';
