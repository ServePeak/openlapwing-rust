#!/usr/bin/env bash
# M7 RAM benchmark harness.
#
# Isolated (mktemp + GATEWAY_DATA_DIR/HOME/XDG_CONFIG_HOME, PORT=18499).
# Seeds the golden 17-provider / 3,652-model fixture via the contract oracle,
# then measures phys_footprint externally with /usr/bin/footprint for N runs:
# cold 0/10/60s, 60s load, +60s decay. Also measures tray idle before and
# after spawning/closing OpenLapwingUI and checks for OpenLapwing WebKit helpers.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [ -d /tmp/gosdk/go/bin ]; then
  export PATH="/tmp/gosdk/go/bin:$PATH"
fi

N="${BENCH_N:-5}"
GW_PORT="${ORACLE_GW_PORT:-18499}"
STUB_PORT="${ORACLE_STUB_PORT:-18500}"
GW_URL="http://127.0.0.1:${GW_PORT}"
STUB_URL="http://127.0.0.1:${STUB_PORT}"
COLD_TIMES="${BENCH_COLD_TIMES:-0 10 60}"
LOAD_SECS="${BENCH_LOAD_SECS:-60}"
DECAY_SECS="${BENCH_DECAY_SECS:-60}"
APP="${LAPWING_APP:-$ROOT/dist/OpenLapwing.app}"
GOLDEN="$ROOT/scripts/contract_oracle/fixtures/golden-backup.lapwing-backup"
MB=$((1024 * 1024))
ARCH="$(uname -m)"
if [ "$ARCH" = "arm64" ]; then
  DAEMON_LIMIT=$((12 * MB))
  TRAY_LIMIT=$((28 * MB))
else
  DAEMON_LIMIT=$((10 * MB))
  TRAY_LIMIT=$((25 * MB))
fi
DECAY_LIMIT=$((3 * MB))

for u in "$GW_URL/api/health" "$STUB_URL/__oracle__/health"; do
  if curl -fsS --max-time 2 "$u" >/dev/null 2>&1; then
    echo "bench_ram: $u already responds; refusing to test a foreign process" >&2
    exit 1
  fi
done

if ! command -v footprint >/dev/null 2>&1; then
  echo "bench_ram: footprint not found" >&2
  exit 1
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/lapwing-bench.XXXXXX")"
mkdir -p "$TMP/bin" "$TMP/home" "$TMP/xdg" "$TMP/seed-data" "$TMP/fixtures"
STUB_PID=""
GW_PID=""
TRAY_PID=""
UI_PID=""

cleanup() {
  local rc=$?
  for pid in "$UI_PID" "$TRAY_PID" "$GW_PID" "$STUB_PID"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  for pid in "$UI_PID" "$TRAY_PID" "$GW_PID" "$STUB_PID"; do
    if [ -n "$pid" ]; then wait "$pid" 2>/dev/null || true; fi
  done
  if [ "${KEEP_TMP:-0}" = "1" ]; then
    echo "[bench] KEEP_TMP=1, preserved: $TMP" >&2
  else
    rm -rf "$TMP"
  fi
  exit "$rc"
}
trap cleanup EXIT INT TERM

log() { echo "[bench] $*" >&2; }

wait_url() {
  local url="$1" secs="$2" pid="$3" logfile="$4" waited=0
  while [ "$waited" -lt "$((secs * 5))" ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "[bench] process $pid exited early; logs:" >&2
      tail -n 60 "$logfile" >&2 2>/dev/null || true
      return 1
    fi
    if curl -fsS --max-time 2 "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
    waited=$((waited + 1))
  done
  echo "[bench] timeout waiting for $url" >&2
  tail -n 60 "$logfile" >&2 2>/dev/null || true
  return 1
}

footprint_bytes() {
  local pid="$1" raw
  raw="$(footprint -p "$pid" -f bytes 2>/dev/null || true)"
  printf '%s\n' "$raw" | sed -nE 's/.*phys_footprint:[[:space:]]*([0-9]+)[[:space:]]*B.*/\1/p' | awk 'NF {print; exit}'
}

measure() {
  local pid="$1" bytes
  bytes="$(footprint_bytes "$pid" || true)"
  if [ -z "$bytes" ]; then
    echo "[bench] cannot read footprint for pid $pid" >&2
    return 1
  fi
  echo "$bytes"
}

median() {
  sort -n | awk '{a[NR]=$1} END { if (NR==0) {print 0} else if (NR%2) {print a[(NR+1)/2]} else {print int((a[NR/2]+a[NR/2+1])/2)} }'
}

start_stub() {
  "$TMP/bin/stubupstream" -addr "127.0.0.1:$STUB_PORT" >"$TMP/stub.log" 2>&1 &
  STUB_PID=$!
  wait_url "$STUB_URL/__oracle__/health" 15 "$STUB_PID" "$TMP/stub.log"
}

start_gateway() {
  local data_dir="$1" logfile="$2"
  (
    cd "$TMP"
    export HOME="$TMP/home"
    export XDG_CONFIG_HOME="$TMP/xdg"
    export GATEWAY_DATA_DIR="$data_dir"
    export GATEWAY_HOME="$data_dir"
    export PORT="$GW_PORT"
    export HOST="127.0.0.1"
    export NO_PROXY="127.0.0.1,localhost"
    export no_proxy="127.0.0.1,localhost"
    unset GATEWAY_ENV GATEWAY_CONFIG DB_PATH DEFAULT_MODEL GATEWAY_API_KEY \
      HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY all_proxy || true
    exec "$TMP/bin/gateway" -c "$data_dir/config.toml" >"$logfile" 2>&1
  ) &
  GW_PID=$!
  wait_url "$GW_URL/api/health" 30 "$GW_PID" "$logfile"
}

stop_gateway() {
  if [ -n "$GW_PID" ] && kill -0 "$GW_PID" 2>/dev/null; then
    kill "$GW_PID" 2>/dev/null || true
    wait "$GW_PID" 2>/dev/null || true
  fi
  GW_PID=""
}

log "building release daemon, stubupstream, oracle"
if command -v cargo >/dev/null 2>&1; then
  cargo build --release --manifest-path rust/Cargo.toml >/dev/null
elif [ -x rust/target/release/lapwingd ]; then
  echo "[bench] cargo unavailable; using prebuilt rust/target/release/lapwingd" >&2
else
  echo "bench_ram: cargo not found and no prebuilt rust/target/release/lapwingd" >&2
  exit 1
fi
cp rust/target/release/lapwingd "$TMP/bin/gateway"
chmod 755 "$TMP/bin/gateway"
go build -buildvcs=false -o "$TMP/bin/stubupstream" ./scripts/contract_oracle/stubupstream
ORACLE_AVAILABLE=0
if go build -buildvcs=false -o "$TMP/bin/oracle" ./scripts/contract_oracle/oracle 2>/dev/null; then
  ORACLE_AVAILABLE=1
else
  echo "[bench] oracle build unavailable (missing Go module cache/network); using embedded fixture seeder" >&2
fi

log "starting stub on 127.0.0.1:$STUB_PORT"
start_stub

log "seeding golden fixture"
start_gateway "$TMP/seed-data" "$TMP/seed-server.log"
if [ "$ORACLE_AVAILABLE" = "1" ]; then
  "$TMP/bin/oracle" \
    -gateway "$GW_URL" \
    -stub "$STUB_URL" \
    -db "$TMP/seed-data/gateway.db" \
    -config "$TMP/seed-data/config.toml" \
    -fixture-dir "$TMP/fixtures" \
    -golden-fixture "$GOLDEN" \
    -label RUST | tee "$TMP/oracle.log"
  if ! grep -q 'CONTRACTS RUST: 52/52 PASS' "$TMP/oracle.log"; then
    echo "bench_ram: golden fixture seed/oracle did not pass" >&2
    exit 1
  fi
else
  python3 - "$STUB_URL" "$TMP/fixture.json" <<'PY'
import json, sys
stub = sys.argv[1]
v1 = stub + "/v1"
specials = [
    ("oracle-openai", "Oracle OpenAI", "openai_compatible", v1, "sk-test-oracle-openai", ["oracle-chat-model"]),
    ("oracle-openai-429", "Oracle 429", "openai_compatible", v1, "sk-test-oracle-429", ["oracle-429-model"]),
    ("oracle-openai-backup", "Oracle Backup", "openai_compatible", v1, "sk-test-oracle-backup", ["oracle-backup-model"]),
    ("oracle-responses", "Oracle Responses", "openai_responses", v1, "sk-test-oracle-responses", ["oracle-responses-model"]),
    ("oracle-anthropic", "Oracle Anthropic", "anthropic", stub, "sk-test-oracle-anthropic", ["oracle-anthropic-model"]),
    ("oracle-gemini", "Oracle Gemini", "google_ai_studio", stub, "sk-test-oracle-gemini", ["gemini-oracle-flash"]),
    ("oracle-vertex", "Oracle Vertex", "gcp_vertex_ai", stub, "sk-test-oracle-vertex", ["gemini-oracle-vertex"]),
    ("oracle-metadata", "Oracle Metadata Probe", "openai_compatible", "http://169.254.169.254/v1", "sk-test-oracle-metadata", ["oracle-metadata-model"]),
]
providers = []
provider_names = []
models_per_provider = {}
first_by_provider = {}
all_models = []
fill_names = [f"oracle-fill-{i:02d}" for i in range(1, 10)]
bulk_providers = ["oracle-openai"] + fill_names
for i in range(1, 10):
    specials.append((f"oracle-fill-{i:02d}", f"Oracle Fill {i:02d}", "openai_compatible", v1, f"sk-test-fill-{i:02d}", []))
bulk_total = 3652 - sum(len(sp[5]) for sp in specials)
bulk_by = {p: [] for p in bulk_providers}
for i in range(bulk_total):
    name = f"oracle-bulk-model-{i:06d}"
    p = bulk_providers[i % len(bulk_providers)]
    bulk_by[p].append(name)
    all_models.append(name)
for name, label, typ, base, key, special in specials:
    models = list(special) + bulk_by.get(name, [])
    provider_names.append(name)
    models_per_provider[name] = len(models)
    if models:
        first_by_provider[name] = models[0]
    all_models.extend([])
    status = {m: {"available": True, "latency_ms": 10, "updated_at": 1700000000} for m in models}
    pm = {"name": name, "label": label, "type": typ, "base_url": base, "api_key": key,
          "models": models, "model_status": status}
    if name == "oracle-openai":
        pm["custom_headers"] = {"X-Oracle-Custom": "oracle-custom-value-123"}
        pm["custom_body"] = {"oracle_custom_body_field": "oracle-body-marker"}
        pm["model_context"] = {"oracle-chat-model": 128000}
        pm["model_pricing"] = {"oracle-chat-model": {"input_per_1m": 1.5, "output_per_1m": 3.0}}
    if name == "oracle-gemini":
        pm["model_context"] = {"gemini-oracle-flash": 1048576}
    if name == "oracle-vertex":
        pm["project_id"] = "oracle-test-project"
        pm["location"] = "global"
    providers.append(pm)

routes = []
def add_route(rid, strategy, targets):
    routes.append({"id": rid, "strategy": strategy, "enabled": True, "targets": targets})
add_route("oracle-failover", "priority", [
    {"provider": "oracle-openai-429", "model": "oracle-429-model", "enabled": True},
    {"provider": "oracle-openai-backup", "model": "oracle-backup-model", "enabled": True}])
add_route("oracle-nest-leaf", "priority", [{"provider": "oracle-openai", "model": "oracle-chat-model", "enabled": True}])
add_route("oracle-nest-mid", "priority", [{"route": "oracle-nest-leaf", "enabled": True}])
add_route("oracle-nest-top", "priority", [{"route": "oracle-nest-mid", "enabled": True}])
add_route("oracle-chat-route", "priority", [{"provider": "oracle-openai", "model": "oracle-chat-model", "enabled": True}])
for i in range(1, 21):
    p = fill_names[(i - 1) % len(fill_names)]
    add_route(f"route-{i:02d}", "priority", [{"provider": p, "model": first_by_provider[p], "enabled": True}])

config = {
    "host": "127.0.0.1", "port": "18499", "default_model": "auto",
    "active_providers": provider_names, "affinity_policy": "sticky",
    "allow_lan": False, "auto_fallback": True, "log_retention_days": 365,
    "verbose_logging": False, "launch_at_login": True, "minimize_to_tray": True,
    "setup_completed": True, "providers": providers, "routes": routes,
}
open(sys.argv[2], "w", encoding="utf-8").write(json.dumps(config))
PY
  code="$(curl -sS -o "$TMP/seed-response.json" -w '%{http_code}' --max-time 30     -X POST -H 'Content-Type: application/json'     --data-binary "@$TMP/fixture.json" "$GW_URL/api/config")"
  if [ "$code" != "200" ]; then
    echo "bench_ram: fixture seed POST /api/config returned $code" >&2
    head -c 500 "$TMP/seed-response.json" >&2 || true
    exit 1
  fi
  log "fixture seeded via admin API (17 providers, 3652 models, 25 routes)"
fi
stop_gateway

# Collect per-run measurements.
: > "$TMP/cold0.txt"
: > "$TMP/cold10.txt"
: > "$TMP/cold60.txt"
: > "$TMP/loadmax.txt"
: > "$TMP/decay.txt"

run_index=1
while [ "$run_index" -le "$N" ]; do
  run_dir="$TMP/run-$run_index"
  cp -R "$TMP/seed-data" "$run_dir"
  log "run $run_index/$N: cold 0/10/60s, ${LOAD_SECS}s load, +${DECAY_SECS}s decay"
  start_gateway "$run_dir" "$TMP/run-$run_index.log"

  v0="$(measure "$GW_PID")"
  echo "$v0" >> "$TMP/cold0.txt"
  prev=0
  for t in $COLD_TIMES; do
    if [ "$t" = "0" ]; then continue; fi
    sleep "$((t - prev))"
    v="$(measure "$GW_PID")"
    prev="$t"
    if [ "$t" = "10" ]; then echo "$v" >> "$TMP/cold10.txt"; fi
    if [ "$t" = "60" ]; then echo "$v" >> "$TMP/cold60.txt"; fi
  done

  # If 10/60 were not in COLD_TIMES, fill defaults so summaries exist.
  if [ ! -s "$TMP/cold10.txt" ]; then echo "$v0" >> "$TMP/cold10.txt"; fi
  if [ ! -s "$TMP/cold60.txt" ]; then echo "$v0" >> "$TMP/cold60.txt"; fi

  max_len=0
  end=$((SECONDS + LOAD_SECS))
  while [ "$SECONDS" -lt "$end" ]; do
    curl -fsS --max-time 3 -X POST "$GW_URL/v1/chat/completions" \
      -H 'Content-Type: application/json' \
      -d '{"model":"oracle-chat-model","messages":[{"role":"user","content":"ram-bench"}]}' \
      >/dev/null 2>&1 || true
    cur="$(footprint_bytes "$GW_PID" || true)"
    if [ -n "$cur" ] && [ "$cur" -gt "$max_len" ] 2>/dev/null; then max_len="$cur"; fi
  done
  [ "$max_len" -gt 0 ] || max_len="$(measure "$GW_PID")"
  echo "$max_len" >> "$TMP/loadmax.txt"

  sleep "$DECAY_SECS"
  v_decay="$(measure "$GW_PID")"
  echo "$v_decay" >> "$TMP/decay.txt"
  log "run $run_index: cold0=$v0 loadmax=$max_len decay=$v_decay"
  stop_gateway
  run_index=$((run_index + 1))
done

MED_COLD0="$(median < "$TMP/cold0.txt")"
MED_COLD10="$(median < "$TMP/cold10.txt")"
MED_COLD60="$(median < "$TMP/cold60.txt")"
MED_LOAD="$(median < "$TMP/loadmax.txt")"
MED_DECAY="$(median < "$TMP/decay.txt")"
DECAY_DELTA=$((MED_DECAY - MED_COLD60))
[ "$DECAY_DELTA" -lt 0 ] && DECAY_DELTA=0

echo "lapwingd median phys_footprint ($ARCH, N=$N):"
printf "  cold-0s:   %8d bytes\n" "$MED_COLD0"
printf "  cold-10s:  %8d bytes\n" "$MED_COLD10"
printf "  cold-60s:  %8d bytes\n" "$MED_COLD60"
printf "  load-max:  %8d bytes\n" "$MED_LOAD"
printf "  decay-60s: %8d bytes (delta %d bytes)\n" "$MED_DECAY" "$DECAY_DELTA"
echo "  limits: daemon <= $DAEMON_LIMIT bytes, decay delta <= $DECAY_LIMIT bytes"

DAEMON_OK=1
if [ "$MED_DECAY" -gt "$DAEMON_LIMIT" ] || [ "$DECAY_DELTA" -gt "$DECAY_LIMIT" ]; then
  DAEMON_OK=0
fi

# Tray before/after UI open/close, using the packaged app bundle.
TRAY_OK=1
TRAY_TOTAL=0
if [ ! -x "$APP/Contents/MacOS/OpenLapwing" ] || [ ! -x "$APP/Contents/Helpers/OpenLapwingUI" ]; then
  echo "bench_ram: app bundle missing at $APP (run scripts/bundle_rust_swift_app.sh)" >&2
  TRAY_OK=0
else
  tray_data="$TMP/tray-data"
  cp -R "$TMP/seed-data" "$tray_data"
  start_gateway "$tray_data" "$TMP/tray-server.log"
  log "measuring tray before/after OpenLapwingUI"
  (
    export HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg" \
      GATEWAY_DATA_DIR="$tray_data" GATEWAY_HOME="$tray_data" \
      PORT="$GW_PORT" HOST="127.0.0.1"
    exec "$APP/Contents/MacOS/OpenLapwing"
  ) >"$TMP/tray.log" 2>&1 &
  TRAY_PID=$!
  sleep 2
  TRAY_BEFORE="$(measure "$TRAY_PID")"
  (
    export HOME="$TMP/home" XDG_CONFIG_HOME="$TMP/xdg" \
      GATEWAY_DATA_DIR="$tray_data" GATEWAY_HOME="$tray_data" \
      PORT="$GW_PORT" HOST="127.0.0.1"
    exec "$APP/Contents/Helpers/OpenLapwingUI"
  ) >"$TMP/ui.log" 2>&1 &
  UI_PID=$!
  sleep 3
  TRAY_AFTER_OPEN="$(measure "$TRAY_PID")"
  # Close the UI process (window close would terminate it); give memory back.
  if ! osascript -e 'tell application "System Events" to tell process "OpenLapwingUI" to click button 1 of window 1' >/dev/null 2>&1; then
    kill "$UI_PID" 2>/dev/null || true
  fi
  wait "$UI_PID" 2>/dev/null || true
  UI_PID=""
  sleep 2
  TRAY_AFTER_CLOSE="$(measure "$TRAY_PID")"
  DAEMON_NOW="$(measure "$GW_PID")"
  TRAY_TOTAL=$((DAEMON_NOW + TRAY_AFTER_CLOSE))
  WEBKIT_HELPERS="$(pgrep -fl 'com.apple.WebKit' 2>/dev/null | grep -i openlapwing | wc -l | tr -d ' ' || true)"
  echo "tray idle ($ARCH):"
  echo "  tray before UI:       $TRAY_BEFORE bytes"
  echo "  tray after UI open:   $TRAY_AFTER_OPEN bytes"
  echo "  tray after UI close:  $TRAY_AFTER_CLOSE bytes"
  echo "  daemon+tray total:    $TRAY_TOTAL bytes (limit $TRAY_LIMIT)"
  echo "  OpenLapwing WebKit helpers: $WEBKIT_HELPERS"
  [ -n "$WEBKIT_HELPERS" ] || WEBKIT_HELPERS=0
  if [ "$TRAY_TOTAL" -gt "$TRAY_LIMIT" ] || [ "$WEBKIT_HELPERS" -ne 0 ]; then
    TRAY_OK=0
  fi
  kill "$TRAY_PID" 2>/dev/null || true
  wait "$TRAY_PID" 2>/dev/null || true
  TRAY_PID=""
  stop_gateway
fi

if [ "$DAEMON_OK" = "1" ] && [ "$TRAY_OK" = "1" ]; then
  echo "BENCH_RAM: PASS"
  exit 0
fi
echo "BENCH_RAM: FAIL"
exit 1
