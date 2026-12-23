# OpenLapwing — RAM Optimization Handoff

> **Audience:** a fresh AI model (or human architect) asked to think, with no prior
> context, about maximally reducing OpenLapwing's resident memory.
> **Status of this document:** handoff analysis only. It proposes no code change by
> itself. Numbers below were re-measured read-only on the dev machine on 2026-12-23
> (see §4 for method, and "supplied vs. measured" flags where they differ).
> **Repo state when written:** clean tree at `28457e3 fix(desktop): keep app alive
> when releasing hidden webview`. Go module `github.com/openlapwing/openlapwing`,
> `go 1.27.3` in `go.mod` (dev toolchain `go1.27.5 darwin/amd64`).

---

## 1. Goal & Constraints

### 1.1 Goal

**Use as little RAM as possible, full stop.** The user runs local LLM inference on
the same machine and every megabyte the gateway/UI holds is a megabyte stolen from
the local model. Priorities, in order:

1. **Idle/background resistance:** when the app is only sitting in the tray (or
   running headless) serving nothing, it should cost as close to **zero** as a
   long-lived daemon can.
2. **Total budget discussion target:** gateway + UI **as close to ~50 MB combined
   as feasible** is the aspirational frame the user proposed — treat it as a
   question to test ("is 50 MB even reachable, and at what cost in features?"),
   not as a proven-achievable spec. Today the combined footprint is ~180–210 MB
   (see §4). The receiving model must say explicitly whether ~50 MB is realistic,
   for which process shape, and what has to die to get there.
3. **Active-request overhead matters secondarily:** streaming/chat/media paths
   must not balloon (multi-MB transient JSON copies per request were already
   hunted once — see §4.3), but cold idle cost dominates the user's pain.

The user's prior guess is that **Rust may end up best**. That is a hypothesis to
evaluate against evidence, **not** a directive. Staying in Go, going full Rust,
or splitting processes are all live options (§5). Judge on measured/estimated MB,
effort, risk, and code size — not language loyalty.

### 1.2 What may be removed entirely

Everything stays **except** these three features, which may be deleted wholesale
if the analysis recommends it (they are the user's coding-agent integrations,
not the gateway core):

| Feature | Backend packages | LOC (prod / test) | Notes |
|---|---|---|---|
| **Agents** (agent CLI detection, Direct Mode config patching, running-session detection) | `internal/agent` | 14,306 / 6,250 (16 files, 80 tests) | Largest package by prod LOC. `agent.go` alone is 6,477 lines. |
| **MCP** (built-in MCP server + hub/library/registry) | `internal/mcp` (908), `internal/mcphub` (751) | 1,659 / 498 (5 tests) | Plus server handlers below. |
| **Skills** (discovery/install/sync into agent dirs) | inside `internal/agent` (`skills.go` 563, `skills_install.go` 996, `skills_builtin.go` 185) + `internal/server/skills_api.go` (316) | ~2,060 prod | No standalone package. |

**Full removable surface (quantified, measured 2026-12-23):**

- **Go prod LOC removable:** `internal/agent` + `internal/mcp` + `internal/mcphub`
  = **15,965 lines (27% of all prod Go)**, plus agent/MCP/skills handlers living
  outside those packages: `internal/server/mcp_library_api.go` (1,036),
  `mcp_registry_api.go` (555), `mcp_api.go` (334), `skills_api.go` (316),
  `client_detect.go` (337, agent-client fingerprinting), `cmd/server/mcp_bridge.go`
  (226) = **2,804 lines**, plus agent handlers embedded in `internal/server/server.go`
  (`handleAPIAgents` … `handleAPIAgentLaunchTerminal`, ~lines 2711–2970, roughly
  260 lines interleaved with core handlers). Plus `internal/model/mcp_library.go`
  (110) and `internal/metrics/mcp_servers.go` (142). **Total ≈ 18.8k prod lines,
  ~32% of the codebase — roughly a third.**
- **Go test LOC removable:** 6,748 lines in the three packages alone (plus
  server-side `skills_api_test.go`, `mcp_*_test.go`, `state_sync_test.go`,
  `e2e_v017_test.go` agent imports). Total test LOC today is 32,595 across
  104 files / 453 `Test` functions; removal would drop ~70–90 tests.
- **HTTP API surface removable (~25 routes):** `/api/agents`, `/api/agents/apply`,
  `/api/agents/apply-provider`, `/api/agents/config-only`, `/api/agents/restore`,
  `/api/agents/test`, `/api/agents/launch-terminal`, `/api/agents/mcp/status|apply|remove`,
  `/mcp`, `/mcp/lapwing`, `/api/mcp/rpc`, `/mcp/hub`, `/api/mcp/library` (+`delete|toggle|sync|resolve|import|add-hub`),
  `/api/mcp/templates`, `/api/mcp/registry/search`, `/api/skills` (+`toggle|relink|search|preview|install|update|uninstall`),
  and the `lapwing mcp` CLI subcommand (`cmd/server/main.go:28`, `mcp_bridge.go`).
  Also gateway boot/shutdown hooks: `RewireAgentsOnBoot()` / `GracefulRestoreAgentsOnQuit()`
  (`internal/gateway/gateway.go:163–172, 200–210`) and `SetSkipAgentRestoreOnShutdown`.
- **Web UI removable (~7,449 TSX lines, ~20% of frontend):** `pages/Agents.tsx`
  (3,726), `components/McpLibraryPanel.tsx` (1,437), `McpAgentsPanel.tsx` (495),
  `SkillsPanel.tsx` (569), `SkillsInstallModal.tsx` (693), `AgentSyncNotice.tsx`
  (143), `OverviewSetup.tsx` (386, onboarding — verify agent coupling before
  counting it as removable). Sidebar tabs `agents` / `mcp` / `skills`
  (`Sidebar.tsx:65–67`, `App.tsx` tabOrder + lazy imports at lines 18, 22–23).
  `web/src/api/index.ts` agent/MCP/skills client sections (~lines 858–1110, 1135+,
  1180–1250). Built chunks today: `Agents-*.js` 93K, `McpLibraryPanel-*.js` 55K —
  i.e. removal saves little *startup* JS (already lazy) but shrinks binary/dist
  and kills the import graph that keeps agent code linked into the Go binary.
- **Binary-size effect (estimate, to be verified by the receiving model):**
  deleting ~32% of prod Go will not cut binary size by 32% (SQLite/mygo/runtime
  dominate), but it removes TOML/YAML/JSONC editors, process-spawning and
  skills-zip code entirely. Measure with `go build` + `du` before/after on a
  throwaway branch; do not guess.
- **Resident-structure effect:** agent detection is mostly on-demand (scan
  `~/.claude`, `~/.codex`, etc. per `/api/agents` call), so idle saving is mainly
  code-pages + `go:embed` assets, not heap. The bigger idle win from removal is
  *enabling* process splits (§5) without dragging agent-rewire lifecycle along.

### 1.3 Hard invariants (from `AGENTS.md` — must never be violated)

1. **Zero plaintext secrets in `config.toml` or Git.** Provider API keys, GCP
   service-account JSON, and the gateway master key live **only** in SQLite
   (`~/.lapwing/gateway.db`, mode `0600`). Never write secrets back to TOML.
   Never commit real keys, project IDs, personal paths, or `.db` files.
2. **Official APIs only, passive health only.** Talk only to documented
   official/third-party endpoints with user-owned credentials. **No**
   consumer-subscription OAuth hijacking/reverse-proxying. **No background
   timers polling upstreams for health** — health updates passively from real
   traffic or explicit manual Test actions. (This is why idle cost must come
   from process shape, not from "checking less often": there is no polling
   timer to delete. The one exception to be aware of: `internal/catalog`
   model-scores ETag refresh, 24h TTL, triggered from `/api/models/scores` —
   see §3.4.)
3. **Fail-closed, non-destructive agent config writes** (validate → archive
   `live-first-write` → patch only connection fields). **Moot if Agents are
   removed** — note it, don't cargo-cult it into a redesign that drops the feature.
4. **Localhost-first security.** Admin/backup/config-write/agent-control HTTP
   endpoints stay behind the localhost/auth guard (`internal/server/server.go:228, 546, 631`).
   Do not break **SSRF-safe remote media fetching** (`internal/adapter/media.go`:
   `ValidateSafeMediaURLString`, `OpenSafeMediaStream`, redirect-to-private-IP
   blocking) or **outbound header sanitization** (`internal/adapter/forward_headers.go`:
   allowlisted `User-Agent`/`anthropic-beta` passthrough, OpenCode session IDs;
   `ApplyCustomHeaders`/`sanitizeResponsesInput`).
5. **Test isolation.** Tests touching config/SQLite/agent files must isolate via
   `t.TempDir()`, `GATEWAY_DATA_DIR`, `HOME`, `XDG_CONFIG_HOME`. Never touch the
   developer's real `~/.lapwing`. No live upstream calls unless `LIVE_PROVIDER_TESTS=1`.
6. **13-language i18n parity.** Any UI copy change updates all 13 locales
   (`en, zh, zh-TW, ru, fr, pt, es, ja, tr, de, nl, id, fi` in
   `web/src/i18n/locales/*.json` + tray strings in `cmd/desktop/locales.json`),
   verified by `npm run check:i18n`. Removing Agents/MCP/Skills *reduces* this
   burden (fewer keys); a rewrite that keeps the web UI inherits it fully.

### 1.4 Non-goals (already stripped intentionally — do not re-add)

- **No update checker / self-updater.** Removed in `2c1a682` ("drop legacy
  cloud, telemetry, updater" — deleted `cmd/server/upgrade.go` etc.). The
  gateway must not phone home on any schedule.
- **No telemetry.** No usage beacons, no error reporting, no analytics exfil.
  Request logging (§3) is local SQLite only.
- **No consumer OAuth hijacking** (see invariant 2).

---

## 2. What the App Is

**OpenLapwing** is a lightweight, pure-Go (zero-CGO), local **multi-protocol AI
gateway + native desktop manager** for coding agents (Claude Code, Codex,
OpenCode, Pi, Antigravity CLI `agy`, Hermes Agent, OpenClaw).

It lets many incompatible clients (OpenAI Chat Completions, OpenAI Responses,
Anthropic Messages, Google Gemini Native/Vertex) talk to many providers through
one localhost endpoint, translating protocols bidirectionally, failing over
across providers, and presenting a single model list with context-window and
pricing metadata. A React admin UI (embedded in the binary) manages providers,
models, virtual routes, usage logs, and optionally agent takeover.

### 2.1 Binaries & UI embedding

| Binary | Source | Build | Role |
|---|---|---|---|
| `lapwing` (headless CLI) | `cmd/server` (325 prod LOC) | `make build` → `bin/lapwing` | Gateway daemon on `:8399`, serves inference API + embedded admin UI at `/`. Flags `-c/--config`, `-v/--version`, subcommand `mcp`. |
| `lapwing-desktop` | `cmd/desktop` (799 prod LOC) | `make desktop` / `scripts/build_app.sh` → universal `.app` | Same gateway **in-process** + mygo window (WKWebView on macOS) + system tray. Single-instance lock, port reclaim, hide-to-tray. |
| `lapwing smokecheck` | `cmd/smokecheck` (67 LOC) | manual | Tiny smoke tool; ignore for RAM analysis. |

Frontend: **React 19 + TypeScript + Tailwind CSS 4 + Vite 8**, embedded via
`web/embed.go` (`//go:embed all:dist`). Route-level `React.lazy` per tab and
lazy i18next locales (only English bundled eagerly; each other locale is an
on-demand chunk) — startup JS was cut 1.45 MB → ~524 KB by these changes
(supplied figure; measured index chunk today is 415K, see §4).

### 2.2 Config: two-tier store

| Tier | Location | Contents |
|---|---|---|
| Device prefs | `~/.lapwing/config.toml` (`config.toml` in repo root is a 346-byte template — **not** representative) | host/port/proxy, `default_model`, `active_providers`, affinity policy, `allow_lan`, retention days, `launch_at_login`, `minimize_to_tray` |
| Secrets SSOT | `~/.lapwing/gateway.db` (SQLite, WAL, `0600`, `modernc.org/sqlite` pure Go) | Providers incl. API keys / service-account JSON, per-model status/pricing/context/free flags, routes, quotas |

**User scale (supplied, consistent with code comments in `internal/gateway/runtime.go`):**
~17 providers, ~3,652 models, per-model pricing/context metadata, custom routes
(including nested routes), per-provider/per-model quotas, tri-state free toggles.
Full config JSON at that scale is **~734 KB** (supplied; re-capture size via
`GET /api/config` length or DB dump on the real install — never commit it).

### 2.3 Request flow (one paragraph)

Client → `internal/server` mux → `internal/router` (sticky affinity, `auto`
pool scoring, nested-route expansion, failover/freeze) → `internal/adapter`
(protocol translation, `thoughtSignature` persistence, header/body
customization, SSRF-safe media fetch) → upstream provider over
`config.NewDynamicTransport(proxy)`. Every attempt is logged by
`internal/metrics` into SQLite (batched, one row per request); passive health
outcomes feed back into pool scoring. The desktop shell (`cmd/desktop`) hosts
the same `gateway.Gateway` in-process and adds window/tray lifecycle only.

---

## 3. Architecture Inventory

Measured 2026-12-23: `wc -l` over `internal/` + `cmd/` Go files. **Prod Go:
58,774 lines. Test Go: 32,595 lines (104 files, 453 `Test` functions).**
Go version **1.27.x** (`go.mod` pins 1.27.3).

### 3.1 Backend packages (every `internal/` package)

| Package | Prod LOC | Test LOC / tests | Purpose | Removable? |
|---|---:|---:|---|---|
| `internal/adapter` | 12,055 (18 files) | 6,030 / 109 | **Protocol translation core.** OpenAI Chat/Responses ⇄ Anthropic Messages ⇄ Gemini Native/Vertex; `thoughtSignature` store (`signatures.go`), tool-call rescue, custom headers/body, SSRF media fetch, media adapters (OpenAI/Gemini/fal/KIE/Replicate/SeeAPI). Largest files: `adapter.go` 2,052, `anthropic_messages.go` 1,067, `openai_responses.go` 1,017. | No — this *is* the product. Hardest to port (§5, §6). |
| `internal/agent` | 14,306 (16 files) | 6,250 / 80 | Agent CLI detection, non-destructive JSON/JSONC/TOML/YAML config patching, protocol-matched Direct Mode, `live-first-write` archival + restore, running-session detection (`running_unix.go`), skills install/sync. `agent.go` 6,477 lines. | **Yes (§1.2)** |
| `internal/catalog` | 546 (1 file) | 222 / 4 | Embedded model-scores catalog (`baseline_model_scores.json`, 68K) + disk cache + ETag refresh (24h TTL, 1h backoff, 2 MiB cap). Offline-first lookups for score badges. | Keep (small) |
| `internal/config` | 4,599 (17 files) | 2,479 / 57 | Two-tier store, `Config.Clone()` deep copy, SQLite SSOT payloads, routes + cycle detection (`routes.go`), pricing/context/modality (`pricing.go`, `model_context.go`, `model_modality.go`), encrypted backup PBKDF2-SHA256 (210k iters) + AES-256-GCM (`backup.go` 769), system proxy, custom requests. | No |
| `internal/eventbus` | 83 (1 file) | 85 / 3 | In-process pub/sub (sync + async subscribers, panic recovery). Used only by desktop lifecycle (`desktop:window:show/hide`, `desktop:app:quit`). | Keep (trivial) or inline |
| `internal/gateway` | 856 (5 files) | 1,383 / 13 | Startup lifecycle: `SetupWithOptions`, `ListenOrReclaim` (safe port reclaim + older-instance upgrade handoff, SemVer compare), boot agent rewiring, graceful shutdown/restore, GC tuning (`runtime.go`). | No (rewire hooks die with Agents) |
| `internal/mcp` | 908 (1 file) | 258 / 1 | Built-in MCP server (`/mcp`, `/mcp/lapwing`): media-generation tools exposed to agents. | **Yes** |
| `internal/mcphub` | 751 (1 file) | 240 / 4 | MCP hub: upstream MCP server registry/proxy (`/mcp/hub`). | **Yes** |
| `internal/media` | 311 (1 file) | 180 / 4 | Local media artifact store under `~/.lapwing/media/` (128 MiB/file cap, retention pruning). | No |
| `internal/metrics` | 2,125 (3 files) | 888 / 13 | SQLite request log (WAL, batch flusher goroutine, 20,000-deep channel), dashboard/chart/stats, TTFT/TPS/cache-hit analytics, provider health map, local CLI session-log sync (read-only, historical rows excluded from usage queries). `metrics.go` 1,781. | No |
| `internal/model` | 1,087 (3 files) | 0 / 0 | Shared wire types: `CodexRequest`, `ChatMessage`, Gemini/Responses types, `RequestMetric`, dashboard/chart/log result types, `AgentInfo` (removable slice), media + MCP-library types. | Mostly no; `mcp_library.go` (110) removable |
| `internal/router` | 5,070 (5 files) | 3,023 / 49 | Session-fingerprint sticky affinity (map capped ~5,000, clear-all on overflow), `auto` pool scoring, custom priority/round-robin chains, nested-route expansion (depth-capped, visited-guarded), 429 failover, freeze/quota tracking (`pool.go` 1,523: 12 window maps), media routing. | No |
| `internal/server` | 14,814 (24 files) | 11,326 / 111 | HTTP API + SSE streaming, localhost admin guard, CORS, conformance endpoints (`/v1/chat/completions`, `/v1/responses`, `/v1/messages`, `/v1/models`, `/v1beta/models/*`, images/audio/video/tasks), `handleModels` dual-shape catalog, config/routes/backup APIs, playground endpoints, **plus removable agent/MCP/skills handlers (§1.2)**. `server.go` 5,478 lines. | Core no; ~3k lines removable |
| `internal/trace` | 72 (1 file) | 25 / 2 | Request-ID context + structured `trace.Event` logging + secret-redacting error wrapper (`Redact`). | Keep (trivial) |
| `cmd/desktop` | 799 (3 files) | 29 / 1 | mygo app: window factory, tray menu (13 tray locales), single-instance, `AppCoordinator` lifecycle (`lifecycle.go` 318). | Shape TBD by §5 |
| `cmd/server` | 325 (2 files) | 177 / 2 | Headless entrypoint + MCP bridge subcommand (226 of the 325). | Keep minus bridge |

**Largest prod files overall:** `agent/agent.go` 6,477 · `server/server.go` 5,478 ·
`router/router.go` 2,289 · `adapter/adapter.go` 2,052 · `metrics/metrics.go` 1,781 ·
`agent/direct_provider.go` 1,578 · `router/pool.go` 1,523 · `config/config.go` 1,370 ·
`server/gemini_generate.go` 1,204 · `server/anthropic_messages.go` 1,109.

### 3.2 Adapter / router / server / metrics / config detail

- **Adapter (`internal/adapter`):** `UpstreamAdapter` interface (`adapter.go:356`)
  with implementations `OpenAICompatibleAdapter`, `OpenAIResponsesAdapter`,
  `AnthropicMessagesAdapter`, `GoogleAIStudioAdapter`, `GCPVertexAIAdapter` +
  six media adapters behind `MediaAdapter`/`MediaTaskAdapter` (`media.go`).
  `thoughtSignature` persistence (`signatures.go`): L1 in-memory maps (signatures
  + reasoning, loaded `LIMIT 5000` from SQLite, 7-day DB prune, single-entry
  eviction at 5,000 in-memory) backed by `thought_signatures` /
  `tool_call_reasoning` tables. Header sanitization in `forward_headers.go`;
  SSRF-safe fetch (`ValidateSafeMediaURLString`, `NewSafeUpstreamHTTPClient`,
  `OpenSafeMediaStream`) in `media.go`/`adapter.go`. This package + `router`
  is where rewrite risk concentrates (§6).
- **Router (`internal/router`):** `Router.cfg` is a `Clone()` of server config
  (see §3.5 duplication). `poolState` (`pool.go:76–118`) holds 12 maps:
  cooldowns, reliability buckets, inFlight, rpmWindow, dailyCounts, tpmWindow,
  dailyTokens, toolRejections, toolBenchedUntil, rateLimit429s, frozenUntil
  (+ freeze SQLite store). Window maps are **pruned on access**
  (`pruneOlderThan`/`pruneTokenEntries`, 1-minute windows) — no idle sweeper,
  so untouched keys linger. Frozen/quota state persists to SQLite
  (`freeze_store.go`). Nested routes: `routes.go` `collect()` recurses with
  visited-set + depth cap; `config/routes.go` rejects cycles at save time
  (`findRouteCycle`, DFS white/grey/black).
- **Server (`internal/server`):** stdlib `http.ServeMux`. Inference:
  `/v1/chat/completions`, `/v1/responses` (+`/api/playground/*` aliases),
  `/v1/messages` (+`count_tokens`), `/v1/models`, `/v1beta/models/*` (Gemini
  generate), images/audio/video/tasks/media. Admin (localhost-guarded):
  `/api/config`, `/api/routes`, `/api/backup/*`, `/api/stats`, `/api/chart`,
  `/api/logs` (+`analytics`, `clear`), `/api/health`, `/api/ui/settings`,
  gateway reload/toggle/stop/protocol-check, provider/model test + fetch-models,
  model scores. Embedded UI served at `/` from `web.GetDistFS()`.
  `handleModels` (from `server.go:1217`) aggregates **all** providers' models
  into `[]map[string]interface{}` plus a parallel Gemini-shaped slice, then
  `json.Marshal`s the dual-shape response in one shot — the big transient
  allocation on every dashboard/coding-agent model-list refresh.
- **Metrics (`internal/metrics`):** `Manager` owns the `*sql.DB` (WAL,
  `synchronous=NORMAL`, `busy_timeout=5000`), a `batchChan` (buffer 20,000
  `*model.RequestMetric`) drained by `startBatchFlusher`, and `healthMap`.
  `GetDashboardData`/`GetChartData`/`QueryLogs*`/`QueryLogsAnalytics` run
  SQL aggregations over the `requests` table (indexes on date/timestamp/
  provider/cache/client/model/source). Retention default 365 days (user
  template: 90).
- **Config (`internal/config`):** `Config` → `[]ProviderConfig` → per-model
  maps `ModelStatus`, `ModelPricing`, `ModelContext`, `ModelQuotas`,
  `ModelFree`, plus `CustomHeaders`/`CustomBody`. `Clone()` deep-copies every
  slice and map (see `config.go:120–210`). Backup: PBKDF2-SHA256 210,000
  iterations + AES-256-GCM (`backup.go`). Routes: `RouteConfig`/`RouteTarget`
  with min-context aggregation and cycle rejection.
- **Gateway (`internal/gateway`):** `SetupWithOptions` loads config, opens
  metrics/SQLite, builds router/server/http.Client; `ListenOrReclaim` binds
  synchronously (reclaiming a port held by an older Lapwing via HTTP version
  probe + SemVer compare, else surfacing a native error); `Serve` runs boot
  agent rewiring async; `Shutdown` restores agent configs.
- **Catalog (`internal/catalog`):** embedded `baseline_model_scores.json`
  (69,720 bytes) + optional disk cache `model_scores_cache.json`; `MaybeRefreshAsync`
  at most once per 24h with ETag/304 and 1h error backoff, 2 MiB payload cap,
  cross-origin redirect block. Called from `/api/models/scores` handling.
  This is **not** inference health polling, but it is the only background-ish
  network refresh besides user-initiated fetches; a maximal-RAM/footprint
  design should decide whether it survives.
- **Media (`internal/media`):** on-disk artifact store; RAM cost is metadata
  pointers only, but list endpoints must stay bounded.

### 3.3 Frontend inventory

Pages (`web/src/pages/`, TSX lines): **Providers 9,301** (the monster page) ·
Agents 3,726 *(removable)* · Routes 2,691 · Settings 1,849 · Logs 1,826 ·
Overview 1,817 · Models 1,618 · Playground 1,090. Notable components:
`MultimodalPlayground` 2,512 · `ProviderModelSelector` 1,642 ·
`McpLibraryPanel` 1,437 *(removable)* · `SkillsInstallModal` 693 *(removable)* ·
`SkillsPanel` 569 *(removable)* · `McpAgentsPanel` 495 *(removable)* ·
`AgentSyncNotice` 143 *(removable)* · `api/index.ts` 1,295 (typed client for
every endpoint above). **Frontend TS/TSX total ≈ 38k lines.**

Tabs (`Sidebar.tsx`, `App.tsx`): Overview, Providers, Models, Routes,
**Agents, MCP, Skills (removable)**, Logs, Playground, Settings — each
`React.lazy`, loaded on first visit. Models page paginates client-side at
100 rows (`MODEL_ROWS_PAGE`, `filtered.slice(0, visibleRows)`,
`Models.tsx:591`); the server `/api/models` payload itself is **not**
paginated (see §3.2).

### 3.4 Go & frontend dependencies (`go.mod`: Go 1.27.3)

Direct Go requires (only five):

| Dep | Why it matters for RAM |
|---|---|
| `github.com/egoist/mygo v0.9.0` | Desktop shell: WKWebView (macOS) / WebView2 (Windows) / WebKitGTK (Linux) + tray + single-instance. **No memory/cache knobs are used** (window options set only title/URL/size/devtools in `cmd/desktop/main.go:302–314`). WKWebView baseline is the single largest idle cost (§4). |
| `modernc.org/sqlite v1.62.0` | Pure-Go (zero-CGO) SQLite: transpiled C SQLite + libc shim. Large code footprint; **each open connection carries its own page cache**. WAL mode. Primary suspect (with mygo) for binary size. |
| `github.com/pelletier/go-toml/v2 v2.4.3` | `config.toml` parse/write. |
| `github.com/klauspost/compress v1.20.4` | gzip/zlib for HTTP/payloads. |
| `golang.org/x/sys v0.49.0` | Platform syscalls (proxy, signals, process). |

Notable transitives (`go list -m all`): `modernc.org/libc`, `cloudflare/circl`,
`ProtonMail/go-crypto`, `ebitengine/purego` (mygo FFI), audio libs
(`hajimehoshi/go-mp3`, `jfreymuth/*`, `tphakala/*` — pulled via media adapters;
verify whether all are reachable in a stripped build).

Frontend (`web/package.json`): `react`/`react-dom` 19.3.1, `i18next` 27.1.1 +
`react-i18next`, `lucide-react`, `clsx`, `tailwind-merge`; dev: `vite` 8.3.8,
`@vitejs/plugin-react`, Tailwind 4 (`@tailwindcss/vite`), TypeScript 7.
**Built `web/dist`: 2,736,799 bytes of JS total**; entry chunk
`index-*.js` 415K + CSS 126K, Providers chunk 208K+, each non-English locale
~103–156K on disk. Only the entry + current route + current locale parse at
startup — but WKWebView still pays its own baseline before any of this (§4).

### 3.5 Where resident duplication lives (input to §5)

1. **Config deep copies.** `Server.cfg` (published snapshot) + `Router.cfg`
   (independent `Clone()` at construction and on every `UpdateConfig`) +
   transient `MutableConfig()` clones on write paths. Each `Clone()` copies,
   per provider: `Models []string` and the `ModelStatus`/`ModelPricing`/
   `ModelContext`/`ModelQuotas`/`ModelFree`/`CustomHeaders`/`CustomBody` maps.
   At 17 providers × 3,652 models this duplication is multiplied tens of
   thousands of map entries ×2–3 live copies. (Read path no longer clones —
   §4.3 — but write/update paths still do, and two full copies stay resident.)
2. **Model catalog fan-out.** Same model IDs repeated across providers'
   `Models` slices + per-provider `ModelStatus`/`ModelPricing`/`ModelContext`
   keys + pool scoring maps keyed by provider/model strings. No interning:
   identical strings are heap-distinct per map.
3. **`/api/models` transient.** Per call: aggregation maps + `[]map[string]interface{}`
   (OpenAI shape) + parallel Gemini-shape slice + one `json.Marshal` of the
   ~734 KB-class payload (dual shape ≈ 2×). GC pressure spike, not steady RSS,
   but dashboard polling turns it into steady churn.
4. **Pool window maps.** 12 maps in `poolState`, pruned only when their key is
   next touched. Long-idle providers keep stale slices alive indefinitely.
   Affinity map: hard clear-all at >5,000 entries (`router.go:280`).
5. **Signature/reasoning L1 caches.** Bounded at 5,000 entries each on load,
   single-entry eviction when full — bounded, but `PrefixParts` copies can be
   fat (whole conversation prefixes). DB-backed (7-day prune), L1 reload cost
   at boot.
6. **Metrics batch channel + health map.** 20,000-buffer channel of metric
   pointers (small at idle); `healthMap` one entry per provider (small).
   Dashboard/chart queries build full result slices per poll.
7. **SQLite page caches.** `SetMaxOpenConns(25)` / `SetMaxIdleConns(4)` /
   5-minute conn lifetime (`metrics.go:118–120`). Idle conns still hold caches;
   burst-opened conns (up to 25) each pay a cache. `PRAGMA cache_size` is left
   at driver default — the receiving model should measure it.
8. **WKWebView out-of-process helpers** (see §4): WebContent + GPU + Networking
   XPC services exist **whenever a window exists**, even hidden — unless the
   window is destroyed (now done on hide-to-tray, §4.3).

---

## 4. Measured Baseline

> Method: `ls -l`/`stat`, `file`, `lipo -info`, `du` for binaries;
> `ps`/`top`/`footprint` read-only against the already-running
> `/Applications/OpenLapwing.app` instance on 2026-12-23. No builds were run
> for this handoff. "Supplied" = user's prior measurements (kept where the
> spot-check differs; peaks matter more than a single idle sample).
> **Arch caveat:** this dev machine is Intel `x86_64` (`i7-8750H`), Go reports
> `darwin/amd64`, and the running `.app` executes its x86_64 slice. Numbers
> under Rosetta/native-arm64 will differ — pin the arch in any benchmark (§5.4).

### 4.1 Running processes

Supplied baseline (user-measured, treat as the reference):

| Process | RSS | Footprint | Peak footprint |
|---|---:|---:|---:|
| Go gateway (in desktop proc) | ~50 MB | 79.5 MB | ~101 MB |
| WebKit WebContent | — | ~145 MB | 342 MB |
| WebKit GPU helper | — | ~25 MB | — |
| WebKit Networking helper | — | ~24 MB | — |
| **Combined observed** | | **~206 MB** | |

Spot-check 2026-12-23 (app running from `/Applications`, window state unknown):

| PID | Process | RSS (`ps`) | Footprint (`footprint`) |
|---|---|---:|---:|
| 53179 | `OpenLapwing` (Go + mygo host) | 130,136 KB (~127 MB) | **75 MB** |
| 53892 | `com.apple.WebKit.WebContent` | 169,364 KB (~165 MB) | **57 MB** (35 MB dirty + 89 MB reclaimable WebKit malloc) |
| 53181 | `com.apple.WebKit.GPU` | 46,812 KB (~46 MB) | **26 MB** |
| 53183 | `com.apple.WebKit.Networking` | 32,604 KB (~32 MB) | **20 MB** |

Combined spot-check footprint ≈ **178 MB** (RSS sums double-count shared
pages — prefer footprint). The WebContent gap vs. supplied (57 vs. 145 MB)
likely reflects window-hidden/destroyed state (§4.3) vs. window-open peak;
peak (342 MB) is the number that hurts. **The receiving model must re-measure
in defined states: window open, window hidden-to-tray, headless-only.**

Key structural fact: mygo's WKWebView spawns out-of-process helpers; the Go
process footprint (75 MB) already includes the embedded gateway. There is no
separate "daemon" process to kill today — gateway and UI host are one process.

### 4.2 Binary sizes (measured)

| Artifact | Bytes | Human | Arch (`file`/`lipo`) |
|---|---:|---|---|
| `bin/lapwing` (headless, 2026-12-22) | 28,512,384 | 27M | Mach-O x86_64, single-arch |
| `bin/lapwing-desktop` (2026-12-23) | 22,317,536 | 21M | Mach-O x86_64, single-arch |
| `build/OpenLapwing` (universal) | 43,381,762 | 41M | Mach-O universal [x86_64 + arm64] |
| `/Applications/OpenLapwing.app` | — | 42M (`du`) | universal binary inside |

Notes: `scripts/build_app.sh` builds the universal desktop binary via
`lipo -create` from two `CGO_ENABLED=0` builds (`-ldflags -s -w` via
`scripts/version.sh`), copies it into `dist/OpenLapwing.app/Contents/MacOS/`,
ad-hoc codesigns, and copies the host-arch slice back to `bin/lapwing-desktop`.
`dist/` was empty at measurement time (no `.app` built there). The headless
binary measuring *larger* than the desktop single-arch slice is surprising
(desktop adds mygo) — likely build-date/frontend differences; **re-measure
both with identical flags before drawing conclusions**. Prior supplied figures
agreed in shape: universal desktop ~30 MB Go binary… *measured universal is
41M — flagging the difference here rather than silently inheriting it.*

### 4.3 Recent optimizations already done (do not redo)

Verified in tree at `28457e3`:

1. **Zero-copy `ConfigSnapshot()`** (`server.go:104–115`): read path returns
   the published immutable `*config.Config` pointer instead of deep-cloning.
   Supplied before/after: **2.85 MB / 7,766 allocs per `GetConfig` call →
   read path 2.23 ms → 744 ns**. Write paths still `Clone()` via
   `MutableConfig()`. Router keeps its own clone (see §3.5) — that part is
   *not* solved yet.
2. **`GOGC=50` default** (`internal/gateway/runtime.go`): `debug.SetGCPercent(50)`
   unless env `GOGC`/`GOMEMLIMIT` set. Comment cites ~3–4 MB saved vs. default
   100 at real scale (17 prov / ~3.6k models), sub-ms pauses.
3. **SQLite idle pool 25 → 4** (`metrics.go:118–120`): `MaxOpenConns 25`,
   `MaxIdleConns 4`, 5-min lifetime. Comment: every conn keeps its own page
   cache; retaining 25 "wastes tens of MB."
4. **Models pagination (UI-side):** 100-row window (`Models.tsx:591`).
   Server `/api/models` is still full-catalog (§3.2) — remaining lever.
5. **Lazy locales:** only `en` bundled; other 12 locales on-demand chunks
   (`web/src/i18n/index.ts`). Saves ~1.9 MB of parsed translations (comment).
6. **Route-level `React.lazy`:** startup JS **1.45 MB → 524 KB** (supplied;
   measured entry chunk 415K + CSS 126K today). Providers chunk (208K+) loads
   only on the Providers tab.
7. **Bounded modality memo (8,192):** `modalityCacheMax` in
   `model_modality.go:53` — user-controlled model names cannot grow it forever.
8. **Duplicate chart computation removed** (supplied; `GetChartData` paths in
   `metrics.go`/`server.go` were de-duplicated — verify by profiling, don't re-hunt blindly).
9. **Webview destroy-on-hide-to-tray** (`a40d3a8` + `28457e3`):
   `lifecycle.go` `scheduleWindowRelease()` (100 ms delay) → `win.Destroy()`
   when hidden with minimize-to-tray on; geometry saved; `ensureWindow()`
   factory recreates on tray/dock/second-instance. This is why the §4.1
   spot-check WebContent footprint can be far below the window-open peak.
10. **`OnWindowAllClosed` no-op** (`main.go:266` + comment): destroying the
    last window must not quit the app (tray survives). Quit stays explicit
    (tray Quit / Cmd+Q / web-API stop).
11. **Updater/telemetry/cloud stripped** (`2c1a682`): no update checks, no
    telemetry beacons exist to delete. Do not reintroduce.

### 4.4 Known remaining cost drivers (ranked hypothesis — to be tested)

1. **WKWebView baseline.** WebContent+GPU+Networking helpers ≈ 100–190 MB
   footprint combined even before page JS (143–342 MB peak supplied). mygo
   exposes **no memory knobs in current usage** (no cache-size, disk-cache,
   or process-model options set; `PageOptions` used only for DevTools).
   Whether mygo/WKWebView *can* be tuned (in-process webview, cache limits,
   `WKWebsiteDataStore` sizing) is an open question for §5 — do not assume.
2. **Go gateway steady heap:** config copies (§3.5.1) + catalog maps +
   pool maps + signature L1 + SQLite caches. Supplied ~50 MB RSS / 79.5 MB
   footprint (peak 101 MB) for the Go side alone.
3. **`/api/models` dual-shape encoding:** transient multi-MB alloc per call
   × dashboard/agent polling frequency. Cheap to fix (streaming encoder,
   single shape per `Accept`/path, or paginate server-side) — measure first.
4. **Config JSON ~734 KB** (supplied): parse/encode churn on `/api/config`
   and every `Clone()`. Interning/streaming candidate.
5. **Pool window maps pruned on access only** (§3.5.4): stale keys retained
   at idle; no idle eviction exists (and a timer would violate the passive
   spirit unless it only frees local memory — argue it explicitly).
6. **SQLite page caches per connection** (modernc defaults unmeasured):
   4 idle conns × default cache + WAL shared memory. Try `PRAGMA cache_size`
   / `mmap_size` experiments; note WAL `-shm`/`-wal` files are on-disk, RAM
   cost is the caches.

---

## 5. The Open Question for the Receiving Model

**Decide, with evidence and per-option estimates (MB saved, effort, risk, code
size), which architecture gets closest to the §1.1 goal.** Hand-waving
("Rust is smaller") without a measurement plan and a migration path is a fail.

### 5.1 Options to evaluate (at least these four)

**Option A — Stay in Go, squeeze further.**
Keep Go + React/mygo; attack: single config copy (kill Router clone),
interned model strings, streaming/single-shape `/api/models`, bounded pool
maps with idle eviction, SQLite cache tuning, `GOMEMLIMIT`/`GOGC` sweeps,
`malloc` arena tuning, removing Agents/MCP/Skills (§1.2), and **daemon/UI
process split** (headless `lapwing` daemon always resident; desktop becomes
a thin shell that spawns/connects — or doesn't). Estimate steady-state Go
RSS with/without each step. What is the floor for a Go daemon holding
3,652 models + SQLite (modernc) caches? Is the floor dominated by modernc
SQLite (→ consider `modernc` vs. cgo SQLite vs. embedded KV vs. files)?

**Option B — Rewrite in Rust.**
Estimate gateway-only RSS for an equivalent Rust daemon (no GC heap target,
no runtime — but honestly account for allocator arenas, Tokio/async
runtime, SQLite via `rusqlite`, TLS stacks). Choose a UI strategy and cost it:
(a) native **SwiftUI** shell (best macOS RAM, but macOS-only — Windows/Linux
builds exist today via `scripts/build_windows.sh`, `build_linux.sh`, AppImage);
(b) **Tauri**/system webview (still pays WebKit/WebView2 baseline — quantify
vs. mygo; adds Rust+JS IPC surface); (c) **egui** immediate-mode native
(no webview helpers; huge UI rewrite of 38k TSX lines to retain features);
(d) **ratatui** TUI (near-zero RAM, feature/UX regression for a 9,301-line
Providers page); (e) **no UI process at all** — browser-based admin UI served
by the daemon (see Option D overlap). Migration plan required: incremental
strangler (Rust daemon behind same `/v1/*` + `/api/*` contracts, Go UI/API
retired piecemeal) vs. big-bang. Protocol adapters are the hard part: size it
(`internal/adapter` 12,055 prod LOC + `router` 5,070 + `server` inference
handlers ~5k) and name the test corpus to port against (adapter 109 tests,
router 49, server 111 — including `thoughtSignature`, streaming TTFT,
failover cases; §6).

**Option C — Hybrid: tiny daemon + ephemeral UI.**
Daemon (Go or Rust) resident at minimum RAM; UI is a **separate ephemeral
process** spawned on demand (tray click / launch) that **exits on close** —
not destroy-window-only. Tray/supervisor is its own tiny process (or the
daemon doubles as supervisor via launchd/systemd/Windows service?). This is
A/B with a process boundary drawn differently: cost the supervisor, the
spawn/exit latency, single-instance/port semantics across two processes,
and what happens to in-flight SSE when UI dies. Compare honestly against
today's destroy-on-hide (§4.3.9), which already reclaims WebContent RAM
— when does full process exit beat it?

**Option D — Eliminate the desktop process entirely.**
Headless daemon + browser admin UI only (user opens `http://127.0.0.1:8399/`).
What is lost: tray icon/menu, "Open Dashboard", copy-address, launch-at-login
sync, single-instance activation, native error dialogs, clipboard bridge,
settings-menu integration, agent takeover helpers (already removable).
What is gained: zero WKWebView helpers at idle; the browser's own tab RAM is
the user's existing browser, paid only while the tab lives. Cost the
discoverability/onboarding regression and the localhost-guard implications
(browser origin/CORS vs. webview origin must be re-argued).

### 5.2 Process-architecture questions to answer explicitly

- Should tray/supervisor be a **separate tiny process** from the gateway?
  (Today: one process does gateway + window + tray.) Separate = tray survives
  gateway crash/restart, gateway can be <10 MB supervisor-free; joined =
  simpler lifecycle, one port-reclaim path. Pick one; justify with MB.
- Should the UI process **die on close** (spawn-on-demand) vs.
  **destroy-window-only** (today)? Windows/Linux equivalents?
- **Idle vs. active memory:** what may grow during a chat/stream/media request
  (request bodies, SSE buffers, media base64) and must return to baseline after?
  Propose explicit budgets (e.g. "idle 60 s after last request within X MB of
  cold baseline") and how to verify (heap profile / `footprint` sampling).
- **Cold-start RAM:** catalog scores load, signature L1 preload (up to 5,000
  rows ×2 tables), SQLite WAL recovery — measure boot transient vs. steady.

### 5.3 Data-structure questions to answer explicitly

- Where is the biggest **resident duplication** today (§3.5), and what is the
  shrink: **arenas/bump allocation** for immutable config, **string interning**
  for model/provider names, **mmap** for SQLite/catalog, **streaming JSON**
  for `/api/models` + `/api/config`, columnar/catalog-on-disk with paged reads?
- Model catalog: 3,652 entries × per-provider maps. Can the hot path hold
  `model_id → providers[] + min-price + max-context` precomputed once per
  config publish instead of re-aggregating per `/api/models` call?
- Analytics: dashboard/chart aggregates — precomputed rollups in SQLite vs.
  per-poll full scans + slice building?
- SQLite: measure `PRAGMA cache_size`, `page_count`, `mmap_size` per conn;
  test `cache_size` floors, `journal_mode` alternatives (WAL required?
  `synchronous=NORMAL` already), and max-open-conns 25→smaller under load.

### 5.4 Deliverable expected from the receiving model

Produce **all** of the following; partial answers ("Rust good, do Rust") fail:

1. **Ranked plan:** each step with **estimated MB saved** (idle and peak
   separately), **effort** (person-days, honestly), **risk** (what breaks),
   and **code size** delta (LOC/files deleted or added, incl. tests).
   Include the "remove Agents/MCP/Skills" step as step 0 with its measured
   binary/RAM effect.
2. **Recommended target architecture:** process diagram in words (what runs
   when, what spawns what, who owns the port/SQLite), language(s), UI
   strategy, and the **~50 MB verdict**: reachable? under which option?
   with which features sacrificed?
3. **Migration plan** for the recommended option (strangler steps with
   contract tests between them, or big-bang with freeze criteria), including
   how `thoughtSignature`, failover, nested routes, and i18n parity are
   preserved (§6) and how the 453-test suite maps to the new stack
   (golden-file/contract harness vs. rewrite).
4. **Benchmark harness proposal** (concrete enough to implement in an afternoon):
   launch headless with isolated temp `GATEWAY_DATA_DIR` (§7), seed a
   real-scale config (17 providers / ~3.6k models fixture, synthetic keys),
   hit `GET /api/models` (+`/v1/models`, `/api/config`, `/api/stats`) and one
   `POST /v1/chat/completions` (stub upstream or recorded fixture), sample
   **RSS + footprint (`footprint <pid>`, `top -stats rsize`, `/usr/bin/time -l`)**
   at t=0/10/60 s idle and under sustained load, on **pinned arch**
   (native arm64 slice vs. x86_64 — this dev box is Intel; say so), macOS
   (current `vm.*` also record compressor/swap delta). Repeat for desktop
   window open/hidden states if the option keeps a webview. Report **median
   of N runs**, not best-of.

---

## 6. Risks / Gotchas

**Correctness traps (a rewrite will step on these first):**

- **`thoughtSignature` persistence** (`signatures.go`, origin isolation,
  parallel tool calls sharing the first turn's signature, 7-day DB TTL,
  prefix-parts replay). Gemini/GCP returns 400s without exact signatures.
  Adapter tests (`protocol_test.go`, `protocol_audit_test.go`,
  `signatures_test.go`, `trailing_turn_test.go`…) encode dozens of scar-tissue
  cases. Port the *tests* first; treat any signature mismatch as P0.
- **Streaming TTFT & failover semantics:** first-token latency, mid-stream
  error → next provider, empty-reply rescue, 429 escalating freeze (24h),
  storm protection. Router pool tests (49) + server tests (111) are the spec.
- **Nested routes with cycle detection** (`config/routes.go` save-time reject;
  `router/routes.go` runtime visited/depth guard), **min-context route
  aggregation**, and **price/context discovery in `/v1/models`**
  (`applyModelMetadata`: max context, cheapest price across providers).
  Route entries override/dedupe real model IDs in `handleModels` — subtle.
- **Custom headers/body** per provider (`CustomHeaders`, `CustomBody` merge,
  sanitized forward headers §1.3.4), **optional API keys** (keyless providers),
  vendor-prefix model routing (`provider/model` disambiguation).

**Platform/security traps:**

- **Secrets:** SQLite SSOT `0600`; TOML must never gain keys; backups are
  PBKDF2+AES-GCM (210k iterations — keep or compatibly replace; backup files
  in the wild must still restore). Redact helper (`trace.Redact`) exists
  because errors leak keys — preserve equivalent redaction in any stack.
- **SQLite WAL behavior:** WAL + `busy_timeout`, batch writer, one-row-per-request
  logging across failover attempts (`e1b8a91`), retention pruning, legacy
  `data/gateway.db` → `~/.lapwing/gateway.db` migration (`VACUUM INTO`).
  A different store must migrate existing DBs or keep reading them.
- **macOS signing / single-instance / port reclaim:** ad-hoc codesign in
  `build_app.sh` (fresh-inode copy trick vs. SIGKILL 137), mygo
  `SetName("Lapwing")` + `RequestSingleInstanceLock` + `OnSecondInstance`,
  older-version handoff via HTTP probe (`gateway/reclaim.go`,
  `IsNewerVersion` SemVer). Reimplementing any of this in Rust/Swift/Tauri
  means re-proving: relaunch-while-tray-hidden, upgrade-replace, foreign
  process on :8399, Dock reopen.
- **i18n parity burden:** 13 locales × ~1,870 keys each + tray JSON;
  `check:i18n` enforces key/type/placeholder parity. A UI rewrite in
  SwiftUI/egui/TUI must either keep the web locales as source of truth or
  budget re-translation of every string. Removing Agents/MCP/Skills shrinks
  the key set — count keys before/after.
- **Test suite as safety net:** 453 tests / 32.6k LOC. It is the *only*
  executable spec for protocol translation. Any rewrite without a
  golden-request/response contract harness derived from these tests is
  unverifiable. `internal/model` has zero tests (types only) — wire-format
  risk sits in adapter/router/server tests.

**Must NOT regress (checklist for any proposal):**

1. Nested routes + save-time cycle rejection + runtime visited guard.
2. Min-context aggregation for routes; max-context + cheapest-price metadata
   in `/v1/models` (both OpenAI and Gemini shapes).
3. Custom headers/body, optional API keys, forwarded-header sanitization.
4. Request logging analytics (one row/request, TTFT/TPS, cache-hit, attempts).
5. Passive health (no new timers), localhost admin guard, SSRF-safe media fetch.
6. Encrypted backup/restore compatibility; launch-at-login; minimize-to-tray
   (or explicitly accepted loss under Option D).

---

## 7. How to Build / Run / Test Today

> Dev-machine quirks (this machine): **npm is broken** at `/opt/local/bin/npm`.
> Use `node /opt/local/lib/node_modules/npm/bin/npm-cli.js <args>` (Node at
> `/opt/local/bin/node`). **Go may need** `export PATH="/tmp/gosdk/go/bin:$PATH"`
> (toolchain `go1.27.5 darwin/amd64` lives there). Prefer those over system defaults.

### 7.1 Commands

```bash
# Full verification gate (AGENTS.md) BEFORE any change is "done":
cd web && npm run check:i18n && npm run build && cd ..
go test -race ./internal/...

# Desktop .app (universal arm64+amd64 → dist/OpenLapwing.app):
bash scripts/build_app.sh              # frontend + universal binary + .app + codesign
bash scripts/build_app.sh --no-frontend # reuse existing web/dist

# Make targets:
make build          # frontend + bin/lapwing (headless)
make desktop        # frontend + bin/lapwing-desktop
make run            # build + run headless (GATEWAY_ENV=development, :8399)
make run-desktop    # build + run desktop (window + tray)
make dev            # backend (:8399) + Vite HMR (:5173 proxied to :8399)
make preview        # build + single-binary preview (:8399)
make test           # go test -timeout=120s -v -count=1 ./...
make release-all    # darwin arm64/amd64 + linux/windows headless binaries
./scripts/build_all.sh  # macOS .app/DMG + Windows + Linux (+AppImage pieces)

# Focused tests:
go test ./cmd/...                       # cmd/server + cmd/desktop lifecycle
go test -race ./internal/...            # full backend (race detector)
go test ./internal/adapter/ -run TestProtocol -v   # spot-check adapters

# Manual RAM spot-checks (read-only, app already running):
ps -o pid,rss,vsz,comm -p <pid>
footprint <pid>                          # macOS footprint by category
lipo -info <binary>; file <binary>; ls -l bin/ build/
```

### 7.2 Isolation rules for smoke runs (never touch real data)

```bash
# ALWAYS isolate before launching anything that loads config/SQLite/agents:
export GATEWAY_DATA_DIR="$(mktemp -d /tmp/lapwing-smoke.XXXXXX)"
export HOME="$GATEWAY_DATA_DIR/home"        # or keep HOME, set XDG_CONFIG_HOME
export XDG_CONFIG_HOME="$GATEWAY_DATA_DIR/xdg"
export PORT=18499                            # avoid clashing with real :8399
./bin/lapwing -c "$GATEWAY_DATA_DIR/config.toml"   # headless smoke
# Desktop temp variant exists: make tmp-desktop (mktemp data dir + random port,
# trap-cleanup) — see Makefile tmp-desktop target.
# NEVER: run against ~/.lapwing/gateway.db, commit .db files or real keys.
# Tests must do the same via t.TempDir() (AGENTS.md invariant 5).
```

Notes: `make dev` expects `/api` + `/v1` proxied to `127.0.0.1:8399`
(`web/vite.config.ts`). `GATEWAY_ENV=development` is set by `make run*`.
The repo-root `config.toml` is a minimal template (`providers = []`) — the
real 17-provider config lives only on the user's machine in `~/.lapwing/`.

---

## Questions for the Receiving Model

1. **The ~50 MB verdict:** is gateway+UI ≈ 50 MB combined actually reachable?
   Under which option (A/B/C/D, §5.1), in which states (idle headless /
   idle tray / window open / under load), on which arch (native arm64 vs.
   x86_64)? State the floor you believe in and what evidence would prove you wrong.
2. **Ranked plan:** give the step-by-step table (MB saved idle + peak, effort
   in person-days, risk, LOC/test delta) — starting with "remove Agents/MCP/Skills"
   (§1.2). Which single step buys the most MB per unit risk? Which step would
   you *not* do, and why?
3. **Stay vs. rewrite:** if you recommend Rust, what gateway-only RSS do you
   predict (with Tokio/SQLite/TLS accounted), and what is the migration plan
   (strangler vs. big-bang) with contract tests extracted from the 453 existing
   tests? If you recommend staying in Go, what is the achievable Go floor and
   which costs (modernc SQLite? GC heap target? mygo?) remain irreducible?
4. **UI strategy:** SwiftUI vs. Tauri/webview vs. egui vs. ratatui TUI vs.
   browser-only admin (Option D)? Cost each in idle MB (helpers included),
   feature loss against today's 10 tabs, platform coverage (macOS/Windows/Linux
   all ship today), and i18n re-translation burden.
5. **Process shape:** separate tiny tray/supervisor process vs. joined?
   UI process dies on close vs. destroy-window-only (today's approach)?
   Argue with spawn/exit costs, SSE survival, and single-instance/port-reclaim
   semantics across the new boundary.
6. **Biggest resident duplication:** confirm or refute §3.5's ranking (config
   clones? catalog fan-out? `/api/models` transients? SQLite caches?) with a
   concrete profiling method (pprof heap profiles, `footprint` categories,
   allocation counters) — then prescribe interning/arenas/mmap/streaming per item.
7. **`/api/models`:** how do you fix the dual-shape full-catalog encoding
   (streaming encoder, per-path single shape, server pagination) without
   breaking coding agents that expect the full list + context/pricing metadata?
8. **SQLite:** measure `PRAGMA cache_size`/`mmap_size`/page_count per connection
   under modernc today; propose concrete PRAGMA/pool settings (or a store
   replacement) with expected MB and WAL-compatibility proof for existing DBs.
9. **Risks:** which §6 traps does your plan most likely spring (`thoughtSignature`,
   failover/TTFT, nested routes, backup crypto compat, macOS signing/single-instance),
   and what is the test or canary that catches each before release?
10. **Benchmark harness:** spec the §5.4.4 harness concretely (seeded real-scale
    fixture, stub upstream, `footprint`/`time -l` sampling at idle 0/10/60 s +
    load, N-run medians, pinned arch). What numbers, if measured, would make
    you abandon your recommended option?
11. **What would you delete that the user did not offer?** Beyond Agents/MCP/Skills,
    name any feature whose RAM/complexity cost exceeds its value (catalog refresh?
    session-log sync? media pipeline? playground?) — with the cost quantified.
12. **First PR:** if you could land exactly one change next week, what is it,
    how many MB does it save (idle/peak/binary), and how is it verified?
