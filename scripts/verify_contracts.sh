#!/usr/bin/env bash
# Golden contract oracle runner (M0).
#
#   scripts/verify_contracts.sh --target go    # build Go server + stub + oracle, run all checks
#   scripts/verify_contracts.sh --target rust  # build release Rust daemon + stub + oracle, run all checks
#
# The Go run is fully isolated: it builds into a mktemp dir, seeds only that
# dir (GATEWAY_DATA_DIR/HOME/XDG_CONFIG_HOME under mktemp, PORT=18499, stub on
# 127.0.0.1:18500), and removes the temp dir on exit. It never reads the real
# ~/.lapwing. Set KEEP_TMP=1 to preserve the temp dir for debugging, and
# ORACLE_UPDATE_GOLDEN=1 to refresh the committed golden .lapwing-backup
# fixture from a fresh Go export.
set -uo pipefail

TARGET="go"
while [ $# -gt 0 ]; do
  case "$1" in
    --target)
      [ $# -ge 2 ] || { echo "verify_contracts: --target requires a value (go|rust)" >&2; exit 2; }
      TARGET="$2"; shift 2 ;;
    --target=*)
      TARGET="${1#--target=}"; shift ;;
    -h|--help)
      echo "Usage: $0 [--target go|rust]" >&2; exit 2 ;;
    *)
      echo "verify_contracts: unknown argument: $1" >&2; exit 2 ;;
  esac
done

case "$TARGET" in
  rust|go) ;;
  *)
    echo "verify_contracts: unknown target '$TARGET' (expected go|rust)" >&2
    exit 2 ;;
esac
if [ "$TARGET" = "rust" ] && ! command -v cargo >/dev/null 2>&1; then
  echo "verify_contracts: cargo not found on PATH" >&2
  exit 1
fi
LABEL="GO"
[ "$TARGET" = "rust" ] && LABEL="RUST"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

if [ -d /tmp/gosdk/go/bin ]; then
  export PATH="/tmp/gosdk/go/bin:$PATH"
fi
if ! command -v go >/dev/null 2>&1; then
  echo "verify_contracts: go not found on PATH (expected go1.27.5 via /tmp/gosdk/go/bin)" >&2
  exit 1
fi

GW_PORT="${ORACLE_GW_PORT:-18499}"
STUB_PORT="${ORACLE_STUB_PORT:-18500}"
GW_URL="http://127.0.0.1:${GW_PORT}"
STUB_URL="http://127.0.0.1:${STUB_PORT}"

# Refuse to run against a foreign process already bound to the oracle ports.
for u in "$GW_URL/api/health" "$STUB_URL/__oracle__/health"; do
  if curl -fsS --max-time 2 "$u" >/dev/null 2>&1; then
    echo "verify_contracts: $u already responds; refusing to test a foreign process" >&2
    exit 1
  fi
done

TMP="$(mktemp -d "${TMPDIR:-/tmp}/lapwing-contract.XXXXXX")"
mkdir -p "$TMP/bin" "$TMP/home" "$TMP/xdg" "$TMP/data" "$TMP/fixtures"
SERVER_PID=""
STUB_PID=""
ORACLE_RC=1

cleanup() {
  local rc=$?
  [ "$rc" -eq 0 ] && rc="$ORACLE_RC"
  for pid in "$SERVER_PID" "$STUB_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  for pid in "$SERVER_PID" "$STUB_PID"; do
    if [ -n "$pid" ]; then
      wait "$pid" 2>/dev/null || true
    fi
  done
  if [ "${KEEP_TMP:-0}" = "1" ]; then
    echo "[verify] KEEP_TMP=1, preserved: $TMP" >&2
  else
    rm -rf "$TMP"
  fi
  exit "$rc"
}
trap cleanup EXIT INT TERM

log() { echo "[verify] $*" >&2; }

dump_logs() {
  echo "--- server.log (tail) ---" >&2
  tail -n 60 "$TMP/server.log" 2>/dev/null >&2 || true
  echo "--- stub.log (tail) ---" >&2
  tail -n 60 "$TMP/stub.log" 2>/dev/null >&2 || true
}

wait_url() {
  # $1=url $2=seconds $3=pid $4=logfile
  local url="$1" secs="$2" pid="$3" logfile="$4" waited=0
  while [ "$waited" -lt "$((secs * 5))" ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "[verify] process $pid exited early; logs:" >&2
      tail -n 60 "$logfile" >&2 2>/dev/null || true
      return 1
    fi
    if curl -fsS --max-time 2 "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
    waited=$((waited + 1))
  done
  echo "[verify] timeout waiting for $url; logs:" >&2
  tail -n 60 "$logfile" >&2 2>/dev/null || true
  return 1
}

log "building $TARGET gateway, stubupstream, oracle into $TMP/bin"
if [ "$TARGET" = "rust" ]; then
  if ! cargo build --release --manifest-path rust/Cargo.toml; then
    echo "CONTRACTS $LABEL: 0/0 FAIL (gateway build)"; ORACLE_RC=1; exit 1
  fi
  cp rust/target/release/lapwingd "$TMP/bin/gateway"
else
  if ! go build -o "$TMP/bin/gateway" ./cmd/server; then
    echo "CONTRACTS $LABEL: 0/0 FAIL (gateway build)"; ORACLE_RC=1; exit 1
  fi
fi
if ! go build -o "$TMP/bin/stubupstream" ./scripts/contract_oracle/stubupstream; then
  echo "CONTRACTS $LABEL: 0/0 FAIL (stubupstream build)"; ORACLE_RC=1; exit 1
fi
if ! go build -o "$TMP/bin/oracle" ./scripts/contract_oracle/oracle; then
  echo "CONTRACTS $LABEL: 0/0 FAIL (oracle build)"; ORACLE_RC=1; exit 1
fi

# Isolated runtime environment for gateway + oracle. Builds above used the
# normal Go cache; no runtime state touches the real home or ~/.lapwing.
export GATEWAY_DATA_DIR="$TMP/data"
export HOME="$TMP/home"
export XDG_CONFIG_HOME="$TMP/xdg"
export PORT="$GW_PORT"
export HOST="127.0.0.1"
export NO_PROXY="127.0.0.1,localhost"
export no_proxy="127.0.0.1,localhost"
unset GATEWAY_ENV GATEWAY_HOME GATEWAY_CONFIG DB_PATH DEFAULT_MODEL GATEWAY_API_KEY \
      HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy || true

log "starting stubupstream on 127.0.0.1:$STUB_PORT"
"$TMP/bin/stubupstream" -addr "127.0.0.1:$STUB_PORT" >"$TMP/stub.log" 2>&1 &
STUB_PID=$!
if ! wait_url "$STUB_URL/__oracle__/health" 15 "$STUB_PID" "$TMP/stub.log"; then
  echo "CONTRACTS $LABEL: 0/0 FAIL (stub start)"; ORACLE_RC=1; exit 1
fi

log "starting gateway on 127.0.0.1:$GW_PORT (data=$TMP/data)"
(cd "$TMP" && exec "$TMP/bin/gateway" -c "$TMP/data/config.toml" >"$TMP/server.log" 2>&1) &
SERVER_PID=$!
if ! wait_url "$GW_URL/api/health" 30 "$SERVER_PID" "$TMP/server.log"; then
  echo "CONTRACTS $LABEL: 0/0 FAIL (gateway start)"; ORACLE_RC=1; exit 1
fi

UPDATE_ARGS=""
if [ "${ORACLE_UPDATE_GOLDEN:-0}" = "1" ]; then
  UPDATE_ARGS="-update-golden"
  log "ORACLE_UPDATE_GOLDEN=1: refreshing committed golden fixture"
fi

log "running contract oracle"
"$TMP/bin/oracle" \
  -gateway "$GW_URL" \
  -stub "$STUB_URL" \
  -db "$TMP/data/gateway.db" \
  -config "$TMP/data/config.toml" \
  -fixture-dir "$TMP/fixtures" \
  -golden-fixture "$REPO_ROOT/scripts/contract_oracle/fixtures/golden-backup.lapwing-backup" \
  -label "$LABEL" \
  $UPDATE_ARGS
ORACLE_RC=$?

if [ "$ORACLE_RC" -ne 0 ]; then
  dump_logs
fi
exit "$ORACLE_RC"
