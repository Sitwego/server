# Ride discounts — Postman collections

Two collections, because the endpoints live on **two different listeners** with
different auth and different trust models:

| Collection | Listener | Auth | Who uses it |
|---|---|---|---|
| `promotions-rider.postman_collection.json` | public API (`PORT`, dev `:8000`) | rider bearer token | the rider app |
| `promotions-admin.postman_collection.json` | private admin plane (`ADMIN_PORT`, default `:8091`) | `X-Internal-Token` + `X-Acting-Admin` | the admin BFF |

The admin plane is bound to a private interface and is never reachable from the
internet. It does not even start unless `ADMIN_INTERNAL_TOKEN` is set. Merging
these into one collection would mean one `base_url` for two hosts that are
deliberately not the same thing.

Import both. They chain: the admin collection prints a campaign code on create,
which is what you paste into the rider collection's `promotion_code`.

## Before you start

The whole subsystem is behind a feature flag, off by default:

```bash
PROMOTIONS_ENABLED=true
ADMIN_INTERNAL_TOKEN=<same value you put in the collection variable>
```

With the flag off the rider endpoints answer as if no campaign exists —
`validate` returns `INVALID_CODE` and `available` returns `[]`. That is the
dark-launch state, not a broken build. The admin routes still work, so you can
stage campaigns before turning riders on.

## Variables to fill in

**Rider:** `base_url`, `customer_token` (a logged-in rider's JWT).
Everything else is harvested by the test scripts as you go.

**Admin:** `admin_url`, `internal_token`, and `acting_admin` — set the last one
to your own id. It is required on every mutation and is what lands in
`promotions.created_by` and every `promotions_audit` row. An audit trail that
can only say "the BFF did it" answers nothing.

## A full run

1. **Admin → `1. create (draft)`** — campaign lands as `draft`, spending
   nothing. The test script saves `promotion_id` and logs the generated code.
2. **Admin → `3. activate`** — now it can spend real money.
3. **Rider → `1. fare estimate`** — mints the `search_req_id` the booking is
   keyed on and harvests the fare to quote against. Run this first; the later
   requests depend on its output.
4. **Rider → `2. available offers`** — the Offers screen. Loads the best offer
   into `promotion_code` automatically.
5. **Rider → `3. validate code`** — UI feedback only. Holds no budget, and the
   booking does not trust its answer.
6. **Rider → `4. book with promotion`** — reserves the discount as part of the
   booking. **Check the `promotion` object in the response**: its absence means
   the ride is at full price, which is a legitimate outcome (see below).
7. **Admin → `4. metrics`** — the reservation shows up under `reserved` and in
   `budget_spent` immediately, before the ride has even started.
8. **Rider → `5a`/`5b` cancel** — releases it; `metrics` shows the budget back.

## Things worth knowing before they confuse you

**A missing `promotion` in the booking response is not an error.** An unknown
code, an ineligible rider, an exhausted campaign, or even a database fault all
fall through to a normal full-price booking. A promotion never blocks a ride —
refusing to dispatch because a discount failed would trade a real ride for a
discount. The reason is in the server log as `tag=promotion_rejected`.

**`validate` saying yes does not guarantee the booking will.** It holds no
budget and returns no token. Booking re-runs the whole evaluation under the
campaign's row lock, so a campaign paused in between is refused. This is
deliberate — it is what makes a pause take effect immediately.

**Validation is rate-limited to 10 attempts / 5 minutes**, per rider and per IP,
fail-closed. It answers "is this a real code", so an open one is an enumeration
oracle. Expect 429s if you hammer it while testing.

**Rejection reasons are deliberately vague in one direction.** Reasons that
would confirm a guessed code names a real campaign (`NOT_ACTIVE`, `EXPIRED`,
`EXHAUSTED`) come back as `INVALID_CODE`. Actionable ones (`BELOW_MIN_FARE`,
`RIDER_LIMIT_REACHED`, …) come through as themselves. If a code you know is
real reports `INVALID_CODE`, check the campaign's status and window.

**An activated campaign's rules are frozen.** Only `status` and an upward
`budget_cap` can change. If the rules are wrong, pause it and create a new one —
`PATCH` will refuse with an explanation.

**`percentage` takes basis points, not percent.** `2500` is 25%. It also
requires `max_discount`; without a cap one anomalous fare can drain the whole
budget in a single ride.

**Auto-apply:** delete the `promotion_code` line from the booking body entirely
and the server picks the best auto-apply campaign the rider qualifies for. Send
a code and you get that code or nothing — it never silently substitutes a
different promotion for the one you asked for.

## What is not here

Settlement has no endpoint. It happens inside `end-ride` when the driver ends
the trip, and it is what splits the fare into what the rider paid and what the
driver earns. To watch it, complete a discounted ride and then check the
database directly — `docs/promotions.md` has the exact queries, including the
one that matters most: `driver_earning.amount` must equal `ride.original_fare`,
never `ride.fare`.
