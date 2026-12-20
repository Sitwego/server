-- Where riders search and find no vehicles. Set only while a search's outcome
-- is `no_availability`, as the pickup rounded to two decimals (about 1 km), so
-- unmet demand can be placed without storing where a rider was standing. See
-- `ride_funnel::PickupArea`.
--
-- Nothing is backfilled: earlier searches did not record a pickup.

ALTER TABLE ride_searches
    ADD COLUMN unserved_lat NUMERIC(5, 2),
    ADD COLUMN unserved_lon NUMERIC(5, 2),
    ADD CONSTRAINT ride_searches_unserved_area_check CHECK (
        (unserved_lat IS NULL) = (unserved_lon IS NULL)
        AND (unserved_lat IS NULL OR outcome = 'no_availability')
    );
