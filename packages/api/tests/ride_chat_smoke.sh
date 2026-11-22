#!/usr/bin/env bash
# Ride chat smoke test against the real `api` binary.
#
#   packages/api/tests/ride_chat_smoke.sh
#
# Creates a throwaway database (sitwego_chat_smoke), builds and starts the API
# on spare ports with chat enabled, runs tests/ride_chat_smoke.rs against it,
# and checks the process exits on SIGTERM. Uses the local Postgres credentials
# and Redis from .env; nothing touches the dev database or a running dev API.
set -euo pipefail
cd "$(dirname "$0")/../../.."

LOG=$(mktemp -t ride_chat_smoke.XXXXXX.log)

set -a
# shellcheck disable=SC1091
. ./.env
set +a

# After .env, which sets PORT (the dev server's) and must not decide ours.
SMOKE_DB=sitwego_chat_smoke
SMOKE_PORT=18090

if ss -ltn | awk '{print $4}' | grep -qE ":$SMOKE_PORT\$"; then
  echo "[smoke] port $SMOKE_PORT is already in use; refusing to run"; exit 1
fi

BASE_URL=$(printf '%s' "$DATABASE_URL" | sed -E 's/\?.*$//; s#/[^/]*$##')
ADMIN_URL="$BASE_URL/postgres"
SMOKE_URL="$BASE_URL/$SMOKE_DB"

echo "[smoke] fresh database $SMOKE_DB"
psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -q -c "DROP DATABASE IF EXISTS $SMOKE_DB WITH (FORCE)"
psql "$ADMIN_URL" -v ON_ERROR_STOP=1 -q -c "CREATE DATABASE $SMOKE_DB"

echo "[smoke] building"
cargo build -q -p api --bin api

echo "[smoke] starting the API on :$SMOKE_PORT (log: $LOG)"
DATABASE_URL="$SMOKE_URL" \
  PORT="$SMOKE_PORT" \
  APP_ENV=dev \
  RIDE_CHAT_ENABLED=true \
  ADMIN_INTERNAL_TOKEN= \
  BECKN_INTERNAL_TOKEN= \
  RUST_LOG=info \
  ./target/debug/api >"$LOG" 2>&1 &
PID=$!
trap 'kill -9 $PID 2>/dev/null || true' EXIT

for _ in $(seq 1 120); do
  if curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null 2>&1; then break; fi
  if ! kill -0 "$PID" 2>/dev/null; then
    echo "[smoke] the API exited during start-up:"; tail -40 "$LOG"; exit 1
  fi
  sleep 0.5
done
curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null || { echo "[smoke] the API never came up"; tail -40 "$LOG"; exit 1; }
# Make sure what answered is the process we started, not something else.
kill -0 "$PID" 2>/dev/null || { echo "[smoke] our API is not running"; tail -40 "$LOG"; exit 1; }
ss -ltnp 2>/dev/null | grep -q ":$SMOKE_PORT .*pid=$PID," || {
  echo "[smoke] :$SMOKE_PORT is not served by our process (pid $PID)"; exit 1; }

echo "[smoke] running the client"
CHAT_SMOKE_BASE="http://127.0.0.1:$SMOKE_PORT" \
  CHAT_SMOKE_PID="$PID" \
  TEST_DATABASE_URL="$SMOKE_URL" \
  cargo test -q -p api --test ride_chat_smoke -- --ignored --nocapture --test-threads=1

wait "$PID" && STATUS=0 || STATUS=$?
trap - EXIT
echo "[smoke] API exit status: $STATUS"
echo "[smoke] chat log lines from the binary:"
sed -E 's/\x1b\[[0-9;]*m//g' "$LOG" | grep -E 'tag="chat|SIGTERM' | sed -E 's/^[0-9T:.Z-]+ +//' | cut -c1-160 | tail -25 || true
psql "$ADMIN_URL" -q -c "DROP DATABASE IF EXISTS $SMOKE_DB WITH (FORCE)"
echo "[smoke] OK"
