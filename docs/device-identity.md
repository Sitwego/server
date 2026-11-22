# Device identity — operator and engineering notes

Multi-account prevention for drivers. Built in stages on purpose: each one is
independently shippable, and the later ones are only built if the data from the
earlier ones says they are worth their false-positive cost.

| Stage | What it does | Status |
|---|---|---|
| 0 | National ID / passport uniqueness at approval | **Shipped** |
| 1 | Device hash, log-only | **Shipped** (server + client) |
| 2 | Read the data and decide | **Not started** — needs 3–4 weeks of Stage 1 data |
| 3 | Enforce | **Built, shipped in `shadow`** — do not set `enforce` without a Stage 2 finding |

Nothing in Stage 1 blocks, rejects, deactivates, or changes anything a driver
can see. It exists to answer one question: does one-person-many-accounts abuse
actually happen here, and at what rate?

---

## Stage 1 discovery findings

**There is no device table.** Push identity is three nullable columns on the
shared `profile` row — `device_token`, `client_device_type`, `client_device_id`
— one row per profile, no index. A driver logging in on a second phone silently
overwrites the first one's push token. So there was no existing device→driver
mapping to hang this off, and `device_hash` went on `driver` instead, beside the
Stage 0 person keys (`national_id_canonical`, `passport_no_canonical`).

**Secrets are plain environment variables** (`envy` + `dotenv`, see
`config/config.rs`). There is no vault. The pepper is `DEVICE_HASH_PEPPER`.

**The client already sends a device id.** `LoginData.device_id` has been in the
login payload all along and was discarded server-side. Stage 1 therefore needed
no request-shape change at all.

---

## What the client sends — resolved

`mobility-captain` now sends the Android SSAID, via `src/lib/deviceId.ts`:

```ts
Application.getAndroidId()   // expo-application, Android only, guarded + try/catch
```

**Before this, it sent the hardcoded string `"some-device-id"`** — the same
literal for every driver on every device. Had the pepper been set while that was
live, every driver would have hashed to one value and every activation would
have looked like a collision with the entire fleet. The pepper defaulting to
empty is what made that harmless.

SSAID survives reinstalling the app and clearing app data, which is the whole
point: an identifier that resets on reinstall cannot see someone re-registering
after being removed. It resets on a factory reset, and it changes if the APK
**signing key** changes — so moving to Play App Signing, or re-keying the app,
silently restarts the dataset from zero, exactly like rotating the pepper.

Deliberately not used: the advertising id (Play policy forbids linking GAID to
persistent identifiers for this purpose), and IMEI/serial/MAC (unavailable to
normal apps since Android 10, and a policy violation to attempt).

## ⚠ Coverage fills slowly — read this before starting the Stage 2 clock

The hash is written **on login only**, and drivers rarely log in:

- the JWT lasts **90 days** (`auth_token.rs`), and
- the app persists the session, so a logged-in driver never re-authenticates.

In a 3–4 week window you will therefore capture new signups, reinstalls, and
whoever's token happened to expire — **not the existing fleet**. Collision
counts read as a share of *approvals* stay meaningful, since an approval implies
a recent signup and so a recent login. But do not read low absolute numbers as
"the abuse isn't happening" when they may only mean "most drivers haven't logged
in since this shipped".

Expiry now actually produces a login. It previously did not: the backend has
always answered an expired token with `401` plus `x-expired-token: true`
(`auth_middleware.rs`), and the app ignored the header — so a driver whose token
ran out sat in a signed-in app where every request failed, with no route back to
the login screen. `mobility-captain` now logs them out and sends them to it.
That closes the loop, but it does not accelerate it: the fleet still turns over
at whatever rate 90-day tokens expire.

If the sample turns out too thin, the widening option is to record the hash on
an authenticated endpoint the app hits often — the obvious candidate is
`PUT /api/profile/device-info`, though note `useUpdatePushToken` in the client
currently has **no callers**, so that endpoint appears to be dead today.

Minor, and moot while the fleet is Android-only: nothing sets
`profile.client_device_type`, so the server-side iOS guard that reads it treats
everyone as Android. The client's `Platform.OS` check is the real protection.

## What is stored

`HMAC-SHA256(DEVICE_HASH_PEPPER, "android:" || ssaid)` — 32 bytes in
`driver.device_hash`, plus `driver.device_seen_at`.

Keyed, not a plain digest. An Android SSAID is a 64-bit value, so an unkeyed
hash of one can be reversed by enumerating the whole space; anyone with a copy
of the `driver` table would recover every raw identifier. The pepper lives only
in the server environment, which is what makes the stored bytes useless without
it.

**The raw identifier is never stored or logged.** It exists only inside
`api::captain::login_driver`, which hashes it immediately; the database layer's
functions take `&[u8]`, so it has no route into a query even by accident.

**Never rotate the pepper.** Rotation does not re-key anything — it silently
invalidates every stored hash and resets the dataset to empty while appearing to
have worked. If rotation ever becomes genuinely necessary, add a `hash_version`
column at that point.

Empty `DEVICE_HASH_PEPPER` (the default) disables hashing entirely: logins still
succeed, nothing is recorded. A pepper shorter than 32 bytes is refused with a
warning rather than accepted — HMAC takes a key of any length, so a two-
character pepper would work perfectly and protect nothing.

### Where it is written

- **Login** (`POST /login-driver`) — after the credential check, so nobody can
  write a hash onto another account by guessing a phone number. Overwrites
  freely: no history, no binding, no release semantics. Best-effort; a failure
  is logged (`tag=device_hash_write_failed`) and never blocks the login.
- **Activation** (`POST /admin/drivers/{id}/activate`) — after the driver is
  already live, looks for other *activated* drivers sharing the hash and appends
  one `device_collisions` row if any exist. Logged as `tag=device_collision`.

iOS is dropped in SQL, via `profile.client_device_type`: `getAndroidId()`
returns something unrelated on iOS and storing it would fill the dataset with
values that are not device identities. An unknown or absent platform is treated
as Android, which is what the fleet is.

---

## Stage 2 — the decision gate

Wait 3–4 weeks after Stage 1 is live **and the client is confirmed to send
SSAID**. Then answer three questions and write the answers down here, with the
date and the numbers.

**Q1 — Volume.** As a share of approvals in the window:

```sql
SELECT count(*) FILTER (WHERE context = 'kyc_approval') AS collisions,
       count(DISTINCT device_hash) AS devices
  FROM device_collisions
 WHERE detected_at > now() - interval '30 days';
```

**Q2 — Composition.** Inspect 20 collisions by hand and sort each into: genuine
account sharing; ban evasion; a borrowed phone at a recruitment drive; family
sharing a handset; your own staff testing.

```sql
SELECT driver_id, other_driver_ids, detected_at
  FROM device_collisions
 WHERE context = 'kyc_approval'
 ORDER BY detected_at DESC
 LIMIT 20;
```

**Q3 — Cost.** For the genuine-abuse subset only, multiply by the monthly
subscription. That is what Stage 3 recovers per month.

### Decision table

| Finding | Action |
|---|---|
| Collisions < 1% of approvals | **Stop.** Keep logging. Stage 3 is not worth its false-positive cost. |
| 1–5%, mostly benign sharing | Keep logging. Revisit in a quarter. |
| > 5%, or a clear abuse pattern | Build Stage 3. |
| Any scripted/emulator registration | Build Stage 3 with Play Integrity. |

### Finding

> _Not yet recorded. Stage 2 has not been run._

---

## Stage 3 — built, and switched off

The code exists; the enforcement does not run. `DEVICE_ENFORCEMENT_MODE`
defaults to `shadow`, which is exactly what Stage 1 already did — detect,
record, activate anyway. **Deploying Stage 3 changes nobody's outcome.**

| Mode | Behaviour |
|---|---|
| `off` | Detect nothing. A kill switch, not a resting state — it also stops the dataset Stage 2 reads. |
| `shadow` *(default)* | Detect, record, log `tag=device_would_block`, activate anyway. |
| `enforce` | Refuse the activation with a `409`. |

It is an env var, so flipping it needs a **restart, not a deploy** — the
distinction that matters when the rule turns out to be too tight at 2am. A
value that is not one of the three falls back to `shadow` with a warning, never
to `enforce`: a typo must not be the reason drivers start being refused.

### What enforcement actually does

At activation, before `activated` is flipped: if this driver's handset is
already used by another **activated** driver, the activation is refused. The
driver stays exactly where they were — un-activated, documents approved,
awaiting a human. **No ban, no deactivation, no blocked login**, and nothing
driver-facing names the signal.

Detection runs *before* the flip on purpose. Once `activated` is true there is
nothing left to withhold, and the strongest outcome this is allowed to reach is
"leave this one for a person".

If the check itself errors, the driver goes live. A fraud control that is down
must not become an onboarding outage.

### The appeal path

`POST /admin/drivers/{id}/activate` with `"override_device_collision": true`.

This has to exist. A shared handset is not proof of anything — family, a
borrowed phone at a recruitment drive, staff testing — so without a way for an
admin to say "I looked at both accounts and this one is genuine", a wrongly
caught driver is stuck forever and the rule is worse than no rule.

**Every override is logged as `tag=device_override`. That count, against
`tag=device_blocked`, IS the false-positive rate.** If the two track each other,
the rule is wrong and should go back to `shadow`.

### The transfer path

A driver who buys a new phone is never re-examined, because the rule fires at
approval only and their approval already happened. Login always takes the new
hash and can never block — that is asserted directly in
`tests/device_identity.rs`. Without this, every handset upgrade would become a
support escalation.

### Time-to-resolution

`device_collisions.resolved_at` is stamped when a held driver is successfully
activated, so the metric falls out of the existing workflow:

```sql
SELECT count(*)                       AS resolved,
       avg(resolved_at - detected_at) AS mean_time_to_resolve,
       max(resolved_at - detected_at) AS worst
  FROM device_collisions WHERE resolved_at IS NOT NULL;

-- still stuck, which is the expensive kind of false positive
SELECT count(*), min(detected_at)
  FROM device_collisions WHERE resolved_at IS NULL;
```

### Before setting `enforce`

1. Answer Stage 2 above — write the finding down.
2. Read `tag=device_would_block` as a share of approvals over the window.
3. Confirm the client is released and drivers are actually logging in, or the
   hashes are too sparse for any of this to mean anything.
4. Play Integrity is **not** implemented. It was conditional on Stage 2 finding
   scripted or emulator registration, and Stage 2 has not run.

## Compliance

A device identifier linked to an identified driver is personal data under
Kenya's Data Protection Act 2019. Logging-only does **not** exempt it, so these
apply from Stage 1, not from Stage 3:

- **Privacy policy** — disclose collection, purpose (fraud prevention and
  account security), and retention.
- **Play Console Data Safety** — declare "Device or other IDs" as collected,
  purpose *Fraud prevention, security, and compliance*. mobility-captain already
  carries background-location scrutiny; an undeclared identifier is an
  enforcement risk on an app that cannot afford to be pulled.
- **Retention: 12 months** for `device_collisions`. Nothing reaches that age
  until 12 months after launch, so the reaper is deliberately not built yet —
  but it is owed before then:
  ```sql
  DELETE FROM device_collisions WHERE detected_at < NOW() - INTERVAL '12 months';
  ```
- **Erasure requests** — retaining the hash under a fraud-prevention basis is
  arguable but needs counsel sign-off. Flagged, not decided in code.

---

## Rolling back

`packages/api/rollback/202608231200000_driver_device_hash_rollback.sql`.

Unlike the Stage 0 rollback, **this one loses data**: `device_hash` cannot be
recomputed from anything the database holds. Dump the tables first if the intent
is to roll back code rather than to abandon the experiment — the rollback file
carries the `\copy` commands.
