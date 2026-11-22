# Ride cancel/accept race: mobile apps report

What the rider app (`mobility-customer`) and driver app (`mobility-captain`)
now do with the backend's cancel/accept race fix, and what the backend still
needs to change. Written 2026-11-08. Nothing in either app is committed or
released yet.

None of the app changes have run on a device or against a real backend. The
fix isn't deployed and no local backend was available, so the apps were tested
against mocks using response bodies we made up. The apps decide by **HTTP
status only**. The body is read only for the 403 message, with a fallback if
it can't be read.

## What the backend needs to do

1. **Version gate `RIDE_REQUEST_CANCELLED`.** Send it only to the driver app
   version that ships this work. Current driver builds don't check `category`
   at all (see "Old driver apps" below). They would show an empty "KES 0"
   popup or crash. The app already reports `app_version` (driver app
   `useUserApi.ts:74`).
2. **Keep acks separate.** The cancel uses the same `id` as the offer, and the
   app acks by `id`. An ack for the offer must not count as an ack for the
   cancel, and redelivery or deduplication must not merge the two messages.
3. **Reused ride IDs.** If the same ride ID can be offered to a driver again,
   a late cancel could close the new offer. Either never reuse ride IDs, or add
   a field to the cancel that identifies the specific offer.
4. **Don't send the cancel over FCM.** Only the gRPC stream can show or close
   the popup. If offers also go out by push, the tray notification stays after
   a cancel.
5. **Add an "active ride" endpoint.** If every accept resend fails, the driver
   may have won a ride the app doesn't know about. The rider has the same gap
   after a 409 if they tap "Close". Neither app has a call to restore an active
   ride, and one endpoint would fix both.
6. **Confirm the offer category.** The driver app now shows a popup only for
   `NEW_RIDE_AVAILABLE`. That value came from the task brief and doesn't
   appear in the old app code. If the backend sends something else, every
   offer gets dropped.
7. **Check data from past accepts.** The driver app's accept request
   (`useRideApi.ts:73`) sent the pickup's longitude as the destination's. This
   is now fixed in the app. If the backend uses the `to` point from accepts
   (routes, fares), results may change, and rides already stored from accepts
   keep the wrong destination longitude.

## Responses the apps rely on

### Rider: `POST /api/rider-cancel-ride-request/{ride_id}`

| Status | App behaviour |
|---|---|
| 200 | Leaves the search screen, as before. Repeat cancels are fine |
| 409 | Tells the rider a driver accepted just before they cancelled, refetches through the ride polling query and moves to the driver-on-the-way screen |
| 401 or other 4xx | Shows an error and leaves the search. No retry |
| 5xx or no connection | Stays on the search screen with an error so the rider can cancel again |

- While the cancel is in flight the sheet shows "Cancelling..." and polling
  keeps running, so a 409 can recover.
- If the ride hasn't loaded 20s after a 409, the rider gets "Try again" and
  "Close".
- **Question for the backend:** an expired login probably also returns 401.
  That rider would leave the search while the ride is still live. Can expired
  auth and "not this rider's request" be told apart?
- The search never calls `POST /api/cancel-ride`. That needs a ride ID from an
  accepted ride, so it's only used after a driver accepts.

### Driver: accept

| Status | App behaviour |
|---|---|
| 200 | Gets the ride |
| 410 | Closes the popup and clears the offer. Doesn't blame the rider |
| 403 | Closes the popup and shows the server's message from the body |
| 500 | Keeps the popup up so the driver can tap again while the timer runs |
| No response | Resends, up to 3 attempts in total, within the 20s offer plus the 15s grace period |

- The accept timeout is now 20s (it was 100s).
- The popup shows "Accepting..." and blocks double taps.

### Driver: `RIDE_REQUEST_CANCELLED` on the gRPC stream

| Situation | App behaviour |
|---|---|
| Matches the offer on screen | Closes the popup and says the rider cancelled |
| Different ride | Ignored |
| Arrives during an accept | The accept's response decides |
| Popup already closed | Ignored |
| App in background | Closes the overlay. Handled in native code, so it works without JS |
| Process killed | No stream, so nothing arrives |

"The rider cancelled" only appears when this message actually arrives. A skip
or timer end now also closes the overlay card.

## Old driver apps and unknown categories

Checked on `main` (0.0.72) and the current branch (0.0.79). There are no
release tags, so we don't know which build is live. Neither the native code
nor the JS checks `category`, so a cancel message is treated as an offer:

| Situation on an old build | Result |
|---|---|
| App in background | Empty popup with sound: "KES 0", "Standard". `main` shows it in the foreground too |
| Popup showing a newer offer | Its contents and the stored offer are replaced with zeros |
| JS running, ride isn't the current offer | `TypeError`, which should crash a release build |
| Same ride as the current in-app offer | Ignored, popup stays up |
| Replayed from storage after restart | Error is caught, no crash |

These results come from reading the code. They weren't reproduced on a device.

## Testing

| Check | Rider | Driver |
|---|---|---|
| Jest | 174 pass (28 new) | 351 pass (64 new) |
| Native | No changes | Debug Java compile passes |

Tests ran real axios against a local mock server for rider 200, 409 and 401,
and driver 200, 410, 500 and 403. Race orderings (409 vs ride update, slow
accepts, popup cancel cases) were simulated without HTTP. Screens, the native
overlay and sound, and anything against the real backend are untested.

To test against a local backend:

1. **Rider 409:** cancel during a search after a driver accepted. The rider
   should land on the driver screen once, whichever of the poll or the 409
   arrives first.
2. **Driver accept:** delay the accept 9.9s (should still get the ride), return
   410 then send a new offer (should show normally), return 500 (driver can tap
   again).
3. **Driver cancel message:** send it for the shown ride, a different ride,
   during an accept, and after the popup closed. Repeat with the app in the
   background and swiped away.
4. **Unknown category:** should show no popup and play no sound.

## Known app issues not yet fixed

- **Early cancel:** if the rider taps Cancel before `send-ride-request`
  returns, no cancel is sent. The search keeps going with no way to cancel it.
- **`cancel-ride` retries:** the rider app still retries 4xx responses on
  `POST /api/cancel-ride`, including after a 409.
- **Overlay timer:** the driver's overlay card has no timer of its own and can
  stay up past 20s.
