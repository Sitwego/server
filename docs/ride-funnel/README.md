# Ride funnel

Searched → requested → accepted → completed, counted in distinct deliberate
searches. Code: `packages/api/src/ride_funnel/`, storage in
`src/db/queries/ride_funnel.rs`, migration `202611201200000_ride_funnel.sql`.

## Definitions

| Stage | Recorded when | Where |
|---|---|---|
| Searched | First `/ride-fair-estimation` call carrying a new `search_id` from an authenticated rider with valid pickup/destination points. Searches that return no vehicles count too. | `ride_searches` (PK = search id; `INSERT … ON CONFLICT` dedupes) |
| Requested | `/send-ride-request` registered the request (a 409 resend records nothing). Linked to the search only if it belongs to the caller. | `ride_booking_attempts` |
| Accepted | First accept, written in the same SERIALIZABLE transaction as `ride_requests → Accepted`. Never cleared by a later cancel. | `ride_booking_attempts.accepted_at` |
| Completed | `complete_ride`, same transaction. | `end_state = 'completed'` |

The rider app makes the `search_id` (UUIDv7) when the rider taps **Confirm
Location** or **Book again**, once per visit to that screen (a double tap is
ignored). It sends the same id on estimate retries and re-renders, and on the
booking. One estimate call prices Cab, Tuk Tuk and Boda together. The server's
`search_req_id` is minted per estimate call, so it can't serve as the search
id.

A search with several booking attempts (resent after "no drivers" or after
cancelling the search) counts once per stage. It is classified by its decisive
attempt: a completed one, else an accepted one, else the newest.

## Report

`GET /admin/reports/ride-funnel?from=YYYY-MM-DD&to=YYYY-MM-DD&rider_id=…&as_of=RFC3339`
(private admin plane). In the BFF it is `reports.rideFunnel`, behind the
permission `reports.funnel.read`, on the page `/reports/funnel`.

- The cohort is searches created in `[local_midnight(from), local_midnight(to+1))`,
  where midnight is Africa/Nairobi time. The query uses UTC with an inclusive
  start and an exclusive end. A period covers at most 92 days.
- Milestones count up to `cutoff` (`as_of`, or now), including those after the
  window ends. The response returns `cutoff`.
- Rates are percentages to one decimal place, and `null` when the denominator
  is 0.
- `searches_without_request` and `requests_without_completion` count
  **searches**. `booking_attempts` counts **attempts** and includes per-attempt
  end reasons (dispatch result or cancel reason). Don't add the two together.
- "Dispatch outcome not recorded" covers an attempt left open for more than
  15 minutes, for example after a restart mid-dispatch.

## Coverage

- Nothing is backfilled. No earlier record ties a booking to an estimate, and
  bookings that never reached a driver left no row at all.
- `coverage.tracking_started_at` is the time the migration ran.
  `first_search_at` is the first search from an app build that sends
  `search_id`. Older builds aren't counted as searches. Their bookings appear
  only as `unattributed_booking_attempts`.

## Where riders find no vehicles

A search whose outcome is `no_availability` keeps its pickup rounded to two
decimals (about 1 km) in `unserved_lat` / `unserved_lon`; every other search
has neither. The estimate prices only categories with a driver within 4 km, so
these riders never got as far as booking. Recorded from migration
`202612201200000` on. Busiest areas over the last 14 days:

```sql
SELECT unserved_lat, unserved_lon, COUNT(*) AS searches,
       COUNT(DISTINCT rider_id) AS riders
FROM ride_searches
WHERE unserved_lat IS NOT NULL AND created_at >= NOW() - INTERVAL '14 days'
GROUP BY 1, 2 ORDER BY searches DESC LIMIT 20;
```

The vehicle the rider wanted is not known: they were shown none to choose from.

## Verify for one rider

1. In the app, confirm a trip, wait for the options, and book.
   ```sql
   SELECT * FROM ride_searches WHERE rider_id = '<rider>' ORDER BY created_at DESC LIMIT 5;
   SELECT * FROM ride_booking_attempts WHERE rider_id = '<rider>' ORDER BY requested_at DESC LIMIT 5;
   ```
   You should see one search row, with `calls` ≥ 1 and `outcome = options_returned`,
   and one attempt row with the same `search_id`.
2. Have a driver accept, then complete the ride. `accepted_at` and
   `end_state = completed` should be set.
3. Call the report for that rider and day:
   ```
   curl -H "X-Internal-Token: $ADMIN_INTERNAL_TOKEN" \
     "http://127.0.0.1:8091/admin/reports/ride-funnel?from=2026-11-20&to=2026-11-20&rider_id=<rider>"
   ```
   Expect `stages` 1/1/1/1 and `rates.overall` 100.0.

Tests: `tests/ride_funnel.rs` (needs a migrated Postgres in `TEST_DATABASE_URL`)
and the unit tests in `src/ride_funnel/`.
