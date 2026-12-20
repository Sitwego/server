# Driver Standby

A driver who is off shift can ask to be told when riders need one in the areas
and hours they chose. Code: `packages/api/src/standby/` (rules),
`src/db/queries/standby.rs` (storage), `src/api/driver_standby.rs` (routes),
`src/api/admin/standby_areas.rs` (areas), `src/standby/alerts.rs` and
`src/db/queries/standby_alerts.rs` (whom to alert). Migrations
`202612201300000_driver_standby.sql` and `202612201400000_standby_alerts.sql`.

**Built:** areas, preferences, consent rules, push token upkeep, choosing whom
to alert (dry run).
**Not built:** sending anything, the driver app's screens, the admin report.

## Rules

| What happens | Standby |
|---|---|
| Driver turns it on in the app | on |
| Driver ends a shift with **Standby** (`/go-offline?standby=true`) | on, if areas and hours are saved and they may work |
| Driver ends a shift with **Go Offline** (`/go-offline`), any older build | off |
| Driver goes online | off |
| Connection lost, crash, admin eviction | unchanged, so off after a shift |
| Logout | unchanged, but the push token is dropped, so nothing can be sent |

- Areas and hours survive all of these.
- It can't be turned on during a shift, or by a driver who isn't activated or
  whose plan is suspended, whatever `DRIVER_ELIGIBILITY_ENFORCED` says. Before
  a pilot, run the census in `docs/driver-eligibility.md`: subscriptions older
  than the `is_plan_active` column read as suspended.
- Nobody is opted in by the migration.

## Configuration

| Env | Default | |
|---|---|---|
| `DRIVER_STANDBY_ENABLED` | `false` | Off: the driver routes answer 404 and every shift ends offline. Saved choices are kept. |
| `DRIVER_STANDBY_ALERTS` | `off` | `dry_run` records whom an alert would go to. There is no live mode yet. Needs the switch above and `DISPATCH_SUPPLY_WAIT_ENABLED`. |
| `DRIVER_STANDBY_ALERT_BATCH` | `2` | Drivers per batch. |
| `DRIVER_STANDBY_SECOND_BATCH_SECS` | `15` | When the second and last batch is due. |
| `DRIVER_STANDBY_MIN_SECS_LEFT` | `20` | No alert with less of the search left. |
| `DRIVER_STANDBY_COOLDOWN_MINS` | `240` | Between two alerts to one driver. |
| `DRIVER_STANDBY_DAILY_CAP` | `2` | Alerts to one driver per Nairobi day. |

## Whom to alert

Dispatch raises a shortage when a confirmed request has nobody left to offer to
and the rider can still wait, and again 15 seconds later if that is still so.
A request that ends, is cancelled or finds a driver raises nothing more.
Estimates never do, and neither do Beckn bookings, which don't wait. Dispatch
only starts the check; the work runs in its own task.

Each check finds the active areas holding the pickup and takes the drivers on
Standby for them, those alerted longest ago first and at random among equals. A
driver is left out for the first of these that applies:

`may_not_work`, `other_vehicle`, `online`, `on_trip`, `out_of_hours`,
`unreachable` (no push token, or the phone hasn't said it shows notifications),
`declined` (this request), `already_alerted` (for this request), `daily_cap`,
`cooldown`.

Until an app build sends `notifications_enabled`, every driver is
`unreachable`.

A rider who books again within 10 minutes of a request that alerted drivers
alerts nobody more (`repeat`).

### Reading the dry run

Every check is a row in `standby_checks`, and every driver it chose one in
`standby_alerts`. A dry run keeps its own cooldowns and daily limits, so it
behaves like the real thing without using up anyone's real alerts. Rows are
deleted after 90 days.

```sql
-- What happened to requests that found nobody, by day and area.
SELECT (c.checked_at AT TIME ZONE 'Africa/Nairobi')::date AS day,
       COALESCE(a.name, '(outside areas)') AS area, c.outcome,
       COUNT(DISTINCT c.request_id) AS requests
FROM standby_checks c LEFT JOIN standby_areas a ON a.id = c.area_id
WHERE c.batch = 1
GROUP BY 1, 2, 3 ORDER BY 1 DESC, 4 DESC;

-- Why drivers on Standby were left out.
SELECT r.key AS reason, SUM(r.value::int) AS times
FROM standby_checks c, jsonb_each_text(c.held_back) r
GROUP BY 1 ORDER BY 2 DESC;
```

## Driver routes

`GET /driver/standby`

```json
{
  "enabled": true,
  "version": 3,
  "areas": [{ "id": "01M…", "name": "Lusigeti", "selected": true }],
  "hours": [{ "days": [5, 6], "start": "20:00", "end": "02:00" }],
  "next_window": { "starts_at": "…", "ends_at": "…", "active": false },
  "vehicle_categories": ["Bike"],
  "push": { "registered": true, "permission": true },
  "show_intro": false,
  "blocked_reason": null
}
```

- Hours are Nairobi time. Days run from 1 (Monday) to 7 (Sunday) and name the
  day the hours start. An `end` before `start` runs into the next day; `00:00`
  is the midnight that ends the day.
- `enabled` is the driver's choice, not a promise that alerts arrive. Say
  alerts are active only when `push.registered` is true and `push.permission`
  is not false.

`PUT /driver/standby` takes `version`, `enabled`, `area_ids` and `hours`,
replaces all of them, and returns the same object. Repeating a request is
harmless. Errors: 400 unusable areas or hours, 403 may not work, 409 changed
elsewhere (read again) or on shift.

`POST /driver/standby/dismiss-intro` answers 204.

## Admin routes

`GET` and `POST /admin/standby/areas`, `PUT /admin/standby/areas/{id}`, with
`name`, `lat`, `lon`, `radius_m` (200 to 20000) and `active`. Retire an area
with `active: false`: drivers who chose it keep it, and nobody new can.

## Push tokens

These apply to every push, with the switch on or off:

- Registering a phone (`PUT /api/profile/device-info`) takes its token away
  from any other account.
- Driver logout drops the token.
- The app may send `notifications_enabled` with the token. Absent means
  unknown.
- A token FCM reports as gone is dropped. **This needs Gorush in sync mode**
  (`core.sync: true`). Without it Gorush answers before it has tried, and dead
  tokens stay as they do today.

## Rollback

Set `DRIVER_STANDBY_ALERTS=off` to stop the checks, or
`DRIVER_STANDBY_ENABLED=false` to stop everything, and restart. To remove the
tables, run `rollback/202612201400000_standby_alerts_rollback.sql` and then
`rollback/202612201300000_driver_standby_rollback.sql`. The second deletes every
saved choice.
