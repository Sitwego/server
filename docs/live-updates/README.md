# Ride display snapshots (Android Live Updates)

What the rider app shows on Android notification surfaces while a ride is
active: the stage, the ETA and the driver. The backend produces one
self-contained **snapshot** per change; the app orders them by revision and
draws the notification itself.

Code: `packages/api/src/ride_display/` (`mod.rs` contract and arithmetic,
`store.rs` the revision row, `dispatch.rs` the push, `publish.rs` the hooks,
`http.rs` the read endpoint) and `jobs/ride_display_reaper.rs`.

## Data flow

```
driver app ── POST update-location ──► process_ride_coordinates (existing)
                                          │  stores the fix (existing)
                                          └─► publish::tracking_tick ── coalesced ──┐
ride handlers (existing, after their commit)                                        │
  accept · arrived · start · add stop · end · cancel ─► publish::lifecycle ─────────┤
reaper (every 10 s): missed status, owed delivery ─► publish::repair ───────────────┤
                                                                                    ▼
                         store::claim  (revision + status, one statement, Postgres)
                                                                                    ▼
                         build()  ── ride info and last fix already cached in Redis
                                                                                    ▼
          ┌────────────────────────────┬──────────────────────────────────────────────┐
          ▼                            ▼                                              ▼
 FCM data message via Gorush    Redis pub/sub                          GET /api/rides/display
 (rider's registered token)     `ride_display_snapshot_channel`        (rider's own, on demand)
```

Nothing here ingests GPS or changes ride state. The inputs are
`ride_requests.request_status`, the `RideInfo` cached at accept (routed legs
and their OSRM durations) and the driver's last stored fix.

## Stages

| `ride_requests.request_status` | Arrived tap | `stage` | `phase` | Rider sees |
|---|---|---|---|---|
| `New` (ride has a display row) | – | `matching` | `null` | nothing; driver removed |
| `Accepted` | no | `driver_arriving` | `pickup` | "Driver arriving", pickup ETA, vehicle |
| `Accepted` | yes | `driver_arrived` | `pickup` | "Your driver is here" |
| `Arrived`, `Waitingforrider` | – | `driver_arrived` | `pickup` | "Your driver is here" |
| `Inprogress` | – | `on_trip` | `destination` | "On your way", destination ETA |
| `Completed`, `Canceled`, `Expired`, `Failed` | – | `ended` | `null` | notification removed (`terminal: true`) |

The arrived tap (`POST driver-arrived`) does not change `request_status`, so
its server time is kept in `ride_display_state.driver_arrived_at`.

A driver who cancels ends the ride (`Canceled`); the rider books again and
gets a new ride id. There is no reassignment within a ride today. If one is
added, `assignment_id` changes with the driver and the app replaces the whole
snapshot, so the previous driver cannot stay visible.

## Contract (schema 1)

```json
{
  "schema_version": 1,
  "event_id": "01KA2J6Y3N8Q4T7V9X0B2D4F6H",
  "ride_id": "01KA2HZX5R1M3P5S7U9W1Y3A5C",
  "rider_id": "01K7QF2C4E6G8J0L2N4Q6S8U0W",
  "revision": 7,
  "ride_created_at": 1794560700000,
  "state": "Accepted",
  "stage": "driver_arriving",
  "phase": "pickup",
  "terminal": false,
  "end_reason": null,
  "assignment_id": "01K5M1N3P5R7T9V1X3Z5B7D9F1",
  "server_updated_at": 1794561000000,
  "location_observed_at": 1794560996000,
  "eta_calculated_at": 1794561000000,
  "estimated_arrival_at": 1794561296000,
  "remaining_distance_m": 1668,
  "progress": { "fraction": 0.5, "basis": "route_distance" },
  "driver": { "name": "David K.", "vehicle": "White Toyota Vitz", "plate": "KDA 123A" },
  "eta_fresh_until": 1794561086000,
  "expires_at": 1794561900000
}
```

A terminal snapshot:

```json
{
  "schema_version": 1, "event_id": "01KA2K…", "ride_id": "01KA2HZX…",
  "rider_id": "01K7QF2C…", "revision": 31, "ride_created_at": 1794560700000,
  "state": "Completed", "stage": "ended", "phase": null, "terminal": true,
  "end_reason": "completed", "assignment_id": null,
  "server_updated_at": 1794562800000, "location_observed_at": null,
  "eta_calculated_at": null, "estimated_arrival_at": null,
  "remaining_distance_m": null, "progress": null, "driver": null,
  "eta_fresh_until": null, "expires_at": 1794562800000
}
```

- **Times** are UTC epoch milliseconds from the API server's clock. None comes
  from a device.
- **Distances** are metres. `progress.fraction` is 0.0–1.0 of the current
  phase, to three decimals.
- **`null` means not known**, never zero. No ETA: the app shows "Updating
  ETA". No progress: no bar.
- **`revision`** increases by one per snapshot of a ride, in Postgres, in the
  statement that reads the status. It is the only thing a client may order
  by. Push, the pub/sub channel and the endpoint all carry the same number.
- **`ride_created_at`** orders rides against each other, so a late snapshot of
  an earlier ride cannot replace the current one.
- **`progress.basis`**: `route_distance` (along the routed leg),
  `direct_distance` (straight line against the routed length; pickup leg
  only, when its geometry was not cached), `phase_complete` (driver at
  pickup). Progress restarts at the phase change and whenever the leg is
  re-routed (a stop is added).
- **`driver`** carries first name and last initial, colour/make/model and the
  plate. No phone number, pickup code or address is ever in a snapshot.
- **Size**: about 700 bytes; the FCM data limit is 4096. A test fails above
  1500.
- **Compatibility**: fields are only ever added under schema 1, and apps
  ignore fields they do not know. A change that would be shown wrongly by an
  older app bumps `schema_version`; apps drop a version they do not know.
  Builds from before this feature never receive snapshots at all
  (`LIVE_UPDATE_MIN_VERSION_CUSTOMER`).

### ETA and progress

No new routing calls. The driver's last fix is projected onto the leg routed
at offer/accept time (`polyline_2` to the pickup, `polyline` to the
destination) and

```
eta_seconds = routed OSRM duration of the leg × (distance left ÷ leg length)
```

There is no ETA (`null`) when the last fix is older than 60 s, the driver is
more than 150 m off the routed leg, or the leg has no routed duration. The
figure moves only when the driver does; it is never counted down by a timer.

## Delivery

### Push

FCM **data-only** message through Gorush to `profile.device_token` of the
ride's rider (`ride_requests.customer_id`). No topics, no client-supplied
recipient.

```json
{
  "notifications": [{
    "tokens": ["<rider device token>"],
    "platform": 2,
    "priority": "high",
    "data": {
      "swg_msg": "ride_display",
      "v": "1",
      "snapshot": "{\"schema_version\":1,\"event_id\":\"01KA2J…\",…}"
    },
    "android": { "collapse_key": "swg_ride_display", "ttl": "900s" }
  }]
}
```

There is no `title`, `message` or `data.type`: the app renders the
notification itself, and rider builds before this feature turn any data
message with a `type` into a tray notification.

| Snapshot | Priority | TTL |
|---|---|---|
| ride ended (`terminal`) | high | 6 h |
| stage change (accept, arrived, start, stop added, repair) | high | 15 min |
| routine ETA, moved ≥ `LIVE_UPDATE_URGENT_DELTA_SECS` since the last high-priority push | high | one heartbeat |
| routine ETA, heartbeat | normal | one heartbeat |

One collapse key for all of a rider's snapshots: while the device is offline
FCM keeps only the newest, which is all a self-contained snapshot needs.

Not sent when: the feature is off, the rider has no token, the rider's device
is iOS, or the rider's app version is below
`LIVE_UPDATE_MIN_VERSION_CUSTOMER` (empty means nobody).

### Coalescing

Per ride, in Redis (`ride::display::tick::{ride_id}`), checked on every stored
fix at the cost of one GET:

- at most one routine push per `LIVE_UPDATE_MIN_INTERVAL_SECS` (20);
- only when the ETA moved ≥ `LIVE_UPDATE_ETA_DELTA_SECS` (30), appeared or
  disappeared;
- otherwise one per `LIVE_UPDATE_HEARTBEAT_SECS` (120) while fixes arrive, so
  a ride standing in traffic does not expire on the device.

These are starting values to tune against real load and FCM behaviour, not
delivery guarantees.

### Realtime

Every snapshot is also published on Redis pub/sub
`ride_display_snapshot_channel` for the notification service to forward on
the rider's stream. **That service does not forward it yet** (its proto has
no snapshot message). Until it does, the app treats the existing realtime
ride events as triggers: an end or cancel removes the notification at once,
any other stage event makes it read `GET /api/rides/display`.

### Recovery read

`GET /api/rides/display` (rider's bearer token, rate-limited like other user
routes):

```json
{ "enabled": true, "render_enabled": true, "server_time": 1794561000123, "snapshot": { … } }
```

`snapshot: null` means the caller has no ride to show and the app clears its
state. The ride is found from the caller's identity; there is no ride id to
guess. Each read takes a new revision, so its answer orders correctly
against pushes in flight.

The app may send `x-live-update-stats: accepted_push=12,drop_duplicate=3`;
it is logged as `ride_display_client_stats` (names and numbers only).

## Reliability

- **Terminal is final.** `store::claim` refuses a ride whose row is
  `terminal`. A late tick, a retry or a status moved back can never produce
  an active snapshot after the terminal one.
- **A missed hook is repaired.** The hooks run after the status commit and
  can be lost to a crash. Every 10 s the reaper compares
  `ride_display_state.seen_status` with `ride_requests.request_status` and
  republishes any ride that differs.
- **An owed delivery is retried.** Stage and terminal snapshots set
  `must_deliver_revision`. If Gorush cannot be reached the reaper retries
  with backoff (5 s doubling) up to `LIVE_UPDATE_MAX_DISPATCH_ATTEMPTS` (5),
  then logs `ride_display_dispatch_abandoned`. A retry always sends the
  ride's **current** state under a new revision, never the stale one; a
  terminal snapshot is resent under the revision it already holds.
- **Routine snapshots are never retried.** The next one replaces them.
- "Delivered" means Gorush accepted it. Gorush's own FCM retries
  (`android.max_retry`) and FCM's delivery are outside this ledger.

Known gaps, unchanged by this feature: there is no rider logout endpoint, so
a signed-out device keeps its token until another sign-in replaces it (the
app drops snapshots for any account but the signed-in one). Tokens FCM reports
as gone are removed only when Gorush runs in sync mode: see "Push tokens" in
`docs/driver-standby/README.md`.

## Configuration

| Env | Default | |
|---|---|---|
| `LIVE_UPDATES_ENABLED` | `false` | Kill switch. Off: nothing generated or pushed, reaper not scheduled, endpoint answers `enabled: false` and apps clear. |
| `LIVE_UPDATE_RENDER_ENABLED` | `true` | Mobile kill switch: snapshots still flow, apps are told not to render. |
| `LIVE_UPDATE_MIN_VERSION_CUSTOMER` | empty | Oldest rider app that gets pushes. Empty: nobody. |
| `LIVE_UPDATE_ETA_DELTA_SECS` | `30` | |
| `LIVE_UPDATE_MIN_INTERVAL_SECS` | `20` | |
| `LIVE_UPDATE_HEARTBEAT_SECS` | `120` | Also the TTL of routine pushes. |
| `LIVE_UPDATE_URGENT_DELTA_SECS` | `120` | |
| `LIVE_UPDATE_URGENT_MIN_INTERVAL_SECS` | `60` | |
| `LIVE_UPDATE_MAX_DISPATCH_ATTEMPTS` | `5` | |

Fixed in code (`Tunables::default`): fix max age 60 s, ETA fresh for 90 s
after its fix, display lifetime 15 min without a newer snapshot, off-route
150 m.

## Logs to watch

All carry `tag=`; none carries a token, a coordinate or a name.

| Tag | Meaning |
|---|---|
| `ride_display_generated` | a snapshot was built (`cause`, `stage`, `has_eta`) |
| `ride_display_dispatched` | handed to Gorush (`urgency`) |
| `ride_display_dispatch_failed` | Gorush unreachable; `owed=true` will be retried |
| `ride_display_dispatch_abandoned` | retries exhausted (alert on this) |
| `ride_display_generation_failed` | build failed; reaper repairs |
| `ride_display_reaper` (warn) | repaired N rides: a hook or push was missed |
| `ride_display_client_stats` | app counters: accepted, dropped, rendered, promotion, stale cleanup, recovery failures, snapshot age |

## Rollout

1. Deploy with `LIVE_UPDATES_ENABLED` unset. The migration
   (`202611131200000_ride_display_state.sql`) adds one table; nothing reads
   it.
2. Ship the rider app build that renders snapshots.
3. Set `LIVE_UPDATES_ENABLED=true` and `LIVE_UPDATE_MIN_VERSION_CUSTOMER` to
   that build's version.
4. Watch `ride_display_dispatch_failed`/`_abandoned`, the reaper's repair
   count and `ride_display_client_stats`.

Rollback, fastest first: `LIVE_UPDATE_RENDER_ENABLED=false` (apps hide on
their next read), `LIVE_UPDATES_ENABLED=false` (pushes stop; notifications
already showing expire within 15 minutes or on the app's next read),
`LIVE_UPDATE_MIN_VERSION_CUSTOMER=` (pushes stop, endpoint still answers).
The table can stay; `rollback/202611131200000_ride_display_state_rollback.sql`
drops it.
