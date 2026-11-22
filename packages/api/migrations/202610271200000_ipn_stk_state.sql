-- STK collection becomes a state machine. A row is now written as 'pending'
-- when the prompt is sent, carrying what the server expects to be paid, and
-- the callback may only move it out of 'pending' once. Before this the row
-- was written only after a success callback, so a forged or underpaid
-- callback had nothing to be checked against.
--
-- Additive only: existing rows (all 'success') keep NULLs here.
ALTER TABLE ipn
    ADD COLUMN IF NOT EXISTS subscription_id VARCHAR(26),
    ADD COLUMN IF NOT EXISTS expected_amount DECIMAL(10,2);

-- The initiation de-duplication lookup: a driver's recent pending prompt.
CREATE INDEX IF NOT EXISTS idx_ipn_driver_pending
    ON ipn (driver_id, created_at DESC)
    WHERE payment_status = 'pending';
