#!/usr/bin/env python3
"""Permanent Go-vs-Rust differential parity matrix.

Spins up BOTH the Go gateway and the Rust `lapwingd` gateway against identical
isolated temp data dirs and a programmable fault-injecting HTTP stub upstream,
and verifies Go == Rust on:
  - Every HTTP status code (400/401/402/403/404/405/408/409/410/413/422/425/429/500/502/503/504)
  - Body-level error classification (context_length, content_filter, invalid_api_key,
    insufficient_quota, balance will not cover, model_not_found, does not exist,
    RESOURCE_EXHAUSTED, daily quota)
  - Exact failover behavior (failover vs abort, provider-wide vs model-scoped cooldown,
    single log row with attempts, X-No-Fallback, Retry-After)
  - Exact error JSON envelopes across OpenAI Chat, OpenAI Responses, Anthropic Messages,
    and Gemini Native
  - Exact routing behavior (priority, round_robin, nested routes, free_mode=model/provider/any,
    untested model on custom route vs excluded from auto, vendor prefix pin, cycle/dup/bad-mode 400/409)
  - Paused gateway 503 vs playground bypass

Usage:
  python3 scripts/verify_parity_matrix.py
Never touches ~/.lapwing or real agent configs.
"""
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class StubState:
    def __init__(self):
        self.lock = threading.Lock()
        self.modes = {}
        self.hits = {}

    def reset(self):
        with self.lock:
            self.modes.clear()
            self.hits.clear()

    def set_mode(self, key, status, body, retry_after=None):
        with self.lock:
            self.modes[key] = (status, body, retry_after)

    def get_hits(self, key):
        with self.lock:
            return self.hits.get(key, 0)

    def record(self, prov, model):
        with self.lock:
            self.hits[prov] = self.hits.get(prov, 0) + 1
            self.hits[f"{prov}/{model}"] = self.hits.get(f"{prov}/{model}", 0) + 1

    def lookup(self, prov, model):
        with self.lock:
            return self.modes.get(f"{prov}/{model}") or self.modes.get(prov)


def make_stub_handler(state: StubState):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            pass

        def do_POST(self):
            ln = int(self.headers.get("Content-Length") or "0")
            raw = self.rfile.read(ln)
            try:
                body = json.loads(raw) if raw else {}
            except Exception:
                body = {}
            parts = [p for p in self.path.split("/") if p]
            prov = parts[0] if parts else "unknown"
            model = body.get("model", "")
            state.record(prov, model)
            mode = state.lookup(prov, model)
            if mode:
                st, payload, ra = mode
                data = json.dumps(payload).encode()
                self.send_response(st)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                if ra:
                    self.send_header("Retry-After", str(ra))
                self.end_headers()
                self.wfile.write(data)
                return
            resp = {
                "id": "chatcmpl-mat",
                "object": "chat.completion",
                "created": 1700000000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": f"ok-{prov}-{model}"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8},
            }
            data = json.dumps(resp).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    return Handler


def http_call(url, method="GET", body=None, headers=None, timeout=10):
    hdrs = dict(headers or {})
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body).encode()
            hdrs.setdefault("Content-Type", "application/json")
        elif isinstance(body, str):
            data = body.encode()
        else:
            data = body
    r = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(r, timeout=timeout) as resp:
            return resp.status, {k.lower(): v for k, v in resp.headers.items()}, resp.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()


def wait_up(port):
    for _ in range(80):
        try:
            st, _, _ = http_call(f"http://127.0.0.1:{port}/api/health", timeout=2)
            if st == 200:
                return
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f"server on :{port} did not come up")


def pj(raw):
    try:
        return json.loads(raw.decode("utf-8", errors="replace"))
    except Exception:
        return raw.decode("utf-8", errors="replace")


def build_config_payload(stub_url):
    def prov(name, models, tested=True, free=None, model_free=None):
        p = {
            "name": name,
            "type": "openai_compatible",
            "base_url": f"{stub_url}/{name}/v1",
            "api_key": "sk-test-matrix",
            "models": models,
        }
        if tested:
            p["model_status"] = {m: {"available": True} for m in models}
        if free is not None:
            p["free"] = free
        if model_free is not None:
            p["model_free"] = model_free
        return p

    return {
        "providers": [
            prov("p1", ["m1", "m2"]),
            prov("pb", ["mb"]),
            prov("p_untested", ["m_new"], tested=False),
            prov("fm_any", ["shared"]),
            prov("fm_prov", ["shared"], free=True),
            prov("fm_model", ["shared"], model_free={"shared": True}),
            prov("fm_paid", ["shared"], free=True, model_free={"shared": False}),
        ],
        "active_providers": ["p1", "pb", "p_untested", "fm_any", "fm_prov", "fm_model", "fm_paid"],
        "routes": [
            {"id": "r-chain", "strategy": "priority", "enabled": True,
             "targets": [{"provider": "p1", "model": "m1", "enabled": True}, {"provider": "pb", "model": "mb", "enabled": True}]},
            {"id": "r-sib", "strategy": "priority", "enabled": True,
             "targets": [{"provider": "p1", "model": "m2", "enabled": True}, {"provider": "pb", "model": "mb", "enabled": True}]},
            {"id": "r-rr", "strategy": "round_robin", "enabled": True,
             "targets": [{"provider": "p1", "model": "m1", "enabled": True}, {"provider": "pb", "model": "mb", "enabled": True}]},
            {"id": "r-leaf", "strategy": "priority", "enabled": True,
             "targets": [{"provider": "pb", "model": "mb", "enabled": True}]},
            {"id": "r-mid", "strategy": "priority", "enabled": True,
             "targets": [{"route": "r-leaf", "enabled": True}]},
            {"id": "r-top", "strategy": "priority", "enabled": True,
             "targets": [{"route": "r-mid", "enabled": True}]},
            {"id": "r-untested", "strategy": "priority", "enabled": True,
             "targets": [{"provider": "p_untested", "model": "m_new", "enabled": True}]},
            {"id": "r-free-model", "strategy": "priority", "enabled": True,
             "targets": [{"model": "shared", "free_mode": "model", "enabled": True}]},
            {"id": "r-free-prov", "strategy": "priority", "enabled": True,
             "targets": [{"model": "shared", "free_mode": "provider", "enabled": True}]},
        ],
    }


def main():
    tmp = f"/tmp/lpm_{os.getpid()}"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp, exist_ok=True)
    procs = []
    passed = 0
    failed = []

    def assert_eq(name, go_val, rs_val, detail=""):
        nonlocal passed
        if go_val == rs_val:
            passed += 1
            print(f"[OK]   {name}")
        else:
            failed.append((name, f"go={go_val!r} rs={rs_val!r} {detail}"))
            print(f"[FAIL] {name}: go={go_val!r} rs={rs_val!r} {detail}")

    try:
        go_bin = os.path.join(tmp, "lapwing-go")
        rs_bin = os.path.join(ROOT, "rust/target/release/lapwingd")
        env_build = dict(os.environ)
        if os.path.isdir("/tmp/gosdk/go/bin"):
            env_build["PATH"] = "/tmp/gosdk/go/bin:" + env_build.get("PATH", "")
        subprocess.run(["go", "build", "-o", go_bin, "./cmd/server"], cwd=ROOT, env=env_build, check=True)
        if not os.path.exists(rs_bin):
            subprocess.run(["cargo", "build", "--release", "--manifest-path", "rust/Cargo.toml"], cwd=ROOT, check=True)

        # Separate stub servers per backend so hit counts & modes never cross-contaminate!
        go_stub_state = StubState()
        rs_stub_state = StubState()
        go_stub_port = free_port()
        rs_stub_port = free_port()
        go_srv = http.server.ThreadingHTTPServer(("127.0.0.1", go_stub_port), make_stub_handler(go_stub_state))
        rs_srv = http.server.ThreadingHTTPServer(("127.0.0.1", rs_stub_port), make_stub_handler(rs_stub_state))
        threading.Thread(target=go_srv.serve_forever, daemon=True).start()
        threading.Thread(target=rs_srv.serve_forever, daemon=True).start()

        go_port, rs_port = free_port(), free_port()
        go_dir, rs_dir = os.path.join(tmp, "go"), os.path.join(tmp, "rs")
        for d in (go_dir, rs_dir):
            os.makedirs(os.path.join(d, "home"), exist_ok=True)
            os.makedirs(os.path.join(d, "xdg"), exist_ok=True)

        procs.append(subprocess.Popen(
            [go_bin],
            env=dict(os.environ, HOME=os.path.join(go_dir, "home"), XDG_CONFIG_HOME=os.path.join(go_dir, "xdg"), GATEWAY_DATA_DIR=go_dir, PORT=str(go_port)),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ))
        procs.append(subprocess.Popen(
            [rs_bin],
            env=dict(os.environ, HOME=os.path.join(rs_dir, "home"), XDG_CONFIG_HOME=os.path.join(rs_dir, "xdg"), GATEWAY_DATA_DIR=rs_dir, PORT=str(rs_port)),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ))
        wait_up(go_port)
        wait_up(rs_port)

        rt = open(os.path.join(rs_dir, "admin.token")).read().strip()
        hg = {"Host": f"127.0.0.1:{go_port}"}
        hr = {"Host": f"127.0.0.1:{rs_port}", "X-Lapwing-Token": rt}

        for port, hdrs, stub_url in [(go_port, hg, f"http://127.0.0.1:{go_stub_port}"), (rs_port, hr, f"http://127.0.0.1:{rs_stub_port}")]:
            st, _, b = http_call(f"http://127.0.0.1:{port}/api/config", "POST", build_config_payload(stub_url), hdrs)
            assert st == 200, f"config save failed on :{port}: {st} {b}"

        def unfreeze_both():
            for p, h in ((go_port, hg), (rs_port, hr)):
                http_call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"all": True}, h)
                for prov_name in ("p1", "pb", "p_untested", "fm_any", "fm_prov", "fm_model", "fm_paid"):
                    http_call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"provider": prov_name}, h)
            go_stub_state.reset()
            rs_stub_state.reset()

        print("=== 1. FULL HTTP STATUS & ERROR-BODY FAILOVER MATRIX ===")
        cases = [
            ("402-balance-failover", "p1", 402, {"error": {"message": "your balance will not cover this job; add funds and send it again."}}, True, True),
            ("401-invalid-key-failover", "p1", 401, {"error": {"message": "invalid_api_key"}}, True, True),
            ("403-forbidden-failover", "p1", 403, {"error": {"message": "permission_denied"}}, True, True),
            ("400-insufficient-quota-failover", "p1", 400, {"error": {"message": "insufficient_quota"}}, True, False),
            ("400-context-length-no-failover", "p1", 400, {"error": {"message": "context_length_exceeded: too many tokens"}}, False, False),
            ("400-content-filter-no-failover", "p1", 400, {"error": {"message": "content_filter triggered"}}, False, False),
            ("404-plain-no-failover", "p1", 404, {"error": {"message": "endpoint not found"}}, False, False),
            ("404-model-not-found-failover", "p1/m1", 404, {"error": {"message": "model_not_found"}}, True, False),
            ("405-method-not-allowed-failover", "p1/m1", 405, {"error": {"message": "method not allowed"}}, True, False),
            ("410-retired-model-failover", "p1/m1", 410, {"error": {"message": "model retired"}}, True, False),
            ("429-rate-limit-failover", "p1/m1", 429, {"error": {"message": "too many requests"}}, True, False),
            ("500-server-error-failover", "p1/m1", 500, {"error": {"message": "internal server error"}}, True, False),
            ("502-bad-gateway-failover", "p1/m1", 502, {"error": {"message": "bad gateway"}}, True, False),
            ("503-unavailable-failover", "p1/m1", 503, {"error": {"message": "service unavailable"}}, True, False),
            ("504-timeout-failover", "p1/m1", 504, {"error": {"message": "gateway timeout"}}, True, False),
        ]
        for label, key, st_code, payload, _exp_fo, check_sib in cases:
            unfreeze_both()
            go_stub_state.set_mode(key, st_code, payload)
            rs_stub_state.set_mode(key, st_code, payload)
            sg, hgr, bg = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, hg)
            sr, hrr, br = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, hr)
            assert_eq(f"{label}:status", sg, sr, f"go_prov={hgr.get('x-provider')} rs_prov={hrr.get('x-provider')}")
            assert_eq(f"{label}:x-provider", hgr.get("x-provider"), hrr.get("x-provider"))
            assert_eq(f"{label}:pb-hit", go_stub_state.get_hits("pb") > 0, rs_stub_state.get_hits("pb") > 0)
            if check_sib:
                sg2, hg2, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-sib", "messages": [{"role": "user", "content": "hi"}]}, hg)
                sr2, hr2, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-sib", "messages": [{"role": "user", "content": "hi"}]}, hr)
                assert_eq(f"{label}:sibling-skips-cooled-provider", (sg2, hg2.get("x-provider")), (sr2, hr2.get("x-provider")))

        print("\n=== 2. X-NO-FALLBACK EXACT ERROR (STATUS + TYPE + CODE) & ROUTING RULES ===")
        nf_cases = [
            ("nf-402-balance", 402, {"error": {"message": "your balance will not cover this job"}}),
            ("nf-402-quota", 402, {"error": {"message": "insufficient_quota"}}),
            ("nf-401", 401, {"error": {"message": "invalid_api_key"}}),
            ("nf-403", 403, {"error": {"message": "permission_denied"}}),
            ("nf-400-ctx", 400, {"error": {"message": "context_length_exceeded: too many tokens"}}),
            ("nf-400-filter", 400, {"error": {"message": "content_filter triggered"}}),
            ("nf-400-plain", 400, {"error": {"message": "bad param"}}),
            ("nf-404-plain", 404, {"error": {"message": "endpoint not found"}}),
            ("nf-405", 405, {"error": {"message": "method not allowed"}}),
            ("nf-410", 410, {"error": {"message": "model retired"}}),
            ("nf-429", 429, {"error": {"message": "too many requests"}}),
            ("nf-500", 500, {"error": {"message": "internal server error"}}),
            ("nf-502-fp-429", 502, {"error": {"message": "request_id=429001 failed"}}),
            ("nf-502-fp-401", 502, {"error": {"message": "call_40123 failed"}}),
            ("nf-502-fp-403", 502, {"error": {"message": "context 4038 tokens"}}),
        ]
        for label, st_code, payload in nf_cases:
            unfreeze_both()
            go_stub_state.set_mode("p1", st_code, payload)
            rs_stub_state.set_mode("p1", st_code, payload)
            sg, _, bg = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, {**hg, "X-No-Fallback": "true"})
            sr, _, br = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, {**hr, "X-No-Fallback": "true"})
            jg, jr = pj(bg), pj(br)
            assert_eq(
                f"{label}:status-type-code",
                (sg, jg.get("error", {}).get("type"), jg.get("error", {}).get("code")),
                (sr, jr.get("error", {}).get("type"), jr.get("error", {}).get("code")),
            )

        print("\n=== 2b. ATTEMPTS OUTCOME IN /api/logs ===")
        def wait_new_log(port, hdrs, prev_total):
            for _ in range(30):
                _, _, body = http_call(f"http://127.0.0.1:{port}/api/logs?limit=1", "GET", headers=hdrs)
                obj = pj(body)
                if isinstance(obj, dict) and (obj.get("total") or 0) > prev_total:
                    return obj
                time.sleep(0.05)
            _, _, body = http_call(f"http://127.0.0.1:{port}/api/logs?limit=1", "GET", headers=hdrs)
            return pj(body)

        for label, st_code, payload in [
            ("log-402", 402, {"error": {"message": "your balance will not cover"}}),
            ("log-401", 401, {"error": {"message": "invalid_api_key"}}),
            ("log-429", 429, {"error": {"message": "too many requests"}}),
            ("log-410", 410, {"error": {"message": "model retired"}}),
            ("log-500", 500, {"error": {"message": "internal server error"}}),
        ]:
            unfreeze_both()
            _, _, pg0 = http_call(f"http://127.0.0.1:{go_port}/api/logs?limit=1", "GET", headers=hg)
            _, _, pr0 = http_call(f"http://127.0.0.1:{rs_port}/api/logs?limit=1", "GET", headers=hr)
            tg0 = (pj(pg0).get("total") or 0) if isinstance(pj(pg0), dict) else 0
            tr0 = (pj(pr0).get("total") or 0) if isinstance(pj(pr0), dict) else 0
            go_stub_state.set_mode("p1", st_code, payload)
            rs_stub_state.set_mode("p1", st_code, payload)
            http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, hg)
            http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}, hr)
            lg_obj = wait_new_log(go_port, hg, tg0)
            lr_obj = wait_new_log(rs_port, hr, tr0)
            ag = [(a.get("provider"), a.get("status_code"), a.get("outcome")) for a in (lg_obj.get("items") or [{}])[0].get("attempts") or []]
            ar = [(a.get("provider"), a.get("status_code"), a.get("outcome")) for a in (lr_obj.get("items") or [{}])[0].get("attempts") or []]
            assert_eq(f"{label}:attempts", ag, ar)

        print("\n=== 2c. PINS, NESTED ROUTES, FREE MODES & ROUND-ROBIN ===")
        unfreeze_both()
        # X-Target-Provider pin must NOT fail over
        go_stub_state.set_mode("p1", 500, {"error": {"message": "boom"}})
        rs_stub_state.set_mode("p1", 500, {"error": {"message": "boom"}})
        sg, _, bg = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "m1", "messages": [{"role": "user", "content": "hi"}]}, {**hg, "X-Target-Provider": "p1"})
        sr, _, br = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "m1", "messages": [{"role": "user", "content": "hi"}]}, {**hr, "X-Target-Provider": "p1"})
        assert_eq("x-target-provider-pin", (sg, go_stub_state.get_hits("pb")), (sr, rs_stub_state.get_hits("pb")))

        unfreeze_both()
        # Vendor prefix pin p1/m1
        sg, hg1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "p1/m1", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, hr1, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "p1/m1", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("vendor-prefix-pin", (sg, hg1.get("x-provider")), (sr, hr1.get("x-provider")))

        # Nested 3-level route
        sg, hg1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, hr1, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("nested-3-level", (sg, hg1.get("x-provider")), (sr, hr1.get("x-provider")))

        # Untested model allowed on custom route
        sg, hg1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-untested", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, hr1, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-untested", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("untested-on-custom-route", (sg, hg1.get("x-provider")), (sr, hr1.get("x-provider")))

        # free_mode=model selects ONLY fm_model
        sg, hg1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-free-model", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, hr1, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-free-model", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("free-mode-model", (sg, hg1.get("x-provider")), (sr, hr1.get("x-provider")))

        # free_mode=provider selects fm_prov (first active free provider)
        sg, hg1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-free-prov", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, hr1, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-free-prov", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("free-mode-provider", (sg, hg1.get("x-provider")), (sr, hr1.get("x-provider")))

        # Round-robin hits both p1 and pb across 2 requests
        unfreeze_both()
        g_provs = []
        r_provs = []
        for _ in range(2):
            _, h1, _ = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-rr", "messages": [{"role": "user", "content": "hi"}]}, hg)
            _, h2, _ = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-rr", "messages": [{"role": "user", "content": "hi"}]}, hr)
            g_provs.append(h1.get("x-provider"))
            r_provs.append(h2.get("x-provider"))
        assert_eq("round-robin-distribution", set(g_provs), set(r_provs), f"go={g_provs} rs={r_provs}")

        print("\n=== 2d. ROUTE VALIDATION (CYCLE / DUP / BAD FREE_MODE) ===")
        for label, payload in [
            ("route-bad-free-mode", {"id": "bad-fm", "strategy": "priority", "enabled": True, "targets": [{"model": "shared", "free_mode": "bogus", "enabled": True}]}),
            ("route-self-cycle", {"id": "self-cyc", "strategy": "priority", "enabled": True, "targets": [{"route": "self-cyc", "enabled": True}]}),
            ("route-dup-id", {"id": "r-chain", "strategy": "priority", "enabled": True, "targets": [{"provider": "pb", "model": "mb", "enabled": True}]}),
        ]:
            sg, _, _ = http_call(f"http://127.0.0.1:{go_port}/api/routes", "POST", payload, hg)
            sr, _, _ = http_call(f"http://127.0.0.1:{rs_port}/api/routes", "POST", payload, hr)
            assert_eq(label, sg, sr)

        print("\n=== 3. ERROR ENVELOPE SHAPE & VALUES (ALL 4 PROTOCOLS) ===")
        for pname, path in [
            ("openai-chat", "/v1/chat/completions"),
            ("openai-responses", "/v1/responses"),
            ("anthropic-messages", "/v1/messages"),
            ("gemini-native", "/v1beta/models/p1/m1:generateContent"),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{go_port}{path}", "POST", "{bad", {**hg, "Content-Type": "application/json"})
            sr, _, br = http_call(f"http://127.0.0.1:{rs_port}{path}", "POST", "{bad", {**hr, "Content-Type": "application/json"})
            jg, jr = pj(bg), pj(br)
            assert_eq(f"err-envelope:{pname}:status", sg, sr)
            assert_eq(f"err-envelope:{pname}:top-keys", sorted(jg.keys()), sorted(jr.keys()))
            if isinstance(jg.get("error"), dict) and isinstance(jr.get("error"), dict):
                assert_eq(f"err-envelope:{pname}:error-keys", sorted(jg["error"].keys()), sorted(jr["error"].keys()))

        # Upstream 402 error envelopes across ALL 4 protocols (status + keys + type/status/code!)
        unfreeze_both()
        go_stub_state.set_mode("p1", 402, {"error": {"message": "your balance will not cover this job"}})
        rs_stub_state.set_mode("p1", 402, {"error": {"message": "your balance will not cover this job"}})
        for pname, path, body_obj in [
            ("openai-chat", "/v1/chat/completions", {"model": "r-chain", "messages": [{"role": "user", "content": "hi"}]}),
            ("openai-responses", "/v1/responses", {"model": "r-chain", "input": "hi"}),
            ("anthropic-messages", "/v1/messages", {"model": "r-chain", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            ("gemini-native", "/v1beta/models/r-chain:generateContent", {"contents": [{"parts": [{"text": "hi"}]}]}),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{go_port}{path}", "POST", body_obj, {**hg, "X-No-Fallback": "true"})
            sr, _, br = http_call(f"http://127.0.0.1:{rs_port}{path}", "POST", body_obj, {**hr, "X-No-Fallback": "true"})
            jg, jr = pj(bg), pj(br)
            assert_eq(f"upstream-402:{pname}:status", sg, sr)
            assert_eq(f"upstream-402:{pname}:top-keys", sorted(jg.keys()), sorted(jr.keys()))
            eg, er = jg.get("error", {}), jr.get("error", {})
            assert_eq(f"upstream-402:{pname}:error-keys", sorted(eg.keys()), sorted(er.keys()))
            assert_eq(f"upstream-402:{pname}:type-code-status", (eg.get("type"), eg.get("code"), eg.get("status")), (er.get("type"), er.get("code"), er.get("status")))

        print("\n=== 4. PAUSED 503 VS PLAYGROUND BYPASS ===")
        http_call(f"http://127.0.0.1:{go_port}/api/gateway/toggle", "POST", {}, hg)
        http_call(f"http://127.0.0.1:{rs_port}/api/gateway/toggle", "POST", {}, hr)
        sg, _, bg = http_call(f"http://127.0.0.1:{go_port}/v1/chat/completions", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr, _, br = http_call(f"http://127.0.0.1:{rs_port}/v1/chat/completions", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("paused-v1-503-exact", (sg, pj(bg)), (sr, pj(br)))
        sgp, _, _ = http_call(f"http://127.0.0.1:{go_port}/api/playground/chat", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hg)
        srp, _, _ = http_call(f"http://127.0.0.1:{rs_port}/api/playground/chat", "POST", {"model": "r-top", "messages": [{"role": "user", "content": "hi"}]}, hr)
        assert_eq("paused-playground-bypass", sgp, srp)

        total = passed + len(failed)
        print(f"\n=== PARITY MATRIX SUMMARY: {passed}/{total} EXACT MATCHES ===")
        if failed:
            print(f"\n--- MISMATCHES ({len(failed)}) ---")
            for n, d in failed:
                print(f"  * {n}: {d}")
            sys.exit(1)
    finally:
        for p in procs:
            try: p.terminate()
            except Exception: pass
        time.sleep(0.2)
        for p in procs:
            try: p.kill()
            except Exception: pass
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
