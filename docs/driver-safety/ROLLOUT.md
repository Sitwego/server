# Driver safety rollout and rollback

Covers the driver SOS and reports, the rider safety fixes, the admin desk, and route deviations. Code: backend branch `feat/driver-safety`, the dashboard (`sitwego-admin`), the driver app (`mobility-captain`) and the rider app (`mobility-customer`). As of 2026-11-26 none of it is committed or deployed.

Each stage is shipped dark and switched on separately, so any stage can stop without undoing the one before.

## 0. Before anything ships

These are decisions, not code. Stages 4 to 8 wait for them.

| Needed | Who | Blocks |
|---|---|---|
| A **response owner**: the person accountable for the desk | Ops lead | Send SOS (enforced: the switch refuses without it) |
| **Staffed hours**, Nairobi time, per day | Ops lead | Send SOS (enforced) |
| **On-call rota**: at least one person per tier 1, 2 and 3, each with an answered test page in the last 7 days | Safety lead | Rider go-live and Send SOS (enforced) |
| **Emergency numbers rung and confirmed** (999, 112, 911 by default) | Safety lead | The driver app shows the server's numbers only once they are marked verified; until then it uses its built-in ones |
| **A paging route that reaches Kenyan phones**: voice through Twilio works today. SMS needs Africa's Talking (`SAFETY_SMS_PROVIDER=africastalking`, `AT_USERNAME`, `AT_API_KEY`), as Twilio has no Kenyan SMS route on this account | Engineering | SMS pages; voice-only paging works without it (`SAFETY_PAGE_CHANNELS=call`) |
| **Retention sign-off** by the DPO: 90 days for positions, 24 months for cases | DPO | The deletion job only (stage 9); everything else can ship |
| **MFA on dashboard admin accounts** with safety roles | Engineering | Should block stage 3: these accounts can see phone numbers and positions |

## 1. Backend (dark)

**Pre-checks**
1. Resolve rider incidents left open, or on-call is paged about them every 5 minutes once the paging hardening runs:
   ```sql
   SELECT id, status, opened_at FROM safety_incidents
   WHERE status NOT IN ('watching', 'resolved') AND NOT is_drill;
   ```
2. On production data, check the duplicate national ID that stops the older migration `202608211200001` at start-up, if it has not run there yet.
3. `cargo test -p api`, `./lint.sh api`, and `packages/api/tests/driver_safety_smoke.py` against a scratch Postgres and Redis. All pass on the branch.

**Migrations** (run at start, additive, an older build ignores them):

| Migration | Adds | Manual rollback (destroys data) |
|---|---|---|
| `202611241200000_safety_paging_hardening` | re-page and stall timings, answered test pages | `rollback/202611241200000_…` |
| `202611241300000_safety_cases` | driver cases, events, statements, positions; driver settings on `safety_config` | `rollback/202611241300000_…` |
| `202611261200000_ride_route_deviations` | route deviations | `rollback/202611261200000_…` |
| `202611261300000_trip_shares` | share links (token hashes only) | `rollback/202611261300000_…` |

**Environment**

| Variable | Set to | Why |
|---|---|---|
| `SAFETY_INCIDENTS_ENABLED` | `true` | the master switch; driver routes answer 404 without it |
| `SAFETY_ADMIN_URL` | the dashboard's public URL | the link in every page; readiness refuses localhost |
| `SAFETY_PAGE_CHANNELS` | `call` now, `call,sms` once SMS works | |
| `SAFETY_SMS_PROVIDER`, `AT_USERNAME`, `AT_API_KEY`, `SAFETY_SMS_SENDER_ID` | when SMS is added | |
| `SAFETY_RETENTION_ENABLED` | `false` | deletes data; stage 9 |
| `ROUTE_DEVIATION_ENABLED` | `false` | stage 8 |
| `TRIP_SHARE_ENABLED` | `false` | stage 8b |
| `SAFETY_TWILIO_API_BASE` | unset | ignored outside dev and test anyway |

Deployed, nothing changes for anyone: `driver_sos_enabled` and `driver_reports_enabled` start false, so `/api/driver/safety/config` says neither is available, and no released app calls these routes.

**Check after deploy**
- The log shows `Route deviation sweep scheduled` and the safety escalator scheduled, and no `tag="safety"` errors.
- `GET /api/driver/safety/config` with a driver token: 200, both `false`.
- `GET /admin/safety/driver-readiness` lists what is missing (owner, hours, rota).

**Roll back:** redeploy the previous image. Leave the migrations: the old build does not read the new tables and columns. Run a rollback SQL only to remove the data for good.

## 2. Dashboard permissions (Supabase)

Apply `supabase/migrations/20261124120000_safety_case_permissions.sql` **before** the dashboard build. It adds `safety.reveal` (phone numbers and exact positions on request) and `safety.lead` (re-open, legal hold, metrics), and the `safety_lead` role. Without it an agent can open an SOS and not call anyone.

Then give people roles: `safety_agent` for the desk, `safety_lead` for whoever runs it.

**Roll back:** delete the new `access_matrix` rows and the role. Harmless to leave.

## 3. Dashboard

Deploy `sitwego-admin` with `CORE_ADMIN_URL` and `ADMIN_INTERNAL_TOKEN` pointing at the backend's admin listener.

**Check:** as a `safety_lead`, open Safety and see Riders, Drivers and Off route; settings shows the rota and driver settings; a test page from settings rings the phone and shows "answered" within a minute.

**Roll back:** redeploy the previous build.

## 4. Set up the desk

In Safety, then Rota & settings:
1. Add the rota and send each person a test page. They must **answer** it.
2. Set the response owner, staffed hours, and whether out-of-hours SOS pages (default yes).
3. Ring the emergency numbers, then mark them verified.
4. Settings must show no list of problems for riders or drivers (the same as `GET /admin/safety/readiness` and `/driver-readiness` returning none).

## 5. Drill

Run the drill in RUNBOOK.md end to end, with the desk, on production, with a test driver account, before any real driver can press SOS. It must reach a person on tier 1, and fall through to tier 2 when tier 1 does not answer.

## 6. Apps

**Rider app** (any time after stage 1): the safety alert fixes (queued alerts, pings, after-trip entry) ship in a normal release. Nothing to switch.

**Driver app:** ship the build with Remote Config `DRIVER_SAFETY_ENABLED` false. Even with the flag off, every driver gets emergency calling that works offline, from the signed-out screen, the offline screen and the trip. Finish the driver app's own "Not tested" list first (release build signed in, real push, TalkBack, the owner's hand checks).

**Roll back:** apps cannot be pulled back quickly. Use the switches in stage 7.

## 7. Switch on, in steps

1. Dashboard: turn on **reports** (`driver_reports_enabled`).
2. Dashboard: turn on **Send SOS** (`driver_sos_enabled`). Refused until stage 4 is complete.
3. Remote Config `DRIVER_SAFETY_ENABLED`: test drivers first, then about 10% of drivers for a week, then everyone.

Watch, daily at first: the response metrics (time to acknowledge, pages answered, cases per 1000 trips), the `tag="safety"` errors, and the desk's own view of false alarms.

**Roll back, fastest first:**
- Turn **Send SOS** or **reports** off in the dashboard. The app then says "Not available now. Call instead." Emergency calling stays. SOS presses already queued on phones are still accepted and paged.
- Remote Config `DRIVER_SAFETY_ENABLED` false: SOS and reports disappear from the app at its next launch.
- Rider go-live (`enabled`) off is separate and affects riders only.

## 8. Route deviations

Once the dashboard is live: set `ROUTE_DEVIATION_ENABLED=true` and restart. Riders on a trip whose driver stays more than 200 m off the planned route for over a minute are told, at most twice a trip. Nobody is paged.

Watch the Off route tab for a week. If most deviations are harmless detours, raise `ROUTE_DEVIATION_OFF_M` or `ROUTE_DEVIATION_CONFIRM_SECS` (restart needed; no release).

**Roll back:** `ROUTE_DEVIATION_ENABLED=false` and restart. The minute sweep keeps closing what is open.

## 8b. Share my trip

Needs migration `202611261300000_trip_shares` (in stage 1) and a driver app build with the Share trip button. Then set `TRIP_SHARE_ENABLED=true` (and `TRIP_SHARE_BASE_URL` if the page should not be served from `ORIGIN`), and restart. `/api/driver/safety/config` then says `share_available: true`, and the app shows the button.

**Check:**
- Make a link from a test driver's live trip and open it in a phone browser: the stage, progress and ETA show.
- End the trip: the page says "This link has ended" within 15 s.
- The edge proxy must send `X-Forwarded-For`. The page's per-IP limit refuses requests without it, as the sign-in routes already do.

**Roll back:** `TRIP_SHARE_ENABLED=false` and restart. Every link stops working at once, and the app hides the button.

## 9. Retention

After the DPO signs off the periods in `safety_config`: `SAFETY_RETENTION_ENABLED=true`. Runs daily at 03:30 Nairobi time. Positions go first, then whole cases and deviations; anything on legal hold or still open stays. **It cannot be undone**: take a backup first and read the first night's log line (`Deleted safety data past retention`).

**Roll back:** set it false. What was deleted stays deleted.

## Dependencies

| Depends on | For | If it fails |
|---|---|---|
| Twilio voice (caller ID on the account the VM uses) | paging calls and test pages | pages fail; the case shows the failure and keeps re-paging; the dashboard alarm still sounds |
| Africa's Talking (optional) | paging SMS | voice only |
| AWS KMS | encrypting report text and notes | ordinary reports with text get 500 and the app retries; urgent ones open the case with `text_pending` and the app re-sends the text |
| Gorush push | the driver's "update" push, the rider's route deviation push | best effort; the apps poll |
| Postgres, Redis | everything | as for the rest of the API |
| Supabase (dashboard sign-in, permissions, audit) | the desk | the desk cannot sign in; paging still runs |
| Firebase Remote Config | `DRIVER_SAFETY_ENABLED` | the app keeps its last values; calling never depends on it |
| The phone's dialler | emergency calls | the app shows the number to dial by hand |
| The edge proxy's `X-Forwarded-For` | the share page's per-IP limit | the page and its updates are refused (400) |

## Known limits

- No one is called by the server. "Called police" is something an agent records after doing it; nothing claims dispatch.
- A drill case cannot be created from the product: see RUNBOOK.md for the workaround.
- Readiness is checked when a switch is turned on, not afterwards. If test pages lapse later, nothing turns off: the weekly routine in RUNBOOK.md covers it.
- The `delayed` mark on a case describes its first press. A later live press pages normally, but the "arrived late" label stays.
- The location endpoint logs every incoming fix with its exact position (older code, not this work). Remove before relying on the "no positions in logs" rule.
- Route deviation times come from the phone's clock, and positions are only as good as its GPS (fixes over 50 m are ignored).
