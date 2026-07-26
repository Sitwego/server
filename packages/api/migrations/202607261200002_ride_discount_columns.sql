-- Ride discounts (promotions) — table 3 of 4: fare columns on `ride`.
--
-- MAPPING (deliberate, see docs/promotions.md):
--   ride.fare        stays "the amount charged to the RIDER". On a discounted
--                    ride it becomes the FINAL (post-discount) fare at
--                    settlement. Nothing that reads it for a rider-facing
--                    surface has to change.
--   original_fare    the pre-discount fare — what the DRIVER earns. NULL on an
--                    undiscounted ride, where fare is already the full amount.
--   discount_amount  original_fare - fare. Always 0 on an undiscounted ride.
--
-- Every driver-facing read (earnings, receipts, driver push copy) must use
-- COALESCE(original_fare, fare). That is invariant D1 — a driver is never paid
-- less because a rider used a promotion.
--
-- Columns are NUMERIC to match the existing fare columns on this table; the
-- promotions tables themselves use BIGINT whole KES and convert at the
-- boundary.

ALTER TABLE ride
    ADD COLUMN original_fare   NUMERIC(10, 2),
    ADD COLUMN discount_amount NUMERIC(10, 2) NOT NULL DEFAULT 0,
    ADD COLUMN promotion_id    VARCHAR(26) REFERENCES promotions(id);

-- Conservation (D2): a discounted ride must state a consistent triple.
ALTER TABLE ride
    ADD CONSTRAINT ride_discount_conservation CHECK (
        (original_fare IS NULL AND discount_amount = 0)
        OR (original_fare IS NOT NULL AND fare IS NOT NULL
            AND discount_amount >= 0
            AND original_fare = fare + discount_amount)
    );

-- Never a negative charge (D8).
ALTER TABLE ride
    ADD CONSTRAINT ride_fare_non_negative CHECK (fare IS NULL OR fare >= 0);

-- Campaign attribution reporting.
CREATE INDEX idx_ride_promotion_id ON ride (promotion_id)
    WHERE promotion_id IS NOT NULL;
