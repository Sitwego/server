# RECON — Ride Discounts (Promotions) pre-implementation survey

Findings required by §1 of the promotions spec, gathered before any code was
written. File/line references are as of branch `ride/discounts` @ `ed2a753`.

## 1. Fare pipeline

**Estimate (pre-booking).** `POST /ride-fair-estimation` →
`GetFairEstimates::get_fair_estimate` → `calculate_fare_for_category`
(`packages/api/src/db/queries/get_fair_estimates.rs`). Pricing comes from
`vehicle_categories` (base fare, short/long per-km, per-minute, waiting,
`min_fare`). Math is `f32`, results whole KES. The client then sends its chosen
fare back in `send_ride_request` (`packages/api/src/api/rides.rs:609`) as an
`i32`; the server rounds it with `round_to_nearest_ten`.

**Booking → ride.** Dispatch persists the fare to `ride_requests.fare
NUMERIC(20,2)` when the offer goes out (`dispatch/state_machine.rs:560`). The
`ride` row is created at trip start (`RideQueries::start_ride`,
`db/queries/ride.rs:442`) with **`ride.id = ride_requests.id`** (same ULID) and
`ride.fare` copied from the request.

**Fare movement between estimate and completion.** Yes, it can move:
- `add_ride_stop` (`api/rides.rs`) reprices `ride_requests.fare` + `ride.fare`
  in one transaction (detour surcharge, never negative).
- A `ride_fare` snapshot table (`components JSONB`, `total NUMERIC`, status
  `estimated|updated|final`) records history; the server-priced pickup fare is
  merged into the `estimated` snapshot at `create_ride` (`api/rides.rs:413`).
- Surge does not exist yet (`TODO` in `calculate_fare_for_category`); waiting
  charges exist in pricing but no runtime adjuster currently calls
  `set_fare_component("waiting_charge", …)`.

**Completion.** `end_ride` (`api/rides.rs:1822`) flips the request to
`Completed` and publishes `RideEndEvent` (with `final_fare` read from
`ride.fare`) to `RIDE_EVENTS_STREAM`. The driver-earnings row is written
separately when the driver confirms cash collection: `confirm_collected_cash`
(`api/driver.rs:73`) writes `driver_earning.amount = ride.fare` rounded to the
nearest ten. (`driver_earning` already carries `is_discounted`/`discount`
columns — a driver-app-supplied concept unrelated to platform promotions.)

## 2. Ride state machine

`RideRequestStatus` (`db/schemas/ride_request.rs`):
`New, Accepted, Inprogress, Completed, Canceled, Expired, Arrived,
Waitingforrider, Failed`. Who cancelled is **not** a status — it is
`ride_requests.canceled_by` (`driver|customer|admin`) plus persisted
`cancel_reason`/`cancel_note`.

Transition hooks:
- `COMPLETED` → `end_ride` (`api/rides.rs:1822`), HTTP-driven.
- `CANCELLED_BY_RIDER` / `CANCELLED_BY_DRIVER` → `cancel_ride`
  (`api/rides.rs:1124`; participant-authorized, idempotent, status-guarded) and
  pre-accept `rider_cancel_ride_request` (`api/rides.rs:702`, which only signals
  the dispatcher).
- `NO_DRIVER_FOUND` → **no terminal status exists.** Dispatch simply returns
  `DispatchResult::NoDriversAvailable / MaxAttemptsReached / DeadlineExceeded`
  (`dispatch/state_machine.rs::run`) and publishes a status-1 offer event;
  `ride_requests` rows (created per-offer) are left as-is. Consequence: the
  reservation **reaper is a primary mechanism** for this feature, not a backstop.

## 3. Billing / ledger

No invoice table and no general journal. Subscription billing is
`subscriptions.amount_due` plus a `last_accrued_at` watermark, accrued nightly
by `update_due_amount` (`db/queries/bussines.rs:458`) from a
`tokio_cron_scheduler` job registered in `main.rs:202` (no-ride-no-charge:
≥2 completed rides/day makes the day billable; gated on `is_plan_active`).

An append-only ledger pattern does exist — `driver_wallets` +
`wallet_transactions` with UNIQUE `(reference, reference_id)` idempotency — but
it holds real payout cash (referral rewards). Decision: create a new
`platform_funded_credits` table; promo credits settle against
`subscriptions.amount_due`, not the wallet.

## 4. Money representation

Postgres: `NUMERIC` / `NUMERIC(10,2)` / `NUMERIC(20,2)` KES. Rust entities:
`rust_decimal::Decimal`. Dispatch/booking structs carry whole-KES `i32`; the
booking fare is rounded to the nearest ten.

Defects flagged (per spec §1.4 — matched, not fixed here; migrations proposed
separately):
- `calculate_fare_for_category` does fare math in `f32`/`f64`.
- `db/schemas/ride_request.rs` declares `column_type = "Double"` for `fare`,
  but the column is `NUMERIC(20,2)`.

Resolution (user-approved): new promotions tables store money as **BIGINT whole
KES**; `compute_discount` is pure `i64` whole-KES math (D10's integer-money
intent, at the granularity fares actually have); exact `Decimal ↔ i64`
conversion only at boundaries. Fare columns added to `ride` are `NUMERIC` to
match their siblings.

## 5. Idempotency infrastructure

`redis_store/src/events.rs` provides consumer-group machinery
(`run_event_consumer`: XREADGROUP + PEL, ack-on-success) — but **the backend
runs zero stream consumers**; `RIDE_EVENTS_STREAM` is consumed only by the
external notification service. Idempotency conventions in the codebase are:
status-guarded UPDATEs (cancel path), and UNIQUE anchors
(`beckn_orders (transaction_id, message_id)`,
`wallet_transactions (reference, reference_id)`).

Conflict with spec §7.1 ("settlement is driven from Redis Streams consumers"):
that premise is false today. Resolution (user-approved): settle/release
**inline in the HTTP handlers** that perform the status transition, made
idempotent with status-guarded UPDATEs, with a 5-minute reaper as retry/backstop.

## 6. Admin auth

Private admin plane on a second listener (`Config::admin_bind_addr`, opt-in via
`admin_internal_token`): `admin_handlers` guarded by `admin_internal_auth`
(`X-Internal-Token`, constant-time compare) in `api/admin/mod.rs`. Human
authentication, authorization and the audit trail live in the admin BFF
(`sitwego-admin`). For promotions the core still needs the actor for
`created_by` and its own audit rows, so mutations additionally accept an
`X-Admin-Actor` header set by the BFF.

## Other constraints discovered

- PostGIS is enabled (`pre_init.sql`, `ride_history.sql`) → geo scoping uses a
  `GEOGRAPHY(POLYGON,4326)` column + `ST_Covers`; H3 is not a dependency and is
  not introduced.
- Vehicle types are `VehicleCategory` (`Swift, Standard, Comfort, Xl,
  Executive, Bike, Women, Auto`) — the spec's `cab/auto/boda` names do not
  exist; `promotions.ride_types` stores `VehicleCategory` string values.
- Identity anchors for first-ride abuse control exist: `customer.phone_hash`
  (indexed) and `profile.client_device_id`.
- Beckn-originated rides correlate via `beckn_orders.ride_id`; v1 promotions
  are `sitwego_app`-only and the reservation path checks channel explicitly.
- CI (`.github/workflows/ci.yml`) runs fmt + clippy + release build only —
  **no `cargo test`**. A test job with a PostGIS service container is added as
  part of this feature (spec §11 makes the concurrency tests mandatory in CI).
- IDs are ULIDs in `VARCHAR(26)` (`utils::gen_strings::ulid_string`), not UUIDs.
- Codes: the referral system generates `nanoid` codes
  (`generate_referral_code`, `db/queries/referral.rs:33`) — promotions reuse
  the approach with an unambiguous alphabet (no `0/O/1/I/L`).
