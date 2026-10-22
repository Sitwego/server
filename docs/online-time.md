# Driver online time

How long drivers are online, and how that time splits between waiting for work
and handling rides. Code: `src/online_time/` (rules, reports, handler hooks),
`src/db/queries/online_tracking.rs` (transitions), `src/jobs/online_session_reaper.rs`
(staleness and repair). Migration `202610221200000_driver_online_tracking.sql`.

## Model

A **session** runs from the server accepting `go-online` to the server ending
it. Inside it the driver is always in exactly one **activity**:

| Activity | From | Until |
|---|---|---|
| `AVAILABLE` | go-online, ride end | accept, go-offline |
| `TO_PICKUP` | `accept-ride-request` | arrival, start, cancel |
| `WAITING_AT_PICKUP` | `driver/arrived-at-pickup-location` | start, cancel |
| `ON_TRIP` | `create-ride` (trip start) | `end-ride`, cancel |

Engaged = to pickup + waiting + on trip. Each change closes one interval and
opens the next in one transaction under the driver's session row lock. At most
one open session and one open interval per driver (partial unique indexes).

## Rules

- **Server time only**, truncated to whole seconds, stored UTC. Client
  timestamps (`go-online.timestamp`, `arrived_at`) are ignored.
- **Idempotent and forward-only.** A ride's events only move it forward
  (pickup → waiting → trip). Retries, duplicates, and late events for an
  earlier stage are no-ops. A late event can never reach back before the
  interval it closes. A start without an arrival skips waiting.
- **After a ride ends** (completed or cancelled by anyone, Beckn included) the
  driver returns to `AVAILABLE` and the dispatch pool. The exception is a
  driver who tapped go-offline during the ride: the trip stays tracked, and the
  session ends when the ride does, without re-pooling. Cancelled rides keep the
  time already spent in pickup and waiting.
- **Stale sessions.** The reaper runs every 30 s. It advances `last_seen_at`
  from the driver's cached location (`dr::lt::r-{id}.received_at`).
  - `AVAILABLE` with no ping for `ONLINE_SESSION_GRACE_SECS` (default 300):
    the session ends at the last ping (`end_inferred`, `stale_heartbeat`) and
    the driver leaves the pool.
  - On a ride with no ping for 120 s: the interval is flagged
    (`gap_detected_at`). It is never completed or cancelled. Time after
    last ping + 120 s reports as `unknown_secs` until pings resume or the ride
    really ends.
  - Backgrounding is not offline: the native service keeps pinging.
- **Repair.** The reaper closes an interval whose ride status has moved on, and
  opens one for a held ride the hooks missed. Both use the ride's `updated_at`
  and are marked `end_inferred`.
- **Adoption.** A driver who is online by the presence definition (in the pool
  and pinging) but has no session gets one starting now (`reconciled`). This
  covers drivers already online at deploy. Nothing is backfilled;
  `driver_activity_tracking_meta.started_at` marks when tracking began.

## Reports

- `GET /driver/online-session`: the open session, its activity,
  `tracking_status` (`ok` | `unresolved`) and today's summary.
- `GET /driver/time-summary?from=&to=`: Nairobi dates, inclusive, at most 31
  days.
- `GET /admin/drivers/{id}/time-summary` and `GET /admin/drivers/time-summary`:
  internal-token router.

Durations are in seconds, split at **Africa/Nairobi** midnights at read time.
Open spans are measured to `as_of`. `online = available + engaged + unknown`.
`engaged_pct` is null when nothing was online.

Ride counts land on the day the ride **ended**, so a ride can add minutes to
one day and its count to the next.

`quality` is one of:
- `complete`
- `partial`: an inferred end, a past gap, unknown time, or a window that
  starts before tracking
- `unresolved`: a gap open now
- `before_tracking`

## Known limitations

- `Arrived` is still not written to `ride_requests.request_status`. Only the
  tracking tables know about the waiting stage.
- If `go-online` is called during a trip, the driver is still re-pooled (as
  before). Tracking is unaffected.
- Between the reaper's stale close and its pool removal, a driver who goes
  online again in that instant can be removed from the pool. They would have
  to toggle again.
- The app shows the server's figures. Its 1 s tick stops after 120 s without
  a fresh answer, and also stops whenever the server reports `unresolved`.
