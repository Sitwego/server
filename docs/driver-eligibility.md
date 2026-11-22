# Driver eligibility — who is allowed to work

## What this is

Until this shipped, **nothing on the driver-facing API looked at driver state**.
A valid JWT was sufficient to go online and take rides. Specifically:

- `auth_middleware` decodes the token and never reads the driver row.
- `user_layer` is a **rate limiter**, not an authorisation layer.
- `go_online` added the driver straight to the Redis dispatch pool.
- `accept_ride_request` checked nothing.
- `driver.activated` was only ever echoed back in the profile response.
- `is_plan_active` gated **billing accrual** and nothing else.

So admin "suspend" stopped charging a driver without stopping them working, and
revoking an activation took effect whenever their **90-day** token happened to
expire — there is no token revocation.

Two endpoints are now gated: `go_online` and `accept_ride_request`. Read-only
endpoints are deliberately left open, so a blocked driver can still open the app
and see their documents, subscription and earnings — which is how they find out
what is wrong and fix it.

An admin suspending or deactivating a driver now also **evicts them from the
dispatch pool** immediately, so the change lands mid-shift rather than at their
next `go_online`. A ride already in progress is untouched: the block stops new
work, it does not strand a rider mid-trip.

## ⚠ Do not enable this without running the census

`packages/api/migrations/202508151412399_sub_plans.sql` added:

```sql
ALTER TABLE subscriptions ADD COLUMN is_plan_active BOOLEAN DEFAULT FALSE;
```

In Postgres, `ADD COLUMN ... DEFAULT` **backfills every existing row**. So every
subscription that predated that migration reads as suspended right now — and
those drivers have been working perfectly well ever since, because nothing
enforced the flag. Enabling enforcement blind stops all of them earning, at
once, with no warning.

### 1. Count who would be stopped

```sql
SELECT
  count(*) FILTER (WHERE d.activated IS TRUE)                        AS activated_drivers,
  count(*) FILTER (WHERE d.activated IS NOT TRUE)                    AS not_activated,
  count(*) FILTER (WHERE d.activated IS TRUE
                     AND s.is_plan_active IS FALSE)                  AS would_block_suspended
  FROM driver d
  LEFT JOIN subscriptions s ON s.driver_id = d.id;
```

`would_block_suspended` is the number that matters. If it is large, it is
legacy backfill rather than genuine suspensions.

### 2. Separate real suspensions from backfill

A genuine suspension is a deliberate admin action; the backfill is not. There is
no audit trail distinguishing them, so use activity as the proxy — a driver who
has completed rides recently was not meaningfully suspended:

```sql
SELECT d.id, s.updated_at, max(r.created_at) AS last_ride
  FROM driver d
  JOIN subscriptions s ON s.driver_id = d.id
  LEFT JOIN ride r ON r.driver_id = d.id
 WHERE d.activated IS TRUE AND s.is_plan_active IS FALSE
 GROUP BY d.id, s.updated_at
 ORDER BY last_ride DESC NULLS LAST;
```

### 3. Remediate, then enable

Reactivate the ones that should never have read as suspended
(`POST /admin/drivers/{id}/reactivate`, or a direct
`UPDATE subscriptions SET is_plan_active = TRUE WHERE ...`), re-run the census
until `would_block_suspended` is only genuine suspensions, then set
`DRIVER_ELIGIBILITY_ENFORCED=true`.

## Dark launch

The flag defaults to `false`. With it off, an ineligible driver is **logged and
allowed through**:

```
tag=work_would_block endpoint=go_online driver_id=… reason=PlanSuspended
```

Deploy, leave it off for a few days, and count those lines grouped by `reason`.
That is the same number as the census, measured against drivers who are actually
turning up to work — which is the one that matters. With the flag on the same
line reads `tag=work_blocked`.

Eviction from the dispatch pool logs `tag=dispatch_evicted`, or
`tag=dispatch_evict_failed` if Redis was unreachable. A failed eviction is not
an outage: the driver is still refused at `accept_ride`, they just keep getting
offers they cannot take until they go offline.

## The rules

| State | Result | Message |
|---|---|---|
| `driver.activated` not true | blocked | account not active, check documents / contact support |
| any subscription with `is_plan_active = false` | blocked | subscription suspended, settle balance or contact support |
| no subscription row at all | **allowed** | absence is not an admin decision to suspend |
| `is_plan_active` is NULL | **allowed** | unknown is not suspended |
| unknown driver id | blocked | should be unreachable; fails closed |

Deactivation is reported ahead of suspension: it is the more fundamental state,
and it sends the driver to their documents rather than to billing.

## Session revocation

The gate above covers the two earning endpoints. Everything else — profile PII,
earnings, ride history — was readable for the rest of a 90-day token, because
tokens carried no server-side state and there was no way to invalidate one.
There is now.

`profile.tokens_valid_from` records the instant an account's sessions were cut;
any token whose `iat` predates it is refused with `401` and
`x-expired-token: true`, the same signal the driver app already treats as
session-over. Because `iat` is in every token ever issued, this revokes the
~90 days of tokens **already in circulation** — no token format change, no flag
day. See `202608241200000_session_revocation.sql` for why this beats a `jti`
denylist here.

Revocation is triggered by:

| Event | Why |
|---|---|
| Driver logs out | Logout now means it. Matters most on a shared or resold handset. |
| Admin deactivates a driver | The ban case — closes read access, not just earning. |
| `POST /admin/drivers/{id}/revoke-sessions` | The stolen-handset case. Separate from deactivation: the driver logs back in on their new phone and carries on. |

**Admin suspend deliberately does NOT revoke.** Suspension is recoverable by the
driver, and signing them out would remove access to the screens showing what
they owe. The eligibility gate already stops them earning while keeping read
access.

### It fails open

If the revocation state cannot be read — Redis down *and* Postgres down — the
request is allowed and `tag=revocation_check_failed` is logged. **That alert
must page someone: while it fires, revocation is not being enforced.**

The trade is deliberate. Failing closed would make Redis and Postgres a hard
dependency of authentication itself, so a blip would sign every driver out
mid-shift and — since this returns the header the app treats as session-over —
bounce the whole fleet to the login screen at once. A token surviving an outage
is exactly the situation that existed before this was written; a fleet-wide
forced logout is not.

The lookup is one Redis GET per authenticated request, hitting Postgres only on
a cache miss, with the negative answer ("never revoked", which is almost every
account) cached too. The cache lives in Redis rather than in-process so a
revocation lands on every API instance at once.

## Not covered

- **Rotating `JWT_SECRETE_KEY` is still the only fleet-wide kill switch**, and
  it signs out every driver and rider at once.
- Rides already in progress. A driver blocked mid-shift finishes the trip they
  are on.
