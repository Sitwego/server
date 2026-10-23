# Ride chat wire protocol

The contract between backend_api and both apps. The source of truth is
`packages/api/src/chat/frames.rs`, plus the golden fixtures in
`packages/api/tests/fixtures/ride_chat/`. Both sides must round-trip those
fixtures unchanged, and each app keeps an identical copy of them.

## Connection

```
GET wss://backend-api.<domain>/api/rides/{ride_id}/chat
Authorization: Bearer <jwt>
```

- The connection is a WebSocket on HTTP/1.1.
- Every frame is a **text** frame holding one JSON object. The Android client library drops binary frames, so the server never sends any. A binary frame from a client closes the socket with 4400.
- The server always completes the upgrade, then reports failures with close codes. The client library can't see HTTP statuses (PLAN §1.5).
- Frame size limit: 16 KiB.
- The server sends a WebSocket ping every 20s and closes the socket if no pong comes back within 10s. OkHttp answers these pings automatically.
- Separately, the client sends the app-level `ping` frame every `ping_interval_secs`. If no `pong` arrives within 10s, the client treats the socket as dead.

### Close codes

| Code | Meaning | Client action |
|---|---|---|
| 1000 | Normal close, after a `closed` frame | Follow the `closed` reason |
| 1012 | Server restarting, after `closed{reconnect}` | Reconnect with backoff |
| 1013 | Chat unavailable (kill switch or overload) | Reconnect with backoff |
| 4400 | Protocol error: first frame not `join`, undecodable frame, or binary frame | Stop and log |
| 4401 | Token missing, invalid, expired or revoked; also when the JWT expires mid-session | Run the app's session-expired flow |
| 4403 | Not a participant in this ride's conversation | Stop and log |

The client library also reports a socket or connection failure as 1001. That code means **reconnect with backoff**, as does an error event that carries no code.

## Frames

Each frame has a `t` field naming its kind.
- Unknown fields are ignored.
- An unknown `t` from the server is ignored by the client.
- An unknown `t` from the client is ignored by the server, except as the first frame.

### Client → server

| `t` | Fields | Notes |
|---|---|---|
| `join` | `ride_id`, `conversation_id?`, `last_seq` (default 0) | Must be the first frame |
| `send` | `client_msg_id` (UUIDv7), `kind`, `body` (default `""`), `quick_reply_code?` | `kind` is `text` or `quick_reply` |
| `typing` | — | The server throttles these to 1 per 2s per session |
| `read` | `up_to_seq` | — |
| `ping` | `nonce` (uint32) | Answered with `pong` |

### Server → client

| `t` | Fields |
|---|---|
| `joined` | `conversation_id`, `backlog` (array of messages), `peer_read_seq`, `writable`, `ping_interval_secs` |
| `message` | the message fields, inline (below) |
| `ack` | `client_msg_id`, `seq`, `created_at` |
| `peer_typing` | `role` |
| `peer_read` | `role`, `up_to_seq` |
| `pong` | `nonce` |
| `closed` | `reason` |
| `error` | `client_msg_id?`, `code`, `retry_after_ms?` |

### Message fields

| Field | Type | Notes |
|---|---|---|
| `conversation_id` | string (ULID) | — |
| `seq` | uint32 | Gapless per conversation, starting at 1 |
| `client_msg_id` | UUID string | The sender's idempotency key |
| `sender_role` | `rider` \| `driver` \| `system` | — |
| `kind` | `text` \| `quick_reply` \| `system` | — |
| `body` | string | Text only (≤ 500 chars after trimming); `""` otherwise |
| `quick_reply_code` | string, omitted when absent | — |
| `created_at` | int | Unix epoch **milliseconds**, server clock |

### Enums

| Enum | Values |
|---|---|
| `closed.reason` | `ride_ended` (terminal), `reassigned` (terminal for the previous driver), `reconnect` (back off and rejoin) |
| `error.code` | `rate_limited` (wait `retry_after_ms`), `too_long`, `invalid_quick_reply`, `closed`, `invalid` |

Mapping from the spec's proto enums: the type prefix is dropped and the rest is in snake case, so `ROLE_DRIVER` → `driver` and `CLOSE_REASON_RIDE_ENDED` → `ride_ended`. The `*_UNSPECIFIED` values have no JSON form.

**Deviation from the spec:** `error.code: invalid` is new. It covers sends the spec's codes don't: an empty body after trimming, `kind: system` or an unknown kind, or a `quick_reply` with no code. The client marks the message failed, just as it does for `too_long`.

## Rules

1. **Join.** The server checks that the caller is the ride's rider or its current driver, then replies with `joined`.
   - If `conversation_id` is missing or isn't the current one, `last_seq` is ignored and the backlog is the whole conversation. The client then resets that ride's chat state.
   - Within the 24h read-only window after a ride ends, the server sends `joined{writable:false}` with the backlog, then `closed{ride_ended}`.
2. **Ordering.** The server sends messages in `seq` order and never sends a `seq` twice on one socket. If the client sees a `seq` above `last_seq + 1`, it closes the socket and rejoins with its `last_seq`.
3. **Sends are idempotent** on `client_msg_id`. Resending the same id returns the original `ack` (same `seq` and `created_at`), and the message isn't broadcast again. The sender also receives its own message as a `message` frame; the client reconciles that frame with its outbox entry by `client_msg_id`.
4. **Quick replies** go over the wire as codes, and each app renders the label in its user's language:

   | Driver | Rider |
   |---|---|
   | `DRIVER_ON_THE_WAY`, `DRIVER_ARRIVED`, `DRIVER_TRAFFIC_DELAY`, `DRIVER_CANT_FIND_YOU`, `DRIVER_WAITING` | `RIDER_COMING_OUT`, `RIDER_WAIT_2_MIN`, `RIDER_AT_PICKUP`, `RIDER_PLEASE_CALL` |

5. **Limits.**
   - Text is trimmed and stripped of control characters other than `\n`, and must be 1–500 chars.
   - Rate limit: 10 sends per 10s per sender.
   - At most 3 concurrent sessions per user per conversation.

## History (REST)

```
GET /api/rides/{ride_id}/chat/messages?after_seq=0&limit=100
Authorization: Bearer <jwt>
→ 200 { "conversation_id": "...", "messages": [ <message>, ... ] }
```

Participants only, and each participant sees only their own conversation (a previous driver's stays hidden). This endpoint is a normal HTTP route, so failures are HTTP statuses: 401 (with `x-expired-token` when the token expired), and 404 both for a ride with no chat and for a ride the caller isn't part of. The two are deliberately indistinguishable, so outsiders can't probe which rides have a chat.
