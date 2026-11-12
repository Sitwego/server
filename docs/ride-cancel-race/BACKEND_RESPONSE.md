# Ride cancel/accept race: backend reply to the mobile apps report

Answers to `MOBILE_APPS_REPORT.md`, checked against the backend and
`notif_test` code on 2026-11-08. None of this is deployed or committed yet.

## Changes made in the backend

1. **Not-your-ride cancels are now 403.**
   `POST /api/rider-cancel-ride-request/{ride_id}` returns **403** when the
   ride belongs to another rider. 401 now only comes from the auth layer, for
   a missing, invalid or expired token. The rider app should treat 401 as
   "refresh the login and try the cancel again", not as "leave the search".
2. **`RIDE_REQUEST_CANCELLED` is built, but off.** When a rider cancels while
   a driver is looking at the offer, during the 20s offer or the 15s grace
   period, the backend now sends this message to that driver. It goes only to
   drivers whose reported app version is at least
   `RIDE_CANCEL_NOTICE_MIN_VERSION_CAPTAIN`. That setting is empty by default,
   so nobody gets the message until we set it to the version that ships your
   changes. Please tell us that version number.

The message matches the format in the brief:

```json
{
  "id": "<ride_id>",
  "category": "RIDE_REQUEST_CANCELLED",
  "entity": { "id": "<ulid>", "type": "RideRequestCancelled", "data": "{\"ride_id\":\"<ride_id>\"}" }
}
```

It expires 35s after it is sent, so a driver who reconnects later isn't told
about a dead ride. It is only sent when the rider cancels. It is not sent when
the offer times out, when dispatch gives up, or when the driver's own accept
lost the race (they get a 410 for that).

3. **Ride details are now only for the ride's rider and driver.**
   `GET /get-accepted-ride-by-driver/{ride_id}/{driver_id}/ride-details`
   used to return the driver's phone and email to any logged-in user who had
   the ride ID. It now returns **403** to anyone else. Both apps only call it
   for their own rides, so nothing should change for them. Please confirm no
   screen calls it for a ride the user isn't on, such as a shared trip link.

4. **Push notifications for cancels.** These are on for every build. The apps
   only display a push and never read one as an offer, so there is no version
   gate. They sit on top of the gRPC messages and don't replace them: only
   gRPC can close the offer popup. Every push uses `click_action`
   `OPEN_RIDE_TRACKING`, which both manifests already list, and the Android
   tag `ride-cancel-<ride_id>`.

   | When | Who gets it | Title | Channel | Data |
   |---|---|---|---|---|
   | Rider gives up the search while a driver has the offer (20s offer or 15s grace) | That driver | Ride request cancelled | `ride-canceled` | `category: system`, `type: RideRequestCancelled`, `ride_id` |
   | Rider cancels an accepted ride | Driver | Ride cancelled | `ride-canceled` | `category: ride_update`, `type: RideCancelEvent`, `ride_id` |
   | Driver cancels an accepted ride | Rider | Your driver cancelled | `ride-updates` | `type: ride_updates`, `ride_id` |
   | Admin cancels an accepted ride | Both | as above | as above | as above |

   - **Offer-withdrawn tap:** it uses category `system` so a tap opens the
     map. With `ride_update` it would open the ride screen, and the driver has
     no ride.
   - **Foreground on Android:** the driver app picks the channel from
     `category`, so this push lands on the `system` channel, not
     `ride-canceled`. If you want the cancel sound there, map
     `type: RideRequestCancelled` to `CHANNEL.RIDE_CANCELED` in
     `channelForCategory`.
   - **Your own cancel:** the person who cancels is never notified about it.

5. **New endpoint `GET /api/rides/active`.** Either app can call it to find
   the ride it is on without knowing the ride ID. See "Restoring the current
   ride" below.

## Answers to the report's requests

| # | Request | Answer |
|---|---|---|
| 1 | Version gate the cancel message | Done, see above. The gate uses the version the app sends to `PUT /api/profile/device-info`, the same way chat is gated. A build that never reports a version never gets the message |
| 2 | Keep acks separate | Not an issue. `notif_test` deletes each stream entry by its own Redis entry ID right after sending it. The `id` field plays no part in that, and the acks the app sends are only logged, never used for redelivery. The offer and the cancel are separate entries and can't be merged |
| 3 | Reused ride IDs | Not an issue for the cancel. Each driver's messages are one ordered stream. A cancel is sent when the earlier dispatch ends, and a ride ID can only be dispatched again after that, so the cancel always arrives before any new offer with the same ID. Matching on `ride_id` is enough, and no extra field is needed |
| 4 | Don't send the cancel over FCM | Confirmed. It only goes on the gRPC stream. Offers don't go out by push either: push is only used for rider updates such as "driver arrived" |
| 5 | "Active ride" endpoint | Built: `GET /api/rides/active`, see "Restoring the current ride" below |
| 6 | Offer category | Confirmed: offers are sent with category `NEW_RIDE_AVAILABLE` (`dispatch/state_machine.rs`), and `notif_test` passes it through unchanged. Filtering on it is safe |
| 7 | Past accepts with the wrong destination longitude | No backend impact. The accept endpoint takes the ride ID and vehicle category from the URL and never reads the request body. The route and fares come from data the backend stored at request time, so neither stored rides nor future accepts are affected |

## Restoring the current ride

`GET /api/rides/active` uses the normal login token and works for drivers and
riders. It needs no ride ID.

```json
{ "ride": null }
```

```json
{
  "ride": {
    "ride_id": "01J...",
    "role": "driver",
    "status": "Accepted",
    "driver_id": "01J...",
    "accepted": { "pickup_location": ..., "polyline": ..., "pickup_fare": 0, "chat_available": true }
  }
}
```

| Field | Meaning |
|---|---|
| `ride` | `null` when the caller has no ride in progress |
| `role` | `driver` or `rider`, the caller's part in this ride |
| `status` | `Searching` while dispatch is still looking for a driver (riders only), otherwise `Accepted`, `Arrived`, `Waitingforrider` or `Inprogress` |
| `driver_id` | Missing while searching. With `ride_id`, it is what `GET /get-accepted-ride-by-driver/{ride_id}/{driver_id}/ride-details` takes for the full ride screen |
| `accepted` | Drivers only: exactly what a successful accept returns, so a driver whose accept response was lost can still drive to the pickup. Missing for riders, and missing if the cached ride data has expired. If it is missing, load the ride screen from the ride-details endpoint |

Suggested use:
- **Driver:** call it when every accept resend has failed, and on app start.
- **Rider:** call it on app start, and use it instead of the 20s "Try again"
  wait after a 409.
- **Early cancel:** `Searching` gives the rider app the ride ID of a search
  whose `send-ride-request` response never arrived, so it can cancel it.

A ride whose data hasn't changed for 12 hours is not reported. This stops a
ride left open by a crash or an old bug from trapping the app on a dead trip.

## Known app issues

- **Early cancel:** this should be fixed in the rider app. If the rider taps
  Cancel before `send-ride-request` returns, hold the cancel and send it as
  soon as the response arrives. The backend can't cancel a search it hasn't
  registered yet, and today it answers 200 to that cancel. If the response
  never arrives, `GET /api/rides/active` returns the search's ride ID.
- **`cancel-ride` retries:** please also stop retrying 4xx on
  `POST /api/cancel-ride`. A 409 or 410 there is a final answer.
- **Overlay timer:** please give the overlay its own 20s timer. The cancel
  message won't arrive if the stream is down, and the 410 only comes after a
  tap.
