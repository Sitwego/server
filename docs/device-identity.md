# Device identity — operator and engineering notes

Multi-account prevention for drivers. Built in stages on purpose: each one is
independently shippable, and the later ones are only built if the data from the
earlier ones says they are worth their false-positive cost.

| Stage | What it does | Status |
|---|---|---|
| 0 | National ID / passport uniqueness at approval | **Shipped** |
| 1 | Device hash, log-only | **Shipped** |
| 2 | Read the data and decide | **Not started** — needs 3–4 weeks of Stage 1 data |
| 3 | Enforce | **Conditional on Stage 2** |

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

## ⚠ Before Stage 2 can be read: confirm what the client sends

**This is unresolved and it decides whether the collected data means anything.**

The server hashes whatever arrives in `device_id`. Whether that is a *device*
identity or an *install* identity is a property of the driver app, and it has
not been verified:

| If the app sends | Then a collision means | Verdict |
|---|---|---|
| `DeviceInfo.getAndroidId()` (SSAID) | two accounts on one handset | **usable** |
| a per-install UUID | two accounts on one *install* | undercounts badly — survives neither reinstall nor app-data clear, so it cannot see ban evasion at all |
| the FCM / push token | almost nothing | unusable; it rotates on its own |

If it is not SSAID, the required client change is:

```ts
const ssaid = Platform.OS === 'android' ? await DeviceInfo.getAndroidId() : null;
```

sent in the existing `device_id` field on login. `react-native-device-info`,
no Nitro module. Guard on `Platform.OS`; failure must be non-fatal and silent —
if the call throws, log in normally with no id.

**Do not start counting the 3–4 weeks until this is confirmed.** Reading Stage 2
off install-scoped data would answer the wrong question convincingly.

---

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

## Stage 3 — only against a Stage 2 finding that calls for it

If built, these are required alongside it and none is optional:

- **Transfer path.** A driver logging in on a new handset with a valid OTP
  silently takes over the hash. No cap, no review, no support ticket — without
  this, every driver who buys a phone becomes a support escalation.
- **Appeal path.** A generic "contact support" message in-app. Track
  time-to-resolution; that number is what tells you the rule is too tight.
- **Shadow flag.** `device_enforcement_mode: off | shadow | enforce`,
  togglable at runtime without a deploy.
- The maximum automated outcome remains `pending_review`. Never a ban, never a
  deactivation, never a blocked login.

---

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
