-- no-transaction
-- ^^ MUST be the first line, byte for byte, and this file MUST hold exactly one
-- statement. See 202608211200001_driver_national_id_uniq.sql for why
-- CREATE INDEX CONCURRENTLY needs it.
--
-- Backs on_trip_driver_ids, which the admin overview polls every 30s.
-- ride_requests only grows and request_status was unindexed, so that read
-- scanned every ride ever requested to find the handful in flight. Partial,
-- so the index holds only those rows. The predicate must stay identical to
-- RideRequestStatus::ON_TRIP or the planner cannot use it.

CREATE INDEX CONCURRENTLY ride_requests_on_trip_driver_idx
    ON ride_requests (driver_id)
 WHERE request_status IN ('Accepted', 'Arrived', 'Waitingforrider', 'Inprogress');
