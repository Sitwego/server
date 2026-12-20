# Driver Standby

A driver who is off shift can ask to be told when riders need one in the areas
and hours they chose. Code: `packages/api/src/standby/` (rules),
`src/db/queries/standby.rs` (storage), `src/api/driver_standby.rs` (routes),
`src/api/admin/standby_areas.rs` (areas). Migration
`202612201300000_driver_standby.sql`.

**Built:** areas, preferences, consent rules, push token upkeep.
**Not built:** choosing whom to alert and sending anything.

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

Set `DRIVER_STANDBY_ENABLED=false` and restart. To remove the tables and every
saved choice, see `rollback/202612201300000_driver_standby_rollback.sql`.
