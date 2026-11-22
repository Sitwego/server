-- no-transaction
-- ^^ MUST be the first line, byte for byte, and this file MUST hold exactly one
-- statement. See 202608211200001_driver_national_id_uniq.sql for why
-- CREATE INDEX CONCURRENTLY needs it.
--
-- Backs the rider half of GET /api/rides/active (find_active_ride), which the
-- rider app calls to recover a ride it lost track of. customer_id was not
-- indexed at all, so without this every call would scan every ride ever
-- requested. Partial, like ride_requests_on_trip_driver_idx which serves the
-- driver half. The predicate must stay identical to RideRequestStatus::ON_TRIP
-- or the planner cannot use it.

CREATE INDEX CONCURRENTLY ride_requests_on_trip_customer_idx
    ON ride_requests (customer_id)
 WHERE request_status IN ('Accepted', 'Arrived', 'Waitingforrider', 'Inprogress');
