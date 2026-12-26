-- The vehicle categories the driver's app says they accept, out of those
-- assigned to them. Kept only on the phone before this, so Standby alerted
-- drivers for categories dispatch would never offer them. NULL: not reported
-- (older builds), so every assigned category counts.

ALTER TABLE driver_standby ADD COLUMN accepted_categories TEXT[];
