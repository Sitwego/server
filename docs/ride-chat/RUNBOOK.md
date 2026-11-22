# Ride chat runbook

Operating the in-ride chat between a rider and their driver. The design is in [PLAN.md](PLAN.md) and the wire contract is in [PROTOCOL.md](PROTOCOL.md).

## What runs where

- **Socket:** `GET wss://backend-api.<domain>/api/rides/{ride_id}/chat`, served by the `api` binary, on the same port as the REST API.
- **History:** `GET /api/rides/{ride_id}/chat/messages`, behind normal auth.
- **Postgres:** `ride_conversations` and `ride_conversation_messages` are the record.
- **Redis:**
  - `chat:events` stream: cross-replica fan-out, `MAXLEN ~100000`;
  - `chat:online:{conversation}:{role}` sorted sets: presence;
  - `rl:token_bucket:user:{id}:chat_send`: the send limit.
- **Push:** the existing Gorush client, Android channel `ride-chat`. The data is `{category: "ride_chat", type: "ride_chat", ride_id, conversation_id, seq}`, all strings (FCM requires it). The driver app routes taps on `category`, the rider app on `type`.

## Configuration

All keys are environment variables read into `config::Config`. The server has to be restarted for changes to take effect.

| Variable | Default | Meaning |
|---|---|---|
| `RIDE_CHAT_ENABLED` | `false` | **Kill switch.** Off: sockets close with 1013 right after the upgrade, `chat_available` is false everywhere, and the hub reader doesn't start. Conversations are still opened and closed with rides, so turning it on mid-ride works. |
| `CHAT_ROLLOUT_PERCENT` | `100` | Share of rides (bucketed by ride id) that offer chat. |
| `CHAT_MIN_VERSION_CAPTAIN` | empty | Oldest driver-app version offered chat. Empty means any build that reports a version. |
| `CHAT_MIN_VERSION_CUSTOMER` | empty | Same, for the rider app. |
| `CHAT_READONLY_WINDOW_HOURS` | `24` | How long participants can still read a chat after the ride ends. |
| `CHAT_RETENTION_DAYS` | `90` | How long after a ride ends its chat is deleted (see Retention). |

These are code constants. Changing them needs a release:

| Setting | Value |
|---|---|
| Message body | 1–500 characters after trimming |
| Frame size | 16 KiB |
| Send rate | 10 per 10s per sender, Redis token bucket, fail-open |
| Typing events | 1 per 2s per session |
| Concurrent sessions | 3 per user per conversation |
| Server WebSocket ping | every 20s, closes after 10s with no pong |
| Client `ping` interval | `ping_interval_secs` = 20 |
| Presence TTL | 60s after the last ping |
| Join timeout | 10s |
| Drain on shutdown | 10s |

## Timeouts and the edge (production: the Pingora VM)

- **Pingora** (`notif_test/vm/pingora-proxy`):
  - It proxies the `Upgrade` natively, and OkHttp always uses HTTP/1.1 for WebSockets.
  - No upstream read or idle timeouts are set.
  - Traffic flows in both directions at least every 20s (the server's ping and the app's `ping`), so any idle timeout of 60s or more is safe.
  - **Verify after any proxy change:** a chat socket through `backend-api.<domain>` stays open for 15 minutes.
- **Any other edge in front of the API** must allow WebSocket upgrades on `/api/rides/*/chat` and use idle/read timeouts of at least 300s.
  - Traefik v3 defaults the entrypoint `readTimeout` to 60s, which is too short. Set `entryPoints.<ep>.transport.respondingTimeouts.readTimeout: 0` and `idleTimeout: 600s`.
  - Envoy Gateway needs a `ClientTrafficPolicy` / `BackendTrafficPolicy` idle timeout of at least 300s on the API route.
- **File descriptors:** each live chat is one socket per participant. Raise `nofile` on the api container (`ulimits.nofile: 65536`).

## Deploys and shutdown

- The API handles **SIGTERM** (and Ctrl+C). On a stop signal:
  1. every chat session gets `closed{reconnect}` and close code 1012;
  2. the server waits up to 10s for the sockets to finish;
  3. axum then drains HTTP requests.
- Clients reconnect with backoff and rejoin from their last `seq`. Unsent messages wait in the app's outbox and are resent on rejoin, so **nothing is lost or duplicated, only paused**.
- **Container stop grace period: at least 30s** (`stop_grace_period: 30s` in compose, `terminationGracePeriodSeconds` in k8s). The default of 10s would SIGKILL the drain partway through.
- **Before this change**, the API ran as PID 1 with no SIGTERM handler. It ignored SIGTERM, and every deploy SIGKILLed it after the grace period.
- **Production is one api-backend container,** and `docker compose up -d` stops it before starting the new one. A deploy is therefore a short pause in chat (the new container's start-up time), not a rolling handover. Running a second instance behind Pingora would remove the pause, and the hub already supports any number of replicas.

## Metrics and alerts

Chat emits structured `tracing` events: the repo's `tag=` convention, no metrics stack. **Fields carry `conversation_id`, `ride_id` and `seq`, never a message body.**

| `tag` | Level | Meaning |
|---|---|---|
| `chat_session_open` / `chat_session_close` | info | A session started or ended. `ended` gives the reason or close code. |
| `chat_send` | info | A message was stored (`seq`). |
| `chat_delivery` | info | A live message was written to a recipient's socket. `latency_ms` is the time from commit (the server's `created_at`) to the socket. |
| `chat_lagged_resync` | info | A session fell behind the hub and re-read from Postgres (`skipped`). |
| `chat_push_fallback` | info | The recipient was offline, so a push was sent. |
| `chat_session_cap` | warn | A 4th concurrent session was refused. |
| `chat_repair` | warn | The sweep closed a conversation a ride hook missed. **Each one is a bug to find.** |
| `chat_hub_reader_error` | error | The Redis stream reader failed. It retries with backoff and sessions resync from Postgres. **Page.** |
| `chat_publish_failed` | error | A committed event wasn't published after 3 tries. Recipients get it on their next resync or reconnect. |
| `chat_lifecycle_failed` | error | Opening or closing a ride's conversation failed. The repair sweep catches it within 5 minutes. |
| `chat_retention` | info / error | The retention deletes ran, or failed. |

**Alerts** (in the log pipeline):

| Alert | Condition |
|---|---|
| Hub reader errors | any `tag=chat_hub_reader_error`: page |
| Session drops | `chat_session_close` with `ended=ClientGone` or `Closed(TryAgainLater)` more than 3× the 1-hour baseline |
| Missed hooks | `chat_repair` above 0 per day: ticket |
| Delivery latency | p95 of `latency_ms` on `tag=chat_delivery` above 2s |

## Kill switch

1. Set `RIDE_CHAT_ENABLED=false` and restart the api container.
2. Open sockets are drained with 1012; new ones close with 1013.
3. Apps hide the chat entry point once `chat_available` comes back false on the next ride-details fetch.
4. Stored conversations are untouched, and retention still applies.

To roll out gradually, keep the switch on and step `CHAT_ROLLOUT_PERCENT` through 5, then 25, then 100.

## Retention

Chat content is personal data under Kenya's Data Protection Act.

- `jobs::chat_retention` runs **every 5 minutes**. It deletes conversations closed more than `CHAT_RETENTION_DAYS` (default **90**) days ago, and their messages go with them through `ON DELETE CASCADE`.
- Nothing else deletes chat.
- The same sweep closes any conversation still open after its ride ended or changed driver, and tells live sessions.

## Load test and edge check

**Scripts:**
- `notif_test/loadtest/k6/ride_chat.js` is the k6 test.
- `ride_chat_edge.sh hold|load` runs it.
- The rides and tokens come from backend_api's `seed_rides_for_load` test.

The harness starts the release `api` binary on :18090 against a throwaway database.

**Method:**
- Each k6 VU is one participant, and each pair is one ride.
- Every socket pings every 20s and sends a message every 10s (hold mode: every 60s), stamped with its send time.
- Every socket sees every message in its conversation, including its own as echoes, so each one checks that `seq` arrives strictly 1, 2, 3…. **Any gap or duplicate fails the run.**

**Results** (2026-10-23, WSL2 laptop, local Postgres and Redis):

| Run | Sockets | Delivery p95 (median) | Ack p95 | Delivered | Gaps / dups / unexpected closes | API RSS |
|---|---|---|---|---|---|---|
| Hold through Pingora, 15 min | 2 | 32ms (17ms) | 31ms | 30 | 0 / 0 / 0 | 745 → 758MB |
| 100 rides, 3 min | 200 | 50ms (10ms) | 54ms | 3,339 | 0 / 0 / 0 | 745 → 798MB |
| **1,000 rides (5× the 200 peak), 3 min, pool 10** | 2,000 | **11ms (5ms)** | 45ms | 31,354 | 0 / 0 / 0 | 743 → 801MB |
| 1,000 rides, 3 min, pool 5 | 2,000 | 13ms (6ms) | 45ms | 31,621 | 0 / 0 / 0 | 745 → 1,094MB |

- **Edge:** the hold test went through the unmodified `vm/pingora-proxy` image, using TLS and a self-signed cert for `backend-api.sitwego.test`. The socket stayed open for 15 minutes.
- **Outliers:** each run had single deliveries of 8–9s, against p99s far below that. Find out what these are before relying on a sub-second delivery SLO.
- **Memory:** the allocator (mimalloc) keeps freed memory, so peak RSS is noisy. Budget **roughly 30–175KB per socket** on top of the ~745MB baseline.
- **Database pool sizes:** `DATABASE_MAX_CONNECTIONS` is 5 in the k8s secrets, 10 in `vm/.env.example`, and 5 in the local `.env`. Both 5 and 10 pass at 5× peak. The send path holds a connection for one statement.
- **Load generator:** the load runs used k6 natively, not in a container. Docker's `host.docker.internal` proxy dropped about 5% of 1,000 concurrent connects before they reached the API, which would have measured the proxy, not the server.

**What the first 5× run found:**
- The send path used to be a transaction of six round trips. With a pool of 5 and slow WSL disk syncs, that starved the pool: connection acquires waited about 10s, delivery p95 reached 13.5s, and 1,709 sessions were closed with 1013.
- The fix was making each send one statement (`31d3c77`). Those 1013 closes also went unlogged; each one now logs `tag=chat_backend_error` (`0a22970`).
- Even during that overload, no message was lost or duplicated. The 1013s tell clients to reconnect, and their outboxes resend.
