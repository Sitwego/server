# Ride discounts (promotions) — operator runbook

## What this subsystem is

A promotion reduces **what the rider pays**. It never reduces **what the driver
earns**. On a discounted ride:

| | |
|---|---|
| Rider is charged | `final_fare` (the discounted amount) |
| Driver earns | `original_fare` (the full amount) |
| Platform funds the gap | `original_fare - final_fare` |

The gap is recorded in `platform_funded_credits` and paid into the driver's
**wallet**, which they can withdraw to M-Pesa. A driver whose rider used a code
is **not** out of pocket: they collect less cash at the roadside and Sitwego
owes them the difference in money, not in a cheaper invoice.

This is not a nicety. Sitwego's pitch to drivers is zero commission: they pay a
subscription and keep the whole fare. A discount that reached driver earnings
would quietly turn a marketing cost into a commission. Everything below is
shaped by keeping that from happening.

---

## Turning it on

> **Do not enable this in production until the driver app reads the fare
> split.** Sitwego is a cash market: the rider hands over physical money. A
> discounted ride where the driver has not been told means the driver asks for
> KES 400, the rider offers KES 350 because the app promised a discount, and
> neither can prove the other wrong at the roadside. The backend fields are
> additive and safe to deploy now — but until the driver app renders them, every
> discounted ride ends in an argument. See
> [What the driver sees](#what-the-driver-sees) for the contract it must meet.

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

   -- The platform's share is booked.
   SELECT amount, settlement_state FROM platform_funded_credits
    WHERE ride_id = '<ride_id>';

   -- And the same amount was paid into the driver's wallet.
   SELECT amount, balance_after FROM wallet_transactions
    WHERE reference = 'promotion_credit' AND reference_id = '<ride_id>';

   -- amount_due must be UNTOUCHED. If it moved, the old bill-offset model is
   -- somehow still live and the driver is being paid in invoices again.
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

#### Codes

Omit `code` and you get a generated one (`SWG-7K3MQXA9`), drawn from an alphabet
with `0/O` and `1/I/L` removed because people type these off posters.

Or name it yourself — `LAUNCH`, `SWG-SCLR`, `MADARAKA26`. The rules:

| | |
|---|---|
| Characters | `A-Z`, `0-9` and `-` |
| Length | 3 to 24 |
| Hyphen | not at either end; anywhere inside is fine |
| Case | yours is uppercased, so `swg-sclr` is stored as `SWG-SCLR` |

Anything else is refused with a **400** naming the offending character. `@`, `_`,
spaces and accented letters are out: a code has to survive being read off a
poster and typed on a phone keyboard.

Codes are unique, case-insensitively. A code another campaign already holds is
refused with a 400 saying so — not the 500 it used to be.

Non-ASCII is excluded for a second reason worth knowing about. The `code` column
carries `CHECK (code = upper(btrim(code)))`, evaluated by **Postgres**, whose
`upper()` follows the server's `LC_CTYPE`; Rust's `to_uppercase` is always full
Unicode. For any non-ASCII letter the two can disagree, and then the insert dies
on a constraint violation that reads like a schema bug. ASCII-only means they
cannot.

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

**The code is editable too, but only while `draft`:**

```
PATCH /admin/promotions/{id}    { "code": "SWG-SCLR" }
```

A campaign is created as a draft, so this is the window in which to fix a typo.
It matters because there is no delete endpoint — without a rename, a mistyped
hand-picked code would hold that code forever. The old code is released and can
be claimed by another campaign. Once activated the code is on posters and in
riders' hands, and moving it would silently invalidate every one of them, so
the same "rules are frozen" 400 applies.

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

Every rejection is logged with its reason, and with the ride it was judged
against:

```
tag=promotion_rejected rider_id=… code=… ride_type=Swift estimated_fare=80 reason=BELOW_MIN_FARE
```

`code=(auto)` means an auto-apply campaign was being considered, not a code the
rider typed. Group by `reason` before concluding the campaign is unpopular —
it is usually `BELOW_MIN_FARE` or `RIDE_TYPE_INELIGIBLE`. The `estimated_fare`
is there because `BELOW_MIN_FARE` is most often a client asking before the fare
estimate has landed, not a rider on a cheap trip; without the number in the
line the two are indistinguishable.

`run_api_dev.sh` tees the dev server's output into `api-dev.log`, so these
lines outlive the terminal that produced them.

A rejection also comes back to the rider now. `POST /send-ride-request`
answers with `promotion_rejection` when a code was **typed and refused** —
masked by the same rule as the validation endpoint. It is absent when no code
was sent, when the discount applied, and when an auto-apply candidate was
refused (the rider asked for nothing, so there is nothing to tell them). Before
this, a refused code and an empty promo field produced the identical response
and the rider simply got a price they did not expect.

### Which campaign applies when several could

`auto_apply` campaigns compete. The winner is the **largest discount for this
ride**; a campaign worth more to this rider on this fare always wins, which is
what `eligible_promotions` is for.

Ties are settled — deliberately, not by luck:

1. the campaign that **expires soonest**, on the use-it-or-lose-it principle;
2. then the one **created most recently**, which is the one the operator most
   likely means to be running;
3. then by `code`, which is unique, so the order is total and identical on
   every run against the same data.

This matters when reading a campaign's metrics. Two campaigns offering "50% up
to KES 400" are worth exactly the same on every fare, so the newer one will
show **zero redemptions** for as long as the older one is live — nothing is
broken, they are simply tied and the tie-break is stable. If a new campaign is
meant to take over, pause the old one or give the new one a better rate.

---

## What the driver sees

D1 guarantees the driver is *paid* the full fare. It does not, on its own, tell
them anything — and in a cash market that gap is not cosmetic. Two numbers reach
the driver, and confusing them costs real money:

| | Meaning | Where it comes from |
|---|---|---|
| **`collect_from_rider`** | Cash the rider physically hands over | `ride.fare` once settled, else the live fare minus the reserved discount |
| **`you_earn`** | The driver's income — the full, undiscounted fare | `ride.original_fare` / `ride_requests.fare` |
| **`platform_covers`** | Sitwego's share, credited against the subscription | the difference |

They travel together as `DriverFareSplit` (`promotions/mod.rs`), which is
deliberately *not* the rider's `AppliedPromotion`. The field names are the point:
a driver app that reads a field called `discounted_fare` and shows it as earnings
has made exactly the mistake D1 exists to prevent. `DriverFareSplit::new` derives
`collect_from_rider` by subtraction, so the three figures cannot disagree.

### Where it reaches the driver app

1. **The ride offer** — `RideRequestNotification.promotion`, alongside the
   existing `fare` (which stays the *full* fare, so older builds are unaffected).
   The driver decides whether to accept knowing what the rider will actually pay.
2. **The accept response** — `AcceptedRideResp.promotion`. Repeated because a
   driver may accept from a notification that predates the field; this is the
   last point before they drive toward a rider expecting to pay less.
3. **`GET /api/rides/{ride_id}/driver-fare-breakdown`** — the authority, and what
   the "collect cash" screen must call. Driver-only (a rider gets 401). Answers
   for *every* ride: an undiscounted one reports `collect_from_rider == you_earn`,
   so the app renders one layout and never has to interpret an absent discount.

Call the breakdown endpoint **at collection time, not at accept time**. Adding a
stop reprices the ride, which moves both numbers; the endpoint recomputes through
`settlement_discount` — the same function settlement itself uses — so what the
driver quotes at the kerb is what gets booked. `what_the_driver_quotes_is_what_settlement_books`
in `tests/promotions_driver_view.rs` is the guard on that.

### Reconciling a driver's cash

`driver_earning.is_discounted` / `discount` are the **driver's own** discount —
money they chose to knock off — and never carry a promotion. The daily earnings
report sums that column, and marketing spend appearing there would read as the
driver having given the money away themselves. The platform's side lives in its
own ledger:

```sql
SELECT de.amount        AS driver_earned,
       r.fare           AS rider_paid,
       pfc.amount       AS platform_covered,
       de.discount      AS driver_own_discount
  FROM driver_earning de
  JOIN ride r                      ON r.id = de.ride_id
  LEFT JOIN platform_funded_credits pfc ON pfc.ride_id = de.ride_id
 WHERE de.ride_id = '<ride_id>';
```

`driver_earned` must equal `rider_paid + platform_covered`. A
`double_discount` warning in the logs means a driver reported their own discount
on a ride the platform was already discounting — usually a driver being generous,
occasionally an app double-counting the promotion.

### Where the platform's share actually goes

**Into the driver's wallet, as money.** `settle_in_txn` calls
`queries::wallet::credit_wallet` with `reference = "promotion_credit"` and
`reference_id = <ride_id>`, in the same transaction that writes the
`platform_funded_credits` ledger row.

This replaced an earlier design that subtracted the amount from
`subscriptions.amount_due`, and the reasons it had to are worth keeping written
down, because "net it off what they owe us" is a tempting thing to reinvent:

- **A bill reduction is not compensation.** There is no path from `amount_due`
  to cash. A driver who handed over KES 50 of fare at the roadside got a cheaper
  future invoice, and if they stopped driving they got nothing at all.
- **It silently paid nothing to three groups.** Drivers with no subscription row
  had their credit marked `pending`, a state nothing in the codebase ever read
  again. Suspended drivers (`is_plan_active = false`) had it applied to a
  subscription the accrual job skips forever. Free-trial drivers are skipped by
  accrual outright.

The wallet has none of those holes: `credit_wallet` get-or-creates, so there is
no driver it cannot reach, and `UNIQUE(reference, reference_id)` makes a second
settlement of one ride fail rather than double-credit.

Reconcile a driver's promotion credits with:

```sql
SELECT wt.reference_id AS ride_id, wt.amount, wt.balance_after, wt.created_at
  FROM wallet_transactions wt
 WHERE wt.driver_id = '<driver_id>'
   AND wt.reference = 'promotion_credit'
 ORDER BY wt.created_at DESC;
```

Every row must have a matching `platform_funded_credits` row for the same
`ride_id` and the same amount. `GET /driver/subscription-status` deliberately
carries no promo-credit fields — they would read zero on every request.

### Getting it out — withdrawals

Wallet money leaves via `POST /driver/wallet/withdraw` (M-Pesa B2C), gated
separately by `PAYOUTS_ENABLED`. Two properties matter more than the rest:

- **The wallet is debited when the payout is requested**, not when M-Pesa
  confirms it. Debiting on success would let concurrent withdrawals each pass
  the same balance check. Anything that then fails — a refused request, a result
  callback reporting failure, a queue timeout — credits the money back as
  `reference = "payout_reversal"`.
- **The recipient number is read from the driver's encrypted profile**, never
  from the request body, and the request has no field for one.

An ACK from M-Pesa is not a payment. Only the result callback, or a Transaction
Status query fired by `jobs::payout_reconciler`, may put a payout in a terminal
state — and the reconciler *asks* rather than assuming, because "we did not hear
back" and "it did not happen" are different, and confusing them pays a driver
twice.

The B2C callbacks are authenticated by an unguessable path segment
(`MPESA_B2C_CALLBACK_TOKEN`, compared in constant time); M-Pesa signs nothing,
so the URL is the only secret there is. **The older STK collection callback at
`/mpesa/callback` has no such protection and should get the same treatment.**

### "Which of these have I actually been paid for?"

`GET /driver/wallet/discounted-rides` answers that, and backs the payout
screen's list and its count. Every discounted ride the driver has driven,
newest first, each carrying a `status`:

| `status` | Means | Counted as owed |
|---|---|---|
| `awaiting_payout` | In the wallet, withdrawable | yes |
| `in_transit` | Inside a payout M-Pesa has not resolved | yes |
| `paid_out` | Reached the driver's phone | no |
| `settled_off_bill` | Legacy: netted off a subscription bill | no |

`in_transit` is deliberately not `paid_out`. A requested payout has left the
balance but can still fail and reverse, and a driver told they were paid for
money that then reappears has been misinformed twice.

Rides stay in the list after they are paid out. A driver who withdraws should
not watch the record of what the money was for disappear along with it — which
is why `summary.awaiting_payout` exists rather than the client counting rows.

**How a pooled balance is attributed to rides.** The wallet holds promotion
credits and referral rewards together and a payout drains the pool, not a
particular ride, so the mapping is a FIFO watermark: a running total over every
credit the wallet has received, oldest first, compared against the sum of `paid`
payouts. A credit is discharged once the running total reaches it. Two details
carry the correctness:

- the ladder runs over **all** credits, not just promotion ones. A driver who
  earned a referral reward first and then withdrew has been paid that reward; a
  ladder built from `platform_funded_credits` alone would bill the withdrawal
  against their oldest discounted ride and report a live debt as settled;
- `payout_reversal` rows are excluded. Returned money was never earned, and
  counting it would advance the ladder past credits nobody was paid.

`packages/api/tests/promotions_driver_credits.rs` pins both.

---

## What the rider sees

The rider's half of the same moment. Telling only the driver would swap one
argument for its mirror image.

**`GET /api/rides/{ride_id}/rider-fare-breakdown`** — rider-only (a driver gets
401), and backed by the *same* `driver_fare_split` query as the driver route:

| Rider field | Driver field | |
|---|---|---|
| `you_pay` | `collect_from_rider` | the cash that changes hands |
| `total_fare` | `you_earn` | the fare before the discount |
| `discount` | `platform_covers` | Sitwego's share |

`RiderFareBreakdown` is a `From<DriverFareSplit>` conversion, not a second
calculation. Two implementations would agree in review and drift in production,
and the place that surfaces is a rider counting out notes beside a driver reading
a different figure. `the_rider_pays_what_the_driver_is_told_to_collect` in
`tests/promotions_driver_view.rs` pins it.

The labels still differ, and must. `you_earn` is the driver's income and is not
the rider's business; `total_fare` is the same amount described as the rider's
own pre-discount quote.

**Why a dedicated endpoint.** `/fare` and `/fare/history` describe how the fare
was *computed* — the estimate plus each surcharge. Settlement rewrites the `ride`
row and never touches those snapshots, so their total is the pre-discount fare
forever, no matter how the ride ended. Any rider screen stating a final amount
(the rating screen's fare card, above all) has to read the breakdown instead. A
screen that shows components summing to 420 above a total of 370 with nothing
between them is a receipt the rider disputes, so the discount gets its own line.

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
   the same transaction credits the driver's wallet with it. Not
   `subscriptions.amount_due`: a bill reduction is not money, and it reached
   neither drivers without a subscription row, nor suspended ones, nor anyone
   on a free trial. See *Where the platform's share actually goes*.

5. **The driver is told, not just paid.** Every surface that shows a discounted
   ride separates `you_earn` from `collect_from_rider` (see
   [What the driver sees](#what-the-driver-sees)). Being paid correctly while
   being shown the wrong number still ends in a dispute at the roadside.

6. **Regression tests.** In `tests/promotions_settlement.rs`:
   `d1_driver_is_paid_the_full_fare` asserts through `driver_fare()` — the same
   function the handler uses — and
   `d1_settlement_never_discounts_the_agreed_ride_request_fare` pins point 3.
   In `tests/promotions_driver_view.rs`,
   `the_driver_is_told_what_to_collect_and_what_they_earn` and
   `what_the_driver_quotes_is_what_settlement_books` pin point 5. All were
   confirmed to fail when the code is pointed back at the discounted fare.

The rider-facing counterpart is `ride::Model::rider_fare()`. The two exist as a
named pair so a call site has to say which of the two it means.
