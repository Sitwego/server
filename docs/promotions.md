# Ride discounts (promotions) — operator runbook

## What this subsystem is

A promotion reduces **what the rider pays**. It never reduces **what the driver
earns**. On a discounted ride:

| | |
|---|---|
| Rider is charged | `final_fare` (the discounted amount) |
| Driver earns | `original_fare` (the full amount) |
| Platform funds the gap | `original_fare - final_fare` |

The gap is recorded in `platform_funded_credits` and applied against the
driver's subscription balance (`subscriptions.amount_due`), so a driver whose
rider used a code is **not** out of pocket — they owe us less that month
instead.

This is not a nicety. Sitwego's pitch to drivers is zero commission: they pay a
subscription and keep the whole fare. A discount that reached driver earnings
would quietly turn a marketing cost into a commission. Everything below is
shaped by keeping that from happening.

---

## Turning it on

The whole subsystem is behind `PROMOTIONS_ENABLED` (default `false`). With it
off: the rider endpoints are not routed, `promotion_code` on a booking is
ignored, and the reaper does not run.

**Before enabling in production**, do the dark-launch check:

1. Deploy with `PROMOTIONS_ENABLED=false`.
2. Create a test campaign with a **KES 100 budget cap** and activate it.
3. Set `PROMOTIONS_ENABLED=true`.
4. Take one real ride end to end using the code.
5. Verify all of the following before announcing anything:
   ```sql
   -- The fare split. original = fare + discount, and fare is what was paid.
   SELECT original_fare, fare, discount_amount, promotion_id
     FROM ride WHERE id = '<ride_id>';

   -- THE ONE THAT MATTERS: the driver was paid the FULL fare.
   SELECT amount FROM driver_earning WHERE ride_id = '<ride_id>';

   -- The platform's share is booked and applied.
   SELECT amount, settlement_state FROM platform_funded_credits
    WHERE ride_id = '<ride_id>';

   -- And the driver's balance dropped by exactly that amount.
   SELECT amount_due FROM subscriptions WHERE driver_id = '<driver_id>';
   ```
   `driver_earning.amount` must equal `ride.original_fare`. If it equals
   `ride.fare`, **stop and roll back** — D1 is broken.

Other settings:

| Variable | Default | Meaning |
|---|---|---|
| `PROMOTIONS_ENABLED` | `false` | Master switch |
| `PROMOTION_RESERVATION_TTL_MINUTES` | `30` | How long a reservation may sit unresolved before the reaper frees it |
| `PROMOTION_VARIANCE_TOLERANCE_PERCENT` | `50` | How far the settled discount may exceed the reserved estimate before it is clamped |

---

## Running a campaign

All admin calls go to the **private admin plane** (not the public API), with
`X-Internal-Token` and `X-Acting-Admin: <your-id>`. The actor header is required
on every mutation — it is what makes the audit trail able to name a person.

### Create (always lands as `draft`)

```
POST /admin/promotions
{
  "name": "Nairobi launch week",
  "description": "KES 50 off your ride",
  "discount_type": "fixed_amount",     // or "percentage" | "flat_fare"
  "value": 50,                          // KES; for percentage this is BASIS POINTS (2500 = 25%)
  "max_discount": null,                 // REQUIRED for percentage
  "min_fare": 0,
  "ride_types": [],                     // [] = all; else e.g. ["Swift","Bike"]
  "valid_from": "2026-08-01T00:00:00Z",
  "valid_until": "2026-08-08T00:00:00Z",
  "max_total_redemptions": 500,
  "max_per_rider": 1,
  "first_ride_only": false,
  "budget_cap": 25000,                  // ALWAYS set this
  "auto_apply": false
}
```

**Always set `budget_cap`.** An uncapped campaign can only be stopped by
pausing it, and until someone notices it will keep spending.

A generated code comes back (`SWG-7K3MQXA9`) unless you supplied one. Codes use
an alphabet with `0/O` and `1/I/L` removed, because people type them off
posters.

### Activate / pause

```
POST /admin/promotions/{id}/activate
POST /admin/promotions/{id}/pause
```

A pause takes effect on the **next booking** — it is re-checked under a row
lock at reservation, not cached. Rides already in flight keep the discount they
were promised; that is intentional.

### Editing

**A campaign's rules freeze the moment it is activated.** Only `status` and
`budget_cap` can change afterwards, and `budget_cap` can only go **up**.

That is not an arbitrary restriction. A live campaign has riders who were
quoted a discount and reservations already holding budget against its terms.
Changing the discount or the window underneath them would retroactively alter
what those bookings agreed to. If the rules are wrong, **pause it and create a
new campaign**.

Topping up a running campaign is fine and is the normal response to "it is
working better than expected":

```
PATCH /admin/promotions/{id}    { "budget_cap": 50000 }
```

---

## Reading the numbers

```
GET /admin/promotions/{id}/metrics
```

| Field | Read it as |
|---|---|
| `budget_spent` | Committed: settled discounts **plus** reservations still in flight |
| `settled_discount` | Money actually spent on completed rides |
| `reserved` | Bookings in progress, holding budget |
| `applied` | Completed, discount settled |
| `released` | Cancelled / expired; their budget came back |
| `daily_burn_rate` | Average KES/day since `valid_from` |
| `projected_exhaustion` | When the budget runs out at the current rate |

`budget_spent` exceeding `settled_discount` is normal — the difference is live
bookings. A large and *growing* gap means reservations are not resolving; check
the reaper (below).

Burn rate is measured from campaign open, not first redemption, so a campaign
nobody is using correctly reads as burning near zero.

---

## Alerts and what to do

### `promotion_budget_drift` (error) — page someone

```
tag=promotion_budget_drift promotion_id=… recorded_spent=… actual_spent=…
```

A campaign's counters disagree with its own redemption rows. This should be
impossible: counters move in the same transaction as the rows they summarise.
Non-zero drift means a transaction boundary is wrong and money is being
mis-counted.

The reaper deliberately **does not auto-correct it** — a self-healing counter
would hide the bug producing it.

1. Pause the campaign.
2. Capture both numbers from the log line.
3. Reconcile by hand:
   ```sql
   SELECT state, count(*), sum(COALESCE(final_discount, estimated_discount))
     FROM promotion_redemptions WHERE promotion_id = '<id>' GROUP BY state;
   ```
4. Find the transaction that wrote one without the other before correcting
   anything. The wrong number is evidence.

### `budget_spent > budget_cap`

Should be impossible — the reservation transaction takes a row lock precisely
to prevent it. If you see it, treat it exactly like drift: pause, capture,
investigate. Do not just raise the cap.

### `promotion_variance_clamped` (warn)

```
tag=promotion_variance_clamped ride_id=… promotion_id=…
```

A ride's final fare moved so far past its estimate that the recomputed discount
exceeded the tolerance, so it was clamped back to the reserved amount. One or
two is normal — long detours happen. A cluster usually means a **fare bug**, not
a promotion problem; check `ride_fare` for the affected rides.

### Reservations stuck in `reserved`

```sql
SELECT count(*) FROM promotion_redemptions
 WHERE state = 'reserved' AND reserved_at < NOW() - interval '1 hour';
```

A handful is normal (bookings in flight). A growing number means the reaper is
not running — check for `tag=promotion_reaper` lines; it should log every 5
minutes and is skipped entirely when `PROMOTIONS_ENABLED=false`.

---

## Reversing a redemption

```
POST /admin/redemptions/{id}/reverse
{ "reason": "duplicate booking, rider charged twice" }
```

Only works on a **reserved** redemption. This is not an oversight: reversing an
*applied* one would claw back a credit already paid to a driver for a ride they
completed — precisely the thing this subsystem exists to never do. Those need a
billing correction against the subscription instead.

The reason is mandatory and is written to `promotions_audit`.

---

## Fraud

First-ride offers are the main target, and "has this account ridden before" is
not a defence — deleting and reinstalling the app is free. Eligibility is
therefore decided for the **person**, using two anchors snapshotted onto every
redemption:

- `customer.phone_hash` — same SIM, new account
- `profile.client_device_id` — same handset, new SIM

A first-ride offer is refused if *anyone* sharing either anchor has completed a
ride or already taken a first-ride promotion. A cancelled attempt does **not**
burn the offer.

Both anchors are optional. A rider whose client sends neither still books
normally — the anchors are an abuse control, not a correctness requirement.

Code validation is rate-limited to **10 attempts per 5 minutes**, per rider and
per IP, fail-closed. The endpoint answers "is this a real code", so an open one
is an enumeration oracle. Rejections that would confirm a guessed code names a
real campaign (`NOT_ACTIVE`, `EXPIRED`, `EXHAUSTED`) are reported to the rider
as `INVALID_CODE`; actionable ones (`BELOW_MIN_FARE`, `RIDER_LIMIT_REACHED`)
pass through.

Payment-instrument velocity caps from the original spec are not implemented:
this is a cash market and there is no payment instrument to key on.

### Why are redemptions low?

Every rejection is logged with its reason:

```
tag=promotion_rejected rider_id=… code=… reason=BELOW_MIN_FARE
```

`code=(auto)` means an auto-apply campaign was being considered, not a code the
rider typed. Group by `reason` before concluding the campaign is unpopular —
it is usually `BELOW_MIN_FARE` or `RIDE_TYPE_INELIGIBLE`.

---

## D1: the driver is never paid less — where that is enforced

Stated for the record, with the code paths.

1. **Settlement never touches driver earnings.** `settle_in_txn`
   (`db/queries/promotions.rs`) writes `original_fare` (full), `fare`
   (discounted) and `discount_amount` on the `ride` row. It writes nothing to
   `driver_earning`.

2. **The earnings row is built from the full fare.**
   `confirm_collected_cash` (`api/driver.rs`) — the handler that creates
   `driver_earning` when a driver confirms cash — calls
   `ride::Model::driver_fare()`, which returns `original_fare` falling back to
   `fare`. Every driver-facing earnings figure derives from that row.

3. **The agreed fare is left alone.** `ride_requests.fare` holds the full price
   and several driver-facing surfaces read it (`get_accepted_ride_by_driver`).
   Settlement deliberately confines itself to the `ride` row.

4. **The gap is paid, not absorbed.** `platform_funded_credits` records it and
   the same transaction reduces `subscriptions.amount_due` by that amount.
   `amount_due` may go negative — that is a carry-forward credit, and the
   nightly accrual bills on top of it.

5. **Regression tests.** In `tests/promotions_settlement.rs`:
   `d1_driver_is_paid_the_full_fare` asserts through `driver_fare()` — the same
   function the handler uses — and
   `d1_settlement_never_discounts_the_agreed_ride_request_fare` pins point 3.
   Both were confirmed to fail when the code is pointed back at `fare`.

The rider-facing counterpart is `ride::Model::rider_fare()`. The two exist as a
named pair so a call site has to say which of the two it means.
