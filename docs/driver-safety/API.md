# Driver safety API

Contract as built on branch `feat/driver-safety` (2026-11-26). Three parts: the driver app (`/api/driver/safety/*`), the admin plane (`/admin/safety/*`, reached only through the dashboard BFF), and the rider push for route deviations.

## Driver app

Base URL: the app's normal `API_BASE_URL`. Auth: `Authorization: Bearer <token>`; the driver is the token's `sub`. JSON, snake_case. Times are RFC 3339 **with an offset or Z**. Every route answers 404 `Not found` while `SAFETY_INCIDENTS_ENABLED` is off.

Error bodies are **plain text**, not JSON, except 429.

### Common fields of a submission

These are **flat**: they sit at the top level of the body, next to the endpoint's own fields. There is no nested `envelope`.

| Field | | |
|---|---|---|
| `submission_id` | UUID, required | One per press or form. The same id again returns the same case and writes nothing |
| `triggered_at` | time, required | When the driver acted, by the phone's clock. Never changes |
| `sent_at` | time, required | This attempt, by the same clock. Set afresh each time |
| `attempts` | integer, default 0 | Failed attempts before this one |
| `location` | object or null | `{lat, lng, accuracy_m?, sampled_at?}` |

The server trusts only **differences** between these times, so a wrong phone clock is fine as long as all three come from it. If more than 120 s passed between trigger and send, the case is `delayed`. An impossible position is dropped and does not fail the request.

`location.lat`/`lng` are numbers. Send `sampled_at` only if it is the real sample time; leave it out if unknown. Never substitute the current time.

### POST /api/driver/safety/sos

Common fields plus `ride_id` (optional). Smallest valid body:

```json
{ "submission_id": "0193a5b0-7c1e-7000-8000-000000000001",
  "triggered_at": "2026-11-25T10:00:00.000Z",
  "sent_at": "2026-11-25T10:00:01.000Z" }
```

Returns a **MyCase**. Not rate limited. Accepted even when `sos_available` is false, so an SOS queued earlier still arrives. A `ride_id` that is not the driver's is ignored, not refused. With no `ride_id`, a live (not delayed) SOS is attached to the current trip by the server.

A driver has **one open SOS**. A new `submission_id` while one is open returns that same case. If the driver had said "I'm safe", a new press clears that, puts the case back to `new` and pages again.

### POST /api/driver/safety/reports

Common fields plus:

| Field | |
|---|---|
| `category` | required: `harassment`, `threat`, `crash`, `unsafe_pickup_dropoff`, `identity_vehicle_mismatch`, `other` |
| `urgent` | boolean, default false: "I need help now" |
| `text` | optional, up to 4000 characters after trimming |
| `ride_id` | optional, but must be one of this driver's trips |

Returns **MyCase plus `text_pending`**. `text_pending: true` means the case was opened but the text was **not** stored: send the text again through `/details`. `threat` and `crash` are treated as urgent whatever `urgent` says. Every new `submission_id` opens a new case.

### POST /api/driver/safety/cases/{case_id}/details

Common fields plus `text` (required, 1 to 4000 characters). Flat, as above. Returns MyCase. Works on resolved cases too. After 100 submissions on one case, further ones return 200 and are **not** stored.

### POST /api/driver/safety/cases/{case_id}/location

`{ "sent_at": time, "location": {lat, lng, accuracy_m?, sampled_at?} }`. Returns **204**, no body. Stored only while the case is an open SOS; otherwise 204 and ignored. 400 for an impossible position. 120 per minute.

### POST /api/driver/safety/cases/{case_id}/safe

Optional body `{"submission_id": uuid}`: the SOS it answers. Returns MyCase. Safe to repeat. It records that the driver says they are safe; it does **not** close the case or stop paging. If a newer SOS is already on the case it is ignored: 200 with `driver_safe_at: null`.

### GET

| Path | Returns |
|---|---|
| `/api/driver/safety/cases` | MyCase[], newest first, at most 50 |
| `/api/driver/safety/cases/{case_id}` | MyCase |
| `/api/driver/safety/trips` | last 30 days, cancelled included: `[{ride_id, status, pickup, dropoff, updated_at}]` (`pickup` and `dropoff` may be null) |
| `/api/driver/safety/config` | below |

### MyCase

```json
{ "case_id": "01j9zq3x7k2m4n6p8r0t1v3x5z", "reference": "SW-ABC123",
  "kind": "sos", "category": "sos", "status": "new", "ride_id": null,
  "triggered_at": "2026-11-25T10:00:00Z", "received_at": "2026-11-25T10:00:01Z",
  "delayed": false, "acknowledged_at": null, "assigned_name": null,
  "driver_safe_at": null, "resolved_at": null }
```

`kind`: `sos` or `report`. `status`: `new`, `acknowledged`, `investigating`, `resolved`. A case can go back to `new`, with `acknowledged_at` null again, so always show the latest answer. `assigned_name` is a first name and appears only after an acknowledgement. Show the reference as given; do not build it. Ignore fields you do not know.

### Config

```json
{ "sos_available": false, "reports_available": false, "share_available": false,
  "emergency_numbers": [{ "label": "Police", "number": "999" }],
  "numbers_verified": false, "support_line": null,
  "coverage": { "configured": false, "staffed_now": null, "hours": null,
    "timezone": "Africa/Nairobi", "response_owner": null,
    "pages_out_of_hours": true } }
```

`hours`: `{"mon": [["06:00","22:00"]]}`, keys `mon` to `sun`, Nairobi time. `"24:00"` ends a day. Several entries in a day are allowed. A missing day is not staffed. `staffed_now` is null when hours are not configured. The labels and numbers above are examples.

### Answers and what to do

| Answer | Meaning | Do |
|---|---|---|
| 200 with `case_id` | stored | remove from the queue, show Received |
| 200 without a valid case | proxy or captive portal | treat as a failure, keep queued |
| no answer, timeout, network error | unknown: it **may** have been stored | keep, retry with the same `submission_id` |
| 401 | not signed in, expired, or session ended | keep until that driver signs in. `x-expired-token: true` already triggers the app's logout |
| 403 `Drivers only` | the account is not a driver | Couldn't send; keep it, offer calling |
| 404 `Not found`, or an empty body | feature off or server not updated yet | keep queued, retry slowly, **never** drop |
| 404 `Ride not found` (reports) | not this driver's trip | Couldn't send; let the driver send it without the trip |
| 404 `Case not found` | not this driver's case | Couldn't send; keep the text so it can be copied or sent as a new report |
| 400, 413, 415, 422 | malformed | Couldn't send; keep it, log the status only. This is a bug |
| 408, 409, 425 | try again | retry |
| 429 | too many: JSON with `retry_after_seconds`, and a `Retry-After` header | wait that long, then retry |
| 5xx | temporary (500 on a report often means encryption is down) | retry |

Limits per driver per minute: reports and details 20 together with the app's other "expensive" calls; GETs and `/safe` 60 together with the app's other calls; `/location` 120; `/sos` none.

### Push

When an agent takes the case: title `SitWeGo`, message `You have an update. Open the app to see it.`, data `{ "category": "safety_case", "case_id": "…" }`. Android `channel_id` is `sitwego-updates`; there is no `click_action`. Best effort: never rely on it, poll too.

## Admin plane

Served on the separate admin listener (`ADMIN_BIND_ADDR:ADMIN_PORT`), never on the public port. Every call needs `x-internal-token: $ADMIN_INTERNAL_TOKEN`. Every change also needs `x-acting-admin: <admin id>`, which lands on the case's timeline; without it the answer is 400. The dashboard BFF signs the admin in, checks the permission named below, audits, and is the only caller.

### Driver cases

| Method and path | Body | Permission in the BFF |
|---|---|---|
| `GET /admin/safety/cases?live=&status=&kind=&severity=&include_drills=&limit=` | | `safety.read` |
| `GET /admin/safety/cases/{id}` | case, events, statements (decrypted), `area` rounded to about 1 km | `safety.read` |
| `GET /admin/safety/cases/metrics?from=&to=` | | `safety.lead` |
| `POST …/{id}/ack` | `{display_name?}`: the first name the driver sees. First ack of a round pushes the driver | `safety.act` |
| `POST …/{id}/assign` | `{admin_id, display_name?}` | `safety.act` |
| `POST …/{id}/investigate` | | `safety.act` |
| `POST …/{id}/note` | `{text}` (encrypted at rest) | `safety.act` |
| `POST …/{id}/action` | `{kind, reference?}`, kind `called_driver`, `called_rider`, `called_police`, `notified_contact` | `safety.act` |
| `POST …/{id}/escalate` | `{reason}`: next level, and that tier is told | `safety.act` |
| `POST …/{id}/resolve` | `{outcome, summary, police_reference?}` | `safety.act` |
| `POST …/{id}/reopen` | | `safety.lead` |
| `POST …/{id}/hold` | `{on}`: legal hold, kept past retention | `safety.lead` |
| `POST …/{id}/reveal` | `{what}`: `driver_phone`, `rider_phone` or `location` (exact). Recorded before it is shown | `safety.reveal` |

Outcomes: `driver_safe`, `police_involved`, `medical`, `action_taken`, `no_action`, `false_alarm`, `other`. A closed case answers 409 to a second resolve.

### Settings and readiness (shared with rider incidents)

| Method and path | What |
|---|---|
| `GET/PUT /admin/safety/config` | rider go-live (`enabled`), escalation timings. `enabled: true` is refused (409) while readiness has problems |
| `GET /admin/safety/readiness` | rota problems: each tier needs an active person with a test page **answered** in the last 7 days; `SAFETY_ADMIN_URL` must not be localhost |
| `GET/POST /admin/safety/oncall`, `PATCH /admin/safety/oncall/{id}` | the rota: name, E.164 phone, tier 1 to 3, active |
| `POST /admin/safety/test-page` | `{oncall_id}`: a test call and SMS to one person |
| `PUT /admin/safety/driver-settings` | `driver_sos_enabled`, `driver_reports_enabled`, `response_owner`, `staffed_hours`, `page_out_of_hours`, `delayed_sos_page_max_s`, `high_ack_after_s`, `standard_ack_after_s`, `emergency_numbers`, `numbers_verified`, retention days. Turning SOS on is refused (409) without an owner, staffed hours and a ready rota |
| `GET /admin/safety/driver-readiness` | what still blocks Send SOS |

### Route deviations

| Method and path | Returns |
|---|---|
| `GET /admin/safety/route-deviations?open=&limit=` | going on first, then newest; `limit` 1 to 500, default 100 |
| `GET /admin/safety/route-deviations/ride/{ride_id}` | one trip's, oldest first |

Each row: `id, ride_id, driver_id, driver_name, customer_id, ride_status` (now), `started_at, confirmed_at, last_off_at, ended_at, end_reason` (`back_on_route` or `ride_ended`), `max_distance_m, duration_s, rider_notified_at`, and `start_area_*` / `max_area_*` rounded to 2 decimals (about 1 km; null after retention). Read only. BFF permission `safety.read`.

## Rider push: route deviation

Sent once per deviation, at most `ROUTE_DEVIATION_MAX_RIDER_NOTICES` (2) per trip. Title `Your trip has left the planned route`, message `If anything feels wrong, open your trip and press SOS.`, data `{"type": "safety", "ride_id": "…"}`, Android channel `safety`, high priority, no `click_action`. The rider app (any build with the `safety` channel) opens the trip map, where the SOS button is.
## Share my trip

The driver sends a link to someone they trust. The person opening it sees the trip's stage, its progress, a rounded ETA and how old the last position is. No map, no names, no plate, nothing about the rider. All routes answer 404 `Not found` while `TRIP_SHARE_ENABLED` is off, and `/api/driver/safety/config` then has `share_available: false`.

### POST /api/driver/safety/shares

Optional body `{"ride_id": "…"}`; no body, `{}` or an unreadable body means the driver's current trip. The trip must be the driver's and live (`Accepted`, `Arrived`, `Waitingforrider`, `Inprogress`).

```json
{ "share_id": "01m8cgah23cq588hm02bky6bdz",
  "url": "https://backend-api.sitwego.com/share#<64 hex characters>",
  "expires_at": "2026-11-26T22:01:45Z" }
```

The `url` holds the token and is returned **once**: hand it to the phone's share sheet and do not store, log or send it to analytics. Keep only `share_id`. Expiry is set by the server (4 hours, `TRIP_SHARE_MAX_SECS`) and never extended.

| Answer | Meaning |
|---|---|
| 200 | made |
| 404 `No live trip to share` | not the driver's trip, or the trip is not live |
| 409 | the trip already has the most live links (5): stop one first |
| 404 `Not found` | sharing is switched off |

Rate limit: the "expensive" bucket (20 per minute with reports).

### GET /api/driver/safety/shares

The driver's links that still work, newest first: `[{share_id, ride_id, created_at, expires_at, views, last_viewed_at}]`. Never the token.

### DELETE /api/driver/safety/shares/{share_id}

204, also when the link was already over, so a retry is safe. 404 for a link that is not the driver's.

### Ends by itself

A link stops working at once when the trip is completed or cancelled, when the trip is given to another driver, when the driver stops it, or at its expiry. Nothing else is needed from the app; a sweep also removes ended links from the list within a minute.

### The viewer (public, no sign-in)

`GET /share` serves one static page, the same for every link; it reads the token from after `#` (never sent to a server) and calls `POST /api/share/view` with `{"token": "…"}` every 15 s:

```json
{ "stage": "on_trip", "progress": 0.45, "eta_minutes": 7,
  "updated_seconds_ago": 12, "expires_at": "2026-11-26T22:01:45Z" }
```

`stage`: `heading_to_pickup`, `at_pickup`, `on_trip`. `progress` (of the current leg, steps of 5%), `eta_minutes` (shown only while fresh) and `updated_seconds_ago` may be null. Unknown, expired, stopped and ended links all answer the same 404 `{"ended": true}`. Responses are `no-store`, `no-referrer` and `noindex`; the page allows only same-origin script and style. Rate limit: 30 per minute per IP.
