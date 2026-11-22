# Ride funnel: live test on devices

The rider app runs on the Android emulator and the driver app on a phone
connected over USB. Both reach the local backend through the usual ngrok
tunnel (`API_BASE_URL` / `EXPO_PUBLIC_API_BASE_URL_DEV` in each app's `.env`).

## 1. Servers (WSL)

Start these as usual: Postgres, Redis, OSRM (`ke-osrm` container),
`notif_test`, the ngrok tunnel, and the admin dashboard if you want to view
the report there.

Only the API is different: run the **funnel build**. Start it from the main
folder so it reads the `.env` there.

```bash
# build once (already built on 2026-11-22; rebuild after any change)
cd ~/sit-we-go/backend_api/.claude/worktrees/ride-funnel && cargo build -p api

cd ~/sit-we-go/backend_api
APP_ENV=dev ./.claude/worktrees/ride-funnel/target/debug/api 2>&1 | tee ~/funnel-live.log
```

- On startup this applies migration `202611201200000_ride_funnel` to the dev
  database `sit_we_go`. To undo it, run
  `packages/api/rollback/202611201200000_ride_funnel_rollback.sql` from the
  funnel worktree.
- This is the funnel branch, so it doesn't include the cancel fix or the main
  tree's uncommitted `ride_display` work.

## 2. Apps (Windows PowerShell)

Both apps use Metro port 8081 by default, so give the driver app 8082.

```powershell
adb devices          # emulator id (e.g. emulator-5554) and the phone's serial

# Rider app on the emulator. Its JavaScript sends search_id.
cd C:\mobility-customer
npx expo run:android --variant devDebug --device emulator-5554 --port 8081

# Driver app on the phone (second PowerShell window)
cd C:\mobility-captain
npx expo run:android --device <phone-serial> --port 8082
```

If both dev builds are already installed, it's enough to start Metro with
`npx expo start --dev-client --port 8081` (and `--port 8082`) and reload.
The rider app's funnel change is JavaScript only.

## 3. Scenarios

Sign the driver in and put them online near the pickup point.

| # | Rider (emulator) | Driver (phone) | Expected in the funnel |
|---|---|---|---|
| 1 | Confirm Location (double-tap it), wait for options, Book | Accept → Arrived → Start (OTP) → End | Searched, requested, accepted, completed. One search despite the double tap. |
| 2 | Confirm Location, see the options, back out | — | Searched only: "options shown, rider didn't book" |
| 3 | Confirm, Book, then cancel while it searches for a driver | Let the offer time out, don't accept | Cancelled before acceptance, by the rider |
| 4 | Confirm, Book | Accept, then cancel the ride | Cancelled after acceptance, by the driver |
| 5 | Confirm, Book | Go **offline** before the rider books | Dispatch ended without acceptance (can take a few minutes) |

### Check the first search arrived

Run this after scenario 1's first Confirm Location:

```bash
cd ~/sit-we-go/backend_api
DB="$(grep ^DATABASE_URL .env | cut -d= -f2- | tr -d '"' | sed 's/?schema=public//')"
psql "$DB" -c "select id, rider_id, calls, outcome, options_count, created_at
               from ride_searches order by created_at desc limit 5"
```

No row means the emulator isn't running the updated rider JavaScript. Reload
Metro and try again.

## 4. The report

```bash
cd ~/sit-we-go/backend_api && export $(grep ^ADMIN_INTERNAL_TOKEN .env | tr -d '"')
D=$(TZ=Africa/Nairobi date +%F)
curl -s -H "X-Internal-Token: $ADMIN_INTERNAL_TOKEN" \
  "http://127.0.0.1:8091/admin/reports/ride-funnel?from=$D&to=$D&rider_id=<rider-id>" | jq
```

You can also view it in the dashboard at `/reports/funnel`. Run
`supabase/migrations/20261120120000_funnel_report_permission.sql` in the
dashboard's Supabase first.

Expected after all five scenarios, filtered to the test rider:

| Field | Expected |
|---|---|
| `stages` | searched 5, requested 4, accepted 2, completed 1 |
| `rates` | search→request 80.0, request→acceptance 50.0, acceptance→completion 50.0, overall 20.0 |
| `searches_without_request.options_returned` | 1 |
| `requests_without_completion.dispatch_ended_without_acceptance` | 1 |
| `requests_without_completion.cancelled_before_acceptance` | total 1, customer 1 |
| `requests_without_completion.cancelled_after_acceptance` | total 1, driver 1 |

Raw rows for one rider:

```bash
psql "$DB" -c "select search_id, ride_id, requested_at, accepted_at, end_state,
                      end_detail, cancelled_by
               from ride_booking_attempts where rider_id = '<rider-id>'
               order by requested_at"
```

## If a number is off

Send the report JSON and `~/funnel-live.log`. Useful log searches:

```bash
grep -E "ride_funnel|ride_cancel_outcome" ~/funnel-live.log | tail -50
```
