# In-ride chat — Phase 0 findings and plan (WebSocket)

Status: **awaiting approval** (Phase 0 checkpoint). All discovery questions are answered (§8). No code has been changed.

**Transport decisions (2026-10-22, user).**
- The chat uses a **WebSocket** served by backend_api (axum), not gRPC bidi.
- Both apps use the WebSocket client from **[`@mattermost/react-native-network-client`](https://github.com/mattermost/react-native-network-client)** (OkHttp on Android, Starscream on iOS), not RN's built-in `WebSocket`.

The spec's message semantics, invariants and client behaviour are kept.
Only the transport and wire encoding change: §3 maps every gRPC-specific item to its WebSocket equivalent, and §1.5 lists the library constraints that shape the wire protocol.
§2 explains why this is a better fit for this codebase than the spec's gRPC design.

Repos involved:

| Repo | Path | Role in this feature |
|---|---|---|
| backend_api | `~/sit-we-go/backend_api` | Everything server-side |
| notif_test | `~/notif_test` | **Only** its deploy manifests (edge config), since the edge configs live there |
| mobility-captain | `/mnt/c/mobility-captain` | Driver app |
| mobility-customer | `/mnt/c/mobility-customer` | Rider app |

---

## 1. Findings

### 1.1 backend_api

- **HTTP.**
  - axum 0.8 (workspace dep) with no `ws` feature. There is **no WebSocket code anywhere** in the repo.
  - Newer routes follow `/api/<feature>/…` (e.g. `/api/safety/incidents/{id}`), with per-route rate-limit layers (`user_layer`, `high_freq_layer`).
- **Auth.**
  - `auth_middleware` reads `Authorization: Bearer`, then calls `Claims::decode_token`. The token is an HS256 JWT, `sub` = profile id, `exp` = 90 days, with no role claim.
  - It then runs the **revocation** check (Redis, then Postgres; fails open).
  - Expiry and revocation answer `401` + `x-expired-token: true`, which the captain app already treats as session-over.
  - There is no refresh-token flow.
- **DB.**
  - SeaORM + sqlx through `db_store::Database`. Postgres sits behind **pgcat in session mode**, so transactions are safe.
  - IDs are **ULID `VARCHAR(26)`**.
  - Enum-like columns are **`TEXT` + `CHECK`** (`safety_incidents`, `driver_online_sessions`).
- **Migrations.** Raw SQL in `packages/api/migrations/<ts>_<name>.sql`, run by a custom sqlx runner (`src/migrations.rs`). There is **no SeaORM migration crate**.
- **Redis.**
  - fred 10 through `redis_store::RedisConnectionPool`, which sets `Blocking::Error`. A blocking read therefore needs a **dedicated** client; `run_event_consumer` already does this for XREADGROUP.
  - Helpers: `xadd_event`, `publish_message`.
- **Push.**
  - `notif_api` (`GorushClient`, `NotificationBuilder`) is driven through `notif::spawn_notify(db, notif, profile_id, configure)`.
  - Each profile has one `profile.device_token`, and the platform comes from `client_device_type`.
  - Payloads always carry `data.type`. **There is no locale on `profile`.**
- **Jobs.** `tokio_cron_scheduler` in `main.rs::update_subscriptions`; each job is a `jobs/*.rs` with `schedule()`.
- **Shutdown.**
  - `axum::serve(...).with_graceful_shutdown(shutdown_signal())` waits for **Ctrl+C only, not SIGTERM**, so k8s kills the process ungracefully today.
  - axum's graceful shutdown also **does not track upgraded (WebSocket) connections**, so chat needs its own drain.
- **Protobuf.** No prost or protos in backend_api, and **no `protoc`** in the Dockerfile or CI.
- **Observability.**
  - `tracing` with `tag=` fields; alerts are written as "`tag=x` must page".
  - `hotpath` is used for profiling.
  - **No metrics stack**.
- **Tests and CI.**
  - `packages/api/tests/*.rs` run against a real Postgres (`TEST_DATABASE_URL`) and a real Redis (`TEST_REDIS_PORT`), with a shared `tests/common`.
  - CI (`.github/workflows/ci.yml`) provisions **Postgres only**. It runs fmt, clippy `-D warnings`, and `cargo test -p api`.
  - Local lint: `./lint.sh`.
- **Replicas.** api-backend runs **2 replicas** (k8 and helm). Invariant 6 is satisfied with no sticky sessions once the hub is in place.
- **App version.** `profile.backend_app_version` exists but is **never written**, and neither app sends its version.

### 1.2 Ride model

- `dispatch/state_machine.rs` is the **dispatch/offer** machine. It is **not** the ride lifecycle.
- The lifecycle lives in `ride_requests.request_status`:
  - statuses are `New | Accepted | Arrived | Waitingforrider | Inprogress | Completed | Canceled | Expired | Failed`;
  - `RideRequestStatus::ON_TRIP` covers Accepted through Inprogress.
- Transitions are written by **HTTP handlers** in `api/rides.rs`:
  - `accept_ride_request`, which has an idempotent-retry branch;
  - `driver_arrived_at_pickup_location`;
  - `create_ride` (start);
  - `end_ride`;
  - `cancel_ride`, `rider_cancel_ride_request`;
  - and Beckn cancel through `Database::cancel_ride_request`.
- Participants are `ride_requests.customer_id` and `ride_requests.driver_id`.
  - Before acceptance, `driver_id` is only the current offer candidate.
- **No re-dispatch after acceptance**: a driver cancel ends the ride.
  `REASSIGNED` is implemented defensively, triggered when an accept lands for a ride whose open conversation has a different driver.

### 1.3 Mobile apps

- **Android only. Neither repo has an `ios/` directory.**
  iOS is out of scope (§8, Q2).
- The existing gRPC code (hand-written grpc-java in `android/app`, legacy-bridge modules) is **not touched** by this design, so Invariant 10 holds trivially.
- Both apps **already** force `com.squareup.okhttp3:okhttp:5.3.0` in `android/app/build.gradle`, which is what the chosen library needs. RN's own catalog pins Kotlin `2.1.20`, and neither app overrides it.

| | captain | customer |
|---|---|---|
| JWT in JS | `useUserState().token` | `useUserState().token` (AuthProvider) |
| Expiry handling | `isExpiredTokenResponse` → `notifySessionExpired()` | none centralised |
| State | context + react-query + MMKV `Storage` (`lib/store`) | same pattern (`storage/index.ts`) |
| Storage | `react-native-mmkv` v4 | `react-native-mmkv` v4 |
| NetInfo | v12 | v12 |
| i18n | **none** (hard-coded English) | **none** |
| Remote Config | `@react-native-firebase/remote-config` (`RemoteConfigProvider`) | **none** |
| Push tap | `useNotificationHandler.ts` (Firebase messaging) | `hooks/notification.ts` (routes on `data.type`) |
| Sheets | true-sheet + gorhom | true-sheet; active-ride **v2 flag** (`active_ride_v2`) |
| Speed | `DriverLocationProvider` / `lib/store` `speed` | n/a |
| Tests | jest, pure-TS roots only | jest, pure-TS roots only |
| CI | none | none |

Jest can't run from WSL, so app tests were previously verified with a tsc-plus-shim workaround.

### 1.4 Infra (manifests live in notif_test)

- **Edges.** The backend-api host is already proxied by all three edge variants:
  1. k8 / Helm **Envoy Gateway**: HTTPRoute → `api-backend`;
  2. the single-VM **Pingora** proxy: `backend-api.$DOMAIN` → `api-backend:8090`;
  3. **Traefik**: entrypoint `api-backend :8090`, with no `respondingTimeouts`, so the v3 default `readTimeout` of 60s applies.
- **WebSocket upgrades.** Envoy Gateway and Traefik pass `Upgrade: websocket` by default. Whether Pingora forwards upgrades is **unverified** (no explicit handling in `vm/pingora-proxy/src/main.rs`).
- No `terminationGracePeriodSeconds` is set anywhere (default 30s).
- Load tests: `notif_test/loadtest/k6` exists, and k6 has a native WebSocket module.

### 1.5 `@mattermost/react-native-network-client` (v1.11.5, MIT)

Read from the repository source (Android side; iOS is out of reach until §1.3's iOS projects exist):

| Fact | Consequence for this plan |
|---|---|
| A New-Arch TurboModule (`codegenConfig`). There is no Expo config plugin; autolinking is enough because both apps commit `android/`. | It installs like any other native dependency. |
| Requires OkHttp 5 (both apps already have it) and **Kotlin 2.2.21+** "for the interceptor". | Kotlin is unverified: RN pins 2.1.20. If the library doesn't compile on 2.1.20, raising `kotlinVersion` is an app-wide build change and gets its own commit and review. |
| `getOrCreateWebSocketClient(url, {headers, timeoutInterval, enableCompression, …})`. Headers are fixed **per client** at creation; clients are cached by URL. | The `Authorization` header goes in at creation. When the token changes, the client is invalidated and recreated. |
| `send(text)` sends a text frame and rejects if not connected. `sendBinary(base64)` sends a binary frame but ignores the send result. | — |
| **Inbound binary frames are dropped on Android.** The listener only overrides `onMessage(String)`. | **The wire protocol must be text frames.** Binary protobuf is ruled out. |
| Inbound text that parses as a JSON **object** is converted natively into a map, including nested arrays and objects. Ints stay ints, longs become doubles, and `null` becomes `null`. Anything else arrives as the raw string. | **The wire format is JSON objects.** `seq` stays a uint32, so it's exact. JS receives objects, so there is no `JSON.parse`. |
| `onClose` gives `{code, reason}` for server closes. `EOF`/`Connect`/`Socket` failures are reported as a **close 1001 "connection terminated"**. Any other failure, **including an HTTP 401/503 on the upgrade**, arrives as `onError` with only a message string: **no HTTP status**. | Auth and kill-switch failures must be **WebSocket close codes after a successful upgrade**, not HTTP statuses. Server drain uses **1012** so it's distinguishable from the library's synthetic 1001. |
| There is no ping interval (OkHttp default 0), no reconnect, and no network-change callback. OkHttp auto-answers server pings. | Liveness: the server pings every 20s, and the app-level `Ping`/`Pong` timeout detects dead connections on the client. Reconnect and network-change handling are ours (Phase 7: backoff, NetInfo, AppState). |
| `invalidate()` closes every socket but doesn't clear the client cache. Per-client `invalidateClientFor(url)` / `client.invalidate()` does. | The connection layer only uses per-client invalidation. |

---

## 2. Why WebSocket on backend_api

These problems disappear compared with the spec's gRPC design:

- **notif_test needs no auth or Postgres work.** It has no auth (it trusts raw user ids in `token` / `ride-id` metadata), no Postgres, and runs 1 replica because its services aren't replica-safe. It is not used at all.
- **No hand-written native module.** The spec's Phase 6 would have been a generic grpc-java bidi module duplicated in both apps, plus a dedicated channel and a debug screen. It is replaced by an off-the-shelf maintained library (§1.5) and a thin TS wrapper.
- **iOS stays possible later.** iOS is out of scope (Q2), but the library supports it, so the same TS would work there if those projects are ever added.
- **Auth logic is reused.** The handler calls the same `Claims::decode_token` and session-revocation check as `auth_middleware`. It can't sit *behind* the middleware, because the library can't see an HTTP 401 (§1.5). Auth failures become close codes instead.
- **Nothing new at the edge.** There is no new port, host or route type: one more path on the existing backend-api host.

What it costs:
- the axum `ws` feature (`tokio-tungstenite`);
- a custom drain on shutdown;
- edge idle timeouts long enough for persistent connections;
- no reusable "generic gRPC streaming" primitive, which nothing needs today.

---

## 3. Spec items, translated to WebSocket

| Spec (gRPC) | This plan (WebSocket) |
|---|---|
| `rpc Connect(stream ClientFrame) returns (stream ServerFrame)` | `GET /api/rides/{ride_id}/chat` → WebSocket upgrade. **Text frames, each one JSON object**: `{"t":"join",…}`, `{"t":"message",…}` and so on. It's a serde tagged enum in Rust and a discriminated union in TS. The frame and field set is exactly the spec's `ClientFrame` / `ServerFrame`. |
| `chat.proto` contract | `docs/ride-chat/PROTOCOL.md`, plus **golden JSON fixtures** in `packages/api/tests/fixtures/ride_chat/`. The Rust tests round-trip them through serde, and the identical fixture files in each app round-trip them through the TS codec, so contract drift fails a test on both sides. Timestamps are epoch-ms integers. |
| `rpc ListMessages` | `GET /api/rides/{ride_id}/chat/messages?after_seq=&limit=` returning JSON (repo REST convention), participant-only, behind `auth_middleware` (normal HTTP client, so a 401 is visible) |
| Auth interceptor | The upgrade handler reads `Authorization: Bearer` and calls `Claims::decode_token` + the session-revocation check (made `pub(crate)`). It always upgrades, then closes on failure (§1.5) |
| `UNAUTHENTICATED` | Close **4401** (reason `expired` or `invalid`), either right after the upgrade or when the JWT `exp` passes mid-session |
| `PERMISSION_DENIED` | Close **4403**, sent after a `Join` from a non-participant |
| `INVALID_ARGUMENT` (first frame not Join, or an undecodable frame) | Close **4400** |
| `UNAVAILABLE` (kill switch / overload) | Close **1013** (Try Again Later) right after the upgrade |
| `Closed{reason}` then status OK | App-level `Closed{reason}` frame, then close **1000**; drain is `Closed{RECONNECT}` then close **1012** |
| `max_decoding_message_size(16 KiB)` | `WebSocketUpgrade::max_message_size(16 * 1024)` / `max_frame_size` |
| HTTP/2 keepalive 20s / 10s, tcp keepalive 30s (Invariant 9) | Server sends a WS **ping every 20s** and closes if no pong arrives within 10s, plus the app-level `Ping`/`Pong` frames. TCP keepalive 30s is set on the listener socket |
| "No deadline on the bidi call" | No timeout on the upgrade route: the `tower-http` request timeouts (if any) are not applied to it |
| SIGTERM → `Closed{RECONNECT}` → `serve_with_shutdown` | SIGTERM → cancel the chat token → each session sends `Closed{RECONNECT}` + close 1012 → wait (≤10s) for the session count to reach 0 → axum graceful shutdown |
| Native bidi module (Phase 6) | **Replaced** by `@mattermost/react-native-network-client`'s `WebSocketClient`, wrapped by a TS `transport.ts` |
| `UNAUTHENTICATED` → refresh token, reconnect once | There is no refresh endpoint and the JWT lives 90 days, so 4401 runs each app's **existing session-expired flow** |

Close codes are summarised in the RUNBOOK.

The client outcome table becomes:
- **Stop:** `RIDE_ENDED`, `REASSIGNED`, 4403, 4400.
- **Back off and reconnect:** `RECONNECT`, 1012, 1013, the library's synthetic 1001, `onError` (no code), ping timeout.
- **Session-expired flow:** 4401.

---

## 4. Decisions

| Decision | Resolution |
|---|---|
| Transport | WebSocket on backend_api (user decision) |
| Wire encoding | **JSON text frames.** Forced by the library: binary frames can't be received on Android (§1.5). There is no protobuf, prost, protox or `@bufbuild` anywhere. The contract is `PROTOCOL.md` plus golden fixtures tested on both sides (§3). |
| WebSocket client | `@mattermost/react-native-network-client` (user decision), one client per `wss://…/api/rides/{ride_id}/chat` URL |
| Native channel / bridge encoding / native protobuf | Not applicable: no app-owned native code |
| Client code placement | **Per-app identical module** (separate repos, no monorepo): `src/lib/rideChat/` (captain) and `src/rideChat/` (customer), kept byte-identical, with a header comment naming the twin |
| Read-only window | 24 h after `closed_at` (`CHAT_READONLY_WINDOW_HOURS`) |
| Retention | 90 days (`CHAT_RETENTION_DAYS`) |
| System messages | None |

---

## 5. Spec deviations (following the codebase)

1. **Transport and encoding.** WebSocket with JSON text frames instead of gRPC and protobuf (§3, §1.5).
2. **ID types.** Conversation, ride, driver and rider ids are `VARCHAR(26)` ULIDs. `client_msg_id` stays `uuid` (clients send UUIDv7). The FK targets `ride_requests(id)`.
3. **Enum columns.** `sender_role`, `kind` and `close_reason` are `TEXT` + `CHECK`, not `smallint`.
4. **Migration format.** Raw SQL migration, not a SeaORM migration crate.
5. **No proto file.** The spec's `chat.proto` becomes `docs/ride-chat/PROTOCOL.md` plus golden JSON fixtures. Field names and enum values are kept: enums are the spec's names without the prefix, in snake case (`ROLE_DRIVER` → `"driver"`, `CLOSE_REASON_RIDE_ENDED` → `"ride_ended"`).
6. **Lifecycle hooks.** They go in the `rides.rs` handlers and Beckn cancel, not `state_machine.rs` (§1.2). A **repair sweep** inside the retention job closes any open conversation whose ride is terminal.
7. **Push language.** Push titles and quick-reply labels are always English, because the server has no locale (the spec's fallback).
8. **i18n.** There are no i18n files, so a chat-local `strings.ts` with `en` and `sw` tables, chosen from the device locale (`Intl`), is added. The Swahili entries are marked `// TODO(sw-review)`.
9. **Expo prebuild.** No app-owned native code is added. The library autolinks, so there is no config plugin to write.
10. **SIGTERM.** Adding SIGTERM handling also gives the axum server a graceful shutdown, where today SIGTERM kills it outright. This is deliberate and documented.
11. **Token expiry.** There is no token refresh, so expiry runs the existing session-expired flow (§3).
12. **Presence uses a sorted set, not a plain set.** With a plain set and a key-level `EXPIRE`, a session on a replica that died never runs `SREM`, and stays "online" for as long as any other session keeps refreshing the key. That would silence push to someone who is really offline and use up the 3-session cap. Scoring members by last-seen time lets each one expire on its own after 60s. Overlapping reconnects still work as the spec intends.

---

## 6. Implementation plan

Each step is one commit and must build, pass `./lint.sh api`, and pass its tests.
All backend code goes in `packages/api/src/chat/`.

### Phase 1 — Contract
1. `chat/frames.rs`: serde tagged enums `ClientFrame` / `ServerFrame` and the spec's messages and enums. Add `docs/ride-chat/PROTOCOL.md` and golden fixtures in `tests/fixtures/ride_chat/*.json`, with a round-trip test.
2. `chat/quick_replies.rs`: the allowed codes per role, plus English labels for push. Unit tests.

### Phase 2 — Database
3. Migration `ride_conversations` and `ride_conversation_messages` (adapted per §5):
   - a partial unique index for one open conversation per ride;
   - an index on `closed_at`.
4. `db/queries/ride_chat.rs` (`RideChatQueries` on `Database`, following the `online_tracking` / `safety` convention, not the originally planned `chat/repo.rs`):
   - `open_for_assignment` and `close` (idempotent);
   - `send`, implementing the spec's four-step transaction with a retry on unique violation;
   - `after(seq)`, `mark_read`, `current_for_ride`.
   - Integration tests: idempotency (sequential and concurrent) and gapless seq under 50 concurrent sends.
5. `jobs/chat_retention.rs`, daily: delete conversations closed more than `CHAT_RETENTION_DAYS` ago, and run the repair sweep. Config keys go in `config.rs`.

### Phase 3 — Backend chat service
6. `hub.rs`:
   - `XADD chat:events MAXLEN ~ 100000`;
   - one reader per process with plain `XREAD BLOCK 5000` on a **dedicated** fred client, starting at `$` and resuming from the last id with backoff;
   - a `DashMap<conv, broadcast::Sender<Arc<HubEvent>>>` (capacity 128) with a 60s sweep.
   - Test: two hub instances on one Redis (the cross-replica case).
7. `presence.rs`: a **sorted set** `chat:online:{cid}:{role}` of session ids scored by last-seen time (`ZADD` on join and ping, `ZREM` on leave, members older than 60s pruned). It deviates from the spec's plain set + `EXPIRE 60` (see §5). Provides the count for the 3-session cap and `is_online` for push.
8. `limits.rs`: body normalization (trim, strip control characters except `\n`, reject empty, more than 500 chars → `TOO_LONG`), a token bucket of 10 per 10s, and typing throttled to one per 2s. Unit tests.
9. `session.rs`, transport-free: it takes `Stream<Result<ClientFrame,E>>` and an `mpsc::Sender<SessionOut>` (`Frame(ServerFrame)` or `Close(code)`).
   - Join and authorization, including the read-only window and `REASSIGNED`.
   - Subscribe, then load the backlog, deduping by `hw`.
   - The loop handles Send, Typing, Read and Ping, resyncs on lag, and enforces the JWT `exp` timer and the shutdown token.
   - Unit tests use an in-memory repo, hub and presence.
10. **New workspace crate `packages/ws_server`** (user request, 2026-10-22). It holds the generic, chat-agnostic WebSocket plumbing, so other features can reuse it. It depends on axum with the `ws` feature (enabled here), tokio, tokio-util, serde and serde_json. It knows nothing about chat, rides or auth.
    - `Codec`: JSON text frames to and from any `Serialize`/`DeserializeOwned` pair. Binary or undecodable frames become a protocol error.
    - `serve(socket, limits, handler)`: turns an upgraded axum `WebSocket` into a `Stream<Item = Result<In, FrameError>>` plus an `mpsc::Sender<Outgoing<Out>>`, where `Outgoing` is `Frame(Out)` or `Close(code, reason)`. This is exactly the shape the transport-free chat session consumes.
    - Heartbeat: a server ping every 20s, closing if no pong arrives within 10s (configurable).
    - Message and frame size limits.
    - `CloseCode`: the standard codes plus application codes `4000–4999`.
    - `Drain`: a registry of live sockets built on a `CancellationToken` and a live count. `drain(timeout)` fires every socket's signal and waits, bounded, for the count to reach 0. Each handler picks its own close code (chat sends `closed{reconnect}` + 1012). Once draining, new sockets are refused.
    - Unit and integration tests use a real `tokio-tungstenite` client, covering ordering, oversize frames, binary frames, a missed pong, and drain.
11. **Chat wiring in `api`**:
    - `chat/ws.rs`: the upgrade handler is **not** behind `auth_middleware`. It always upgrades, then authenticates with `Claims::decode_token` plus the revocation check and closes **4401** on failure. It hands the socket to `ws_server::serve` with the chat session as handler and applies the chat close-code mapping (§3).
    - `chat/http.rs`: `ListMessages` as a REST route behind `auth_middleware`. Both routes are registered in `api/mod.rs`, with no request timeout on the upgrade route.
    - `main.rs`:
      - `shutdown_signal` gains SIGTERM;
      - `Drain::drain(1012, 10s)` runs before axum shutdown, and each session sends `Closed{RECONNECT}` first;
      - no TCP keepalive change: the WebSocket ping every 20s with a 10s pong deadline already detects dead peers, and changing the listener would affect every HTTP connection;
      - the kill switch `RIDE_CHAT_ENABLED` (close 1013 right after the upgrade).
    - Tests: auth close codes, and graceful shutdown where every session receives `Closed{RECONNECT}`.

### Phase 4 — Lifecycle integration
12. `accept_ride_request`: open a conversation. If a different driver's conversation is open, close it as `REASSIGNED` and publish `Closed`. The retry branch is a no-op.
13. `end_ride`, `cancel_ride`, `rider_cancel_ride_request` and Beckn cancel: close with `RIDE_ENDED` and publish after commit. Status writes aren't transactional today, so chat close runs right after the status write, and the repair sweep covers any gap.

### Phase 5 — Push fallback
14. `chat/push.rs`: after commit, if the recipient's presence set is empty, call `spawn_notify` with:
    - an English title;
    - the body truncated to 100 chars, or the quick-reply label;
    - data `{type:"ride_chat", ride_id, conversation_id, seq}`;
    - high priority, and the Android tag/collapse set to `conversation_id`.

    It is never sent for typing or read events, and its errors are only logged. Tests use a fake Gorush endpoint.

### Phase 6 — Transport on `@mattermost/react-native-network-client` (replaces native bidi)
15. Install the library in both apps and build Android. If it needs Kotlin ≥ 2.2.21, the `kotlinVersion` bump is its **own commit**, with a full smoke test of existing features (gRPC streams, maps, location services) before anything else lands.
16. Both apps get `rideChat/transport.ts`, wrapping `getOrCreateWebSocketClient(url, { headers: { Authorization } })`:
    - `send` uses `JSON.stringify`; inbound frames arrive as native-parsed objects and are validated by the TS codec;
    - frames queued before `onOpen` are flushed in order;
    - `onClose` fires **exactly once** per connection, normalising the library's three exit paths into one `{code, reason}` event: `onClose`, the synthetic 1001, and `onError` with no code (→ `code: 1006`);
    - teardown and token change use per-client `invalidate()` only (§1.5);
    - plus `FakeTransport` for tests and the shared golden fixtures.
    - Dev check: a `__DEV__` screen that sends 100 frames each way in order, cancels mid-stream, survives a server abort, and toggles airplane mode, against a local backend.

### Phase 7 — Shared TS client (identical in both apps)
17. Modules:
    - `connection.ts`: states, Ping every `ping_interval_secs`, a 10s pong timeout, full-jitter backoff 0.5–30s, and immediate retry on NetInfo or AppState events;
    - `outbox.ts` in MMKV;
    - `store.ts`, keyed `(conversationId, seq)`, with gap detection that reconnects with `Join(lastSeq)`;
    - `useRideChat.ts` (`useSyncExternalStore`);
    - `strings.ts`.

    Each app's jest `roots` gets the folder, and the spec's seven test scenarios are covered.

### Phase 8 — UI
18. Captain:
    - `RideChatButton` with an unread badge;
    - a chat sheet with large quick-reply chips;
    - a speed lock (above 10 km/h, quick replies only);
    - TTS (needs `expo-speech` as a new dependency) with a setting that defaults on;
    - an in-app banner and haptics.
19. Customer: self-contained `RideChatButton` and `RideChatSheet` (true-sheet), mountable from both the v1 and v2 active-ride layouts, plus the banner.
20. Version gating:
    - Apps report their version in the existing `update_device_info` call (`api/profile.rs:41`) as a new optional field, written to `profile.backend_app_version`.
    - `chat_available` = kill switch on AND rollout bucket AND counterpart version ≥ `CHAT_MIN_VERSION_{CAPTAIN,CUSTOMER}`.
    - It is added to `AcceptedRideResp` and `get_accepted_ride_by_driver`, and to the customer's active-ride payload (that endpoint gets confirmed at the start of this step).
21. Push-tap routing for `type: "ride_chat"` in both apps.

### Phase 9 — Infra (Pingora VM; manifests in `notif_test/vm`)
22. Edge (`vm/pingora-proxy`):
    - Pingora 0.5 proxies HTTP/1.1 `Upgrade` natively. OkHttp always negotiates HTTP/1.1 for WebSockets, so the `enable_h2()` listener is no obstacle.
    - `HttpPeer` read/idle timeouts are unset (none) in `upstream_peer`. Traffic flows both ways every ≤20s anyway (server ping, app `Ping`).
    - **Verify** end to end with `vm/local-test.sh`: a chat socket through `backend-api.sitwego.test:443` stays up for 15 minutes and survives an api-backend restart (drain 1012 → reconnect).
    - Only if verification fails: set explicit `peer.options` timeouts for the chat path.
    - Envoy Gateway and Traefik aren't production. They get no changes; the RUNBOOK lists what they would need.
23. Compose (`vm/docker-compose.yml`, `api-backend`):
    - `stop_grace_period: 30s` (default 10s);
    - `ulimits.nofile: 65536`.
24. `docs/ride-chat/RUNBOOK.md`.

### Phase 10 — Tests
25. `packages/api/tests/ride_chat.rs` covers the 8 integration scenarios against real Postgres and Redis, including cross-replica with two hubs and real WebSocket round-trips. CI gains a `redis:7` service.
26. A k6 WebSocket script in `notif_test/loadtest/k6/ride_chat.js`; the results go in the RUNBOOK. The manual device matrix is the user's to run, **on Android only** (Q2).

### Phase 11 — Observability and rollout
27. Metrics are structured `tracing` events with `tag=chat_*` (Q3):
    - session open and close (with reason / close code);
    - send;
    - delivery and ack `latency_ms`;
    - lagged resync;
    - push fallback;
    - hub reader error.

    Fields carry `conversation_id`, `ride_id` and `seq`, never the body.

    Alerts in the RUNBOOK are written in the repo's existing form ("`tag=chat_hub_reader_error` must page"). Delivery p95 is computed from the `latency_ms` field of `tag=chat_delivery`.

    Flags (Q4):
    - The captain uses Remote Config `ride_chat_enabled`.
    - The customer has **no client flag**: it's gated only by the server-side `chat_available` (kill switch `RIDE_CHAT_ENABLED` + `RIDE_CHAT_ROLLOUT_PERCENT`, bucketed on the ride id).
    - Rollout 5% → 25% → 100% is the env var.

---

## 7. Checklist

- [x] P0 Q1–Q5 answered (2026-10-22)
- [x] P0 PLAN.md approved (2026-10-22)
- [x] P1 JSON frames + PROTOCOL.md + golden fixtures · quick-reply codes
- [x] P2 migration · repo + idempotency/gapless tests · retention + repair job
- [x] P3 hub · presence · limits · session · `packages/ws_server` crate · chat ws + REST + shutdown drain + kill switch
- [x] P4 accept/reassign hook · end/cancel hooks
- [x] P5 push fallback
- [ ] P6 install network-client (+ Kotlin bump if needed) · transport.ts (×2) + dev check
- [ ] P7 TS client + unit tests (×2)
- [ ] P8 captain UI · customer UI · version gating (server side done) · push-tap routing
- [ ] P9 Pingora upgrade verification · compose grace/ulimits · RUNBOOK (written)
- [ ] P10 integration tests in CI (done, Redis added) · k6 load · manual matrix (user)
- [ ] P11 metrics/alerts · flags · rollout

---

## 8. Resolved questions (2026-10-22)

| # | Question | Answer |
|---|---|---|
| Q1 | Where the chat service lives | backend_api (follows from the WebSocket decision) |
| Q2 | iOS | **No iOS.** Scope is Android only. iOS items drop out of Phase 6, the manual matrix and the Definition of Done. |
| Q3 | Metrics | `tracing` events, `tag=chat_*` (step 27) |
| Q4 | Customer flag | Server-side `chat_available` only; the customer app gets no Remote Config |
| Q5 | Production edge | **Pingora VM** (Phase 9) |

### Consequences of Q5 (production is the single VM)

- **One api-backend container.**
  - Invariant 6 holds trivially in production.
  - The hub is still built and tested for N replicas (two hubs in the integration test), so a second instance later needs no chat changes.
- **No rolling deploy.** `deploy.sh` runs `docker compose up -d`, which stops the old container before starting the new one. A deploy is therefore:
  1. SIGTERM;
  2. every session gets `Closed{RECONNECT}` + 1012;
  3. a gap of a few seconds while the new container starts, during which clients back off and outboxes hold unsent messages;
  4. clients rejoin with `last_seq`.

  The Definition-of-Done check becomes "zero lost or duplicated messages across a **restart** during live chats". Messages can't be lost (outbox + gapless seq). Only a delivery *pause* is visible. A true rolling deploy would need a second api-backend instance behind Pingora; that's out of scope and can be a follow-up.
- **Today's deploys hard-kill the API.** The `api` binary is PID 1 in its container (`ENTRYPOINT ["/usr/local/bin/api"]`, no init) and has no SIGTERM handler, so the kernel ignores SIGTERM. Every deploy waits Docker's 10s and then SIGKILLs. Step 11's SIGTERM handler fixes that for the whole API as a side effect, and step 23 raises the grace period to 30s.

Not blocking: the **existing** gRPC services in notif_test accept unauthenticated user ids as identity. That's out of scope here, and the chat doesn't use them.
