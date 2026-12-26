# Driver Standby

A driver who is off shift can ask to be told when riders need one in the areas
and hours they chose. Code: `packages/api/src/standby/` (rules),
`src/db/queries/standby.rs` (storage), `src/api/driver_standby.rs` (routes),
`src/api/admin/standby_areas.rs` (areas), `src/standby/alerts.rs` and
`src/db/queries/standby_alerts.rs` (whom to alert, and sending),
`src/api/admin/standby_report.rs` (report and the stop switch). Migrations
`202612201300000_driver_standby.sql`, `202612201400000_standby_alerts.sql` and
`202612211200000_standby_live_alerts.sql`,
`202612221200000_standby_accepted_categories.sql` and
`202612251200000_standby_area_shapes.sql`. Area shapes for Nairobi are built
from ward boundaries by `areas/make_areas_sql.py` (see Areas as shapes).

The driver app's side is `src/lib/standby/`, `src/components/standby/` and
`StandbyScreen.tsx`; the admin app's is the Standby page.

An alert is an invitation to go online. It isn't an offer, reserves nothing,
and changes nothing for the driver until they confirm in the app and the usual
way online succeeds. Ordinary dispatch then decides who gets the request.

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
- Once online, a driver alerted for a request is offered it however far they
  are from the pickup, within dispatch's 20 km search: their own pickup distance
  (`max_ride_radius_km`, 2 km when unset) would otherwise drop them, since the
  area they chose can be much wider. Other requests keep that limit.
- The app sends the phone's last known position the moment it goes online, so
  dispatch sees the driver before the first GPS fix (which can take a minute).

## Configuration

| Env | Default | |
|---|---|---|
| `DRIVER_STANDBY_ENABLED` | `false` | Off: the driver routes answer 404 and every shift ends offline. Saved choices are kept. |
| `DRIVER_STANDBY_ALERTS` | `off` | `dry_run` records whom an alert would go to. `live` sends it. Needs the switch above and `DISPATCH_SUPPLY_WAIT_ENABLED`. |
| `DRIVER_STANDBY_BOOKING_ENABLED` | `false` | Riders whose app can explain it may book a vehicle nobody is online for, if an alert could go out for it now. Only does anything while alerts are live and not stopped. |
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

Each check finds the active areas holding the pickup (inside its shape if it
has one, else within its circle) and takes the drivers on
Standby for them, those alerted longest ago first and at random among equals. A
driver is left out for the first of these that applies:

`may_not_work`, `other_vehicle` (not assigned, or not accepted on their
phone: see below), `online`, `on_trip`, `out_of_hours`,
`unreachable` (no push token, or the phone hasn't said it shows notifications),
`declined` (this request), `already_alerted` (for this request), `daily_cap`,
`cooldown`.

Dispatch offers a driver only the categories their app sends with location
updates (`vc`), which the driver picks under Vehicle and categories. The app
sends the same list as a `vc` header when a shift ends (`/go-offline`), when
Standby is saved, and on `PUT /driver/standby/categories` when the choice
changes; it is kept in `driver_standby.accepted_categories`. Standby alerts,
and riders' Standby-only categories, use those of the driver's assigned
categories. Until a build sends it, every assigned category counts.

Until an app build sends `notifications_enabled`, every driver is
`unreachable`.

Drivers alerted for a request keep their quota if the alert was withdrawn or
failed: only one that went out, or may have, counts.

A rider who books again within 10 minutes of a request that alerted drivers
alerts nobody more (`repeat`).

### Sending

Right before each send the driver is looked at again (still on Standby, hours,
approval, vehicle, no trip, push token) and so is the request (still searching,
still nobody offered to, enough time left). What became of the alert is in
`standby_alerts.result`:

| | |
|---|---|
| `accepted` | The provider took it. It doesn't say the phone showed it. |
| `failed` | It didn't go out: `provider_unreachable` (after 3 tries), `provider_refused`, `token_gone`, `recheck`, `record`. |
| `unknown` | The provider never answered. It may have gone out, so it isn't sent again. |
| `withdrawn` | Something changed first: `paused`, `search_over`, `too_late`, `opted_out`, `online`, and so on. |
| empty | A dry run, or the server stopped in between. Never picked up later. |

The push names the vehicle and the area, and carries only the alert's id and
when it ends. It expires within 30 seconds, uses its own Android channel
(`standby-alerts`), and never looks like a ride offer.

### Stopping alerts

The Standby page's **Stop alerts** (`PUT /admin/standby/alerts`
`{"paused": true}`) takes effect before the next send on every server, with no
restart. Requests are still recorded, as a dry run.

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

`GET /driver/standby/alerts/{id}` says where an alert the driver was sent
stands, and `POST …/{id}/open` also notes that they looked:

```json
{ "id": "01M…", "state": "open", "expires_at": "…", "area_name": "Lusigeti",
  "vehicle_name": "Boda", "online": false, "standby": true }
```

`state` is `open`, `taken` or `closed`. `online` and `standby` are the driver's
own state now, so the app never has to guess it. 404 for anyone else's alert.

## Admin routes

`GET` and `POST /admin/standby/areas`, `PUT /admin/standby/areas/{id}`, with
`name`, `lat`, `lon`, `radius_m` (200 to 20000) and `active`. Retire an area
with `active: false`: drivers who chose it keep it, and nobody new can. A
listed area has `shaped: true` when it was loaded as a shape; saving it changes
only `name` and `active`.

## Areas as shapes

An area can be a drawn shape instead of a circle: one ward, or several
constituencies joined. When `standby_areas.shape` is set it alone decides which
pickups the area covers; `lat`, `lon` and `radius_m` then hold a point inside it
and the distance to its farthest edge (capped at 20 km), only as a summary.

`areas/nairobi.json` lists the Nairobi areas agreed on 2026-12-25: the ten wards
of Kikuyu and Kabete constituencies one by one, and thirteen zones of whole
constituencies elsewhere, all trimmed to 40 km from the CBD.
`areas/make_areas_sql.py` turns it into SQL, using the IEBC ward table
(`data/wards.json`) from the kenya-buildings project:

```
python3 docs/driver-standby/areas/make_areas_sql.py PATH/TO/wards.json > areas.sql
psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f areas.sql
```

PostGIS joins each area's wards, trims them, and inserts or replaces areas by
name (any letter case), keeping an existing area's id and `active`. New areas
are inactive unless the script is given `--active`, so switch them on in the
admin app once checked. It prints each area's size. The boundaries are IEBC's
2012 wards, published through OCHA's Humanitarian Data Exchange: credit the
source, and load again after a boundary review. Neighbouring areas overlap by
up to about 1 km² where simplified ward edges cross; a driver in both still
gets one alert.

`GET /admin/reports/standby?from&to&area_id&vehicle_category` counts each
request once, live and dry-run apart, by Nairobi date. "Accepted by an alerted
driver" is not proof the alert caused it.

`GET /admin/standby/invitation-audience` counts approved drivers who have been
offline for a week and never answered the Standby question. SitWeGo records no
consent to messages like an invitation, so nothing here sends one.

The admin app needs `standby.read` and `standby.write`
(`20261221120000_standby_permissions.sql` in its repository).

## Turning it on

1. Run the migrations, with every switch at its default.
2. Release the driver app, then the rider app. Set Gorush to sync mode.
3. Add the areas on the Standby page.
4. `DISPATCH_SUPPLY_WAIT_ENABLED=true`, `DRIVER_STANDBY_ENABLED=true`,
   `DRIVER_STANDBY_ALERTS=dry_run`. Read the report for a week.
5. `DRIVER_STANDBY_ALERTS=live`, watching `failed`, `unknown` and opt-outs.
6. `DRIVER_STANDBY_BOOKING_ENABLED=true`. Until then riders can only request
   what someone is online for, so a shortage arises only when those drivers
   decline, go offline or are taken first.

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

**Stop alerts** on the Standby page is the fastest. Set
`DRIVER_STANDBY_ALERTS=off` to stop the checks too, or
`DRIVER_STANDBY_ENABLED=false` to stop everything, and restart. To remove the
tables, stop servers that have this code, then run, in this order:

1. `rollback/202612251200000_standby_area_shapes_rollback.sql` (deactivate
   shaped areas first: without the shape they fall back to rough circles)
2. `rollback/202612221200000_standby_accepted_categories_rollback.sql`
3. `rollback/202612211200000_standby_live_alerts_rollback.sql`
4. `rollback/202612201400000_standby_alerts_rollback.sql`
5. `rollback/202612201300000_driver_standby_rollback.sql`, which deletes every
   saved choice.
