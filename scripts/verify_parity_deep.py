#!/usr/bin/env python3
"""Deep Go-vs-Rust differential parity suite (phase 2).

Tests every subtle server/router/adapter/protocol/admin behavior side by side
against freshly built Go and Rust gateways using isolated temp dirs and
separate fault-injecting loopback stubs. Never touches ~/.lapwing or real keys.
"""
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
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
        self.last_headers = {}
        self.last_body = {}

    def reset(self):
        with self.lock:
            self.modes.clear()
            self.hits.clear()
            self.last_headers.clear()
            self.last_body.clear()

    def set_mode(self, key, status, body, content_type="application/json", retry_after=None):
        with self.lock:
            self.modes[key] = (status, body, content_type, retry_after)

    def get_hits(self, key):
        with self.lock:
            return self.hits.get(key, 0)

    def record(self, prov, model, headers, body):
        with self.lock:
            self.hits[prov] = self.hits.get(prov, 0) + 1
            self.hits[f"{prov}/{model}"] = self.hits.get(f"{prov}/{model}", 0) + 1
            self.last_headers[prov] = {k.lower(): v for k, v in headers.items()}
            self.last_body[prov] = body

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
            state.record(prov, model, self.headers, body)
            mode = state.lookup(prov, model)
            if mode:
                st, payload, ct, ra = mode
                data = payload.encode() if isinstance(payload, str) else json.dumps(payload).encode()
                self.send_response(st)
                self.send_header("Content-Type", ct)
                self.send_header("Content-Length", str(len(data)))
                if ra:
                    self.send_header("Retry-After", str(ra))
                self.end_headers()
                self.wfile.write(data)
                return
            if body.get("stream"):
                chunks = [
                    'data: {"id":"chatcmpl-s","object":"chat.completion.chunk","created":1700000000,"model":"' + model + '","choices":[{"index":0,"delta":{"role":"assistant","content":"hi "},"finish_reason":null}]}\n\n',
                    'data: {"id":"chatcmpl-s","object":"chat.completion.chunk","created":1700000000,"model":"' + model + '","choices":[{"index":0,"delta":{"content":"there"},"finish_reason":"stop"}]}\n\n',
                    'data: [DONE]\n\n',
                ]
                data = "".join(chunks).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            resp = {
                "id": "chatcmpl-deep",
                "object": "chat.completion",
                "created": 1700000000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": f"ok-{prov}-{model}"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 7, "completion_tokens": 5, "total_tokens": 12},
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


def wait_new_log(port, hdrs, prev_total):
    for _ in range(30):
        _, _, body = http_call(f"http://127.0.0.1:{port}/api/logs?limit=1", "GET", headers=hdrs)
        obj = pj(body)
        if isinstance(obj, dict) and (obj.get("total") or 0) > prev_total:
            return obj
        time.sleep(0.05)
    _, _, body = http_call(f"http://127.0.0.1:{port}/api/logs?limit=1", "GET", headers=hdrs)
    return pj(body)


def main():
    tmp = f"/tmp/lpd_{os.getpid()}"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp, exist_ok=True)
    procs = []
    passed = 0
    failed = []

    def eq(name, go_val, rs_val, detail=""):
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

        g_st, r_st = StubState(), StubState()
        g_sp, r_sp = free_port(), free_port()
        threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", g_sp), make_stub_handler(g_st)).serve_forever, daemon=True).start()
        threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", r_sp), make_stub_handler(r_st)).serve_forever, daemon=True).start()

        gp, rp = free_port(), free_port()
        gd, rd = os.path.join(tmp, "go"), os.path.join(tmp, "rs")
        for d in (gd, rd):
            os.makedirs(os.path.join(d, "home"), exist_ok=True)
            os.makedirs(os.path.join(d, "xdg"), exist_ok=True)

        procs.append(subprocess.Popen(
            [go_bin],
            env=dict(os.environ, HOME=os.path.join(gd, "home"), XDG_CONFIG_HOME=os.path.join(gd, "xdg"), GATEWAY_DATA_DIR=gd, PORT=str(gp)),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ))
        procs.append(subprocess.Popen(
            [rs_bin],
            env=dict(os.environ, HOME=os.path.join(rd, "home"), XDG_CONFIG_HOME=os.path.join(rd, "xdg"), GATEWAY_DATA_DIR=rd, PORT=str(rp)),
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ))
        wait_up(gp)
        wait_up(rp)
        rt = open(os.path.join(rd, "admin.token")).read().strip()
        hg = {"Host": f"127.0.0.1:{gp}"}
        hr = {"Host": f"127.0.0.1:{rp}", "X-Lapwing-Token": rt}

        def save_cfg(port, hdrs, sp):
            cfg = {
                "providers": [
                    {
                        "name": "p1",
                        "type": "openai_compatible",
                        "base_url": f"http://127.0.0.1:{sp}/p1/v1",
                        "api_key": "sk-secret-deep-1",
                        "models": ["m1"],
                        "model_status": {"m1": {"available": True}},
                        "model_context": {"m1": 64000},
                        "model_pricing": {"m1": {"input_per_1m": 1.0, "output_per_1m": 2.0, "currency": "USD"}},
                        "custom_headers": {"X-Custom-Prov": "yes-123"},
                        "custom_body": {"extra_flag": True},
                    },
                    {
                        "name": "pb",
                        "type": "openai_compatible",
                        "base_url": f"http://127.0.0.1:{sp}/pb/v1",
                        "api_key": "sk-secret-deep-2",
                        "models": ["mb"],
                        "model_status": {"mb": {"available": True}},
                    },
                ],
                "active_providers": ["p1", "pb"],
                "routes": [
                    {"id": "rc", "strategy": "priority", "enabled": True,
                     "targets": [{"provider": "p1", "model": "m1", "enabled": True}, {"provider": "pb", "model": "mb", "enabled": True}]},
                ],
                "setup_completed": True,
            }
            st, _, b = http_call(f"http://127.0.0.1:{port}/api/config", "POST", cfg, hdrs)
            assert st == 200, f"cfg save failed :{port}: {st} {b}"

        save_cfg(gp, hg, g_sp)
        save_cfg(rp, hr, r_sp)

        def unfreeze():
            for p, h in ((gp, hg), (rp, hr)):
                http_call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"all": True}, h)
                for n in ("p1", "pb"):
                    http_call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"provider": n}, h)
            g_st.reset()
            r_st.reset()

        print("=== 1. PATH NORMALIZATION & STREAM FALSE OVERRIDE ===")
        for label, path in [
            ("doubled-v1-chat", "/v1/v1/chat/completions"),
            ("trailing-slash-chat", "/v1/chat/completions/"),
            ("doubled-v1-models", "/v1/v1/models"),
            ("trailing-slash-models", "/v1/models/"),
        ]:
            body = {"model": "rc", "messages": [{"role": "user", "content": "hi"}]} if "chat" in path else None
            method = "POST" if body else "GET"
            sg, _, _ = http_call(f"http://127.0.0.1:{gp}{path}", method, body, hg)
            sr, _, _ = http_call(f"http://127.0.0.1:{rp}{path}", method, body, hr)
            eq(label, sg, sr)

        # Explicit stream: false must NOT be overridden by Accept: text/event-stream
        sg, hgr, bg = http_call(f"http://127.0.0.1:{gp}/v1/chat/completions", "POST", {"model": "rc", "stream": False, "messages": [{"role": "user", "content": "hi"}]}, {**hg, "Accept": "text/event-stream"})
        sr, hrr, br = http_call(f"http://127.0.0.1:{rp}/v1/chat/completions", "POST", {"model": "rc", "stream": False, "messages": [{"role": "user", "content": "hi"}]}, {**hr, "Accept": "text/event-stream"})
        eq("stream-false-accept-sse", (sg, "application/json" in hgr.get("content-type", "")), (sr, "application/json" in hrr.get("content-type", "")))

        print("\n=== 2. CORS HEADERS ===")
        for label, origin in [
            ("cors-evil-origin", "https://evil.example.com"),
            ("cors-null-origin", "null"),
            ("cors-local-origin", "http://127.0.0.1:5173"),
            ("cors-no-origin", None),
        ]:
            eg = dict(hg)
            er = dict(hr)
            if origin is not None:
                eg["Origin"] = origin
                er["Origin"] = origin
            sg, hgr, _ = http_call(f"http://127.0.0.1:{gp}/v1/models", "GET", headers=eg)
            sr, hrr, _ = http_call(f"http://127.0.0.1:{rp}/v1/models", "GET", headers=er)
            eq(f"{label}:status", sg, sr)
            eq(f"{label}:acao", hgr.get("access-control-allow-origin"), hrr.get("access-control-allow-origin"))

        print("\n=== 3. STREAMING ERROR STATUS PARITY ===")
        for label, st_code, payload in [
            ("stream-err-402", 402, {"error": {"message": "your balance will not cover this job"}}),
            ("stream-err-401", 401, {"error": {"message": "invalid_api_key"}}),
            ("stream-err-429", 429, {"error": {"message": "too many requests"}}),
            ("stream-err-400-ctx", 400, {"error": {"message": "context_length_exceeded"}}),
            ("stream-err-500", 500, {"error": {"message": "boom"}}),
        ]:
            unfreeze()
            g_st.set_mode("p1", st_code, payload)
            r_st.set_mode("p1", st_code, payload)
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}/v1/chat/completions", "POST", {"model": "rc", "stream": True, "messages": [{"role": "user", "content": "hi"}]}, {**hg, "X-No-Fallback": "true"})
            sr, _, br = http_call(f"http://127.0.0.1:{rp}/v1/chat/completions", "POST", {"model": "rc", "stream": True, "messages": [{"role": "user", "content": "hi"}]}, {**hr, "X-No-Fallback": "true"})
            jg, jr = pj(bg), pj(br)
            eq(f"{label}:status-type-code", (sg, jg.get("error", {}).get("type"), jg.get("error", {}).get("code")), (sr, jr.get("error", {}).get("type"), jr.get("error", {}).get("code")))

        print("\n=== 4. CUSTOM REQUEST & HEADER SANITIZATION ===")
        unfreeze()
        http_call(f"http://127.0.0.1:{gp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, {**hg, "X-Evil-Leak": "bad", "User-Agent": "codex-cli/1.0"})
        http_call(f"http://127.0.0.1:{rp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, {**hr, "X-Evil-Leak": "bad", "User-Agent": "codex-cli/1.0"})
        eq("custom-header-forwarded", g_st.last_headers["p1"].get("x-custom-prov"), r_st.last_headers["p1"].get("x-custom-prov"))
        eq("evil-header-stripped", "x-evil-leak" in g_st.last_headers["p1"], "x-evil-leak" in r_st.last_headers["p1"])
        eq("custom-body-forwarded", g_st.last_body["p1"].get("extra_flag"), r_st.last_body["p1"].get("extra_flag"))

        print("\n=== 5. CLIENT DETECTION IN /api/logs ===")
        for label, extra_hdrs in [
            ("ua-codex", {"User-Agent": "codex-cli/1.2"}),
            ("ua-claude", {"User-Agent": "claude-code/2.0"}),
            ("ua-claude-desktop", {"User-Agent": "Claude-Desktop/1.0"}),
            ("ua-opencode", {"User-Agent": "opencode/1.0"}),
            ("ua-openclaw", {"User-Agent": "openclaw/0.5"}),
            ("ua-hermes", {"User-Agent": "hermes-agent/1.0"}),
            ("ua-pi", {"User-Agent": "pi-coding-agent/1.0"}),
            ("ua-antigravity", {"User-Agent": "antigravity/1.0"}),
            ("ua-cursor", {"User-Agent": "Cursor/1.0"}),
            ("hdr-x-client", {"User-Agent": "curl/8.0", "X-Client": "MyTool"}),
        ]:
            _, _, pg0 = http_call(f"http://127.0.0.1:{gp}/api/logs?limit=1", "GET", headers=hg)
            _, _, pr0 = http_call(f"http://127.0.0.1:{rp}/api/logs?limit=1", "GET", headers=hr)
            tg0 = (pj(pg0).get("total") or 0) if isinstance(pj(pg0), dict) else 0
            tr0 = (pj(pr0).get("total") or 0) if isinstance(pj(pr0), dict) else 0
            http_call(f"http://127.0.0.1:{gp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, {**hg, **extra_hdrs})
            http_call(f"http://127.0.0.1:{rp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, {**hr, **extra_hdrs})
            lg = wait_new_log(gp, hg, tg0)
            lr = wait_new_log(rp, hr, tr0)
            cg = (lg.get("items") or [{}])[0].get("client")
            cr = (lr.get("items") or [{}])[0].get("client")
            eq(f"client:{label}", cg, cr)

        print("\n=== 6. ERROR ENVELOPES ACROSS ALL 4 PROTOCOLS (401, 429, 400-CTX) ===")
        for label, st_code, payload in [
            ("401", 401, {"error": {"message": "invalid_api_key"}}),
            ("429", 429, {"error": {"message": "too many requests"}}),
            ("400-ctx", 400, {"error": {"message": "context_length_exceeded: too many tokens"}}),
        ]:
            unfreeze()
            g_st.set_mode("p1", st_code, payload)
            r_st.set_mode("p1", st_code, payload)
            for pname, path, obj in [
                ("chat", "/v1/chat/completions", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}),
                ("resp", "/v1/responses", {"model": "rc", "input": "hi"}),
                ("anth", "/v1/messages", {"model": "rc", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
                ("gem", "/v1beta/models/rc:generateContent", {"contents": [{"parts": [{"text": "hi"}]}]}),
            ]:
                sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", "POST", obj, {**hg, "X-No-Fallback": "true"})
                sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", "POST", obj, {**hr, "X-No-Fallback": "true"})
                jg, jr = pj(bg), pj(br)
                eg, er = jg.get("error", {}), jr.get("error", {})
                eq(f"proto-{label}:{pname}", (sg, sorted(jg.keys()), sorted(eg.keys()), eg.get("type"), eg.get("code"), eg.get("status")), (sr, sorted(jr.keys()), sorted(er.keys()), er.get("type"), er.get("code"), er.get("status")))

        print("\n=== 7. SINGLE MODEL PLACEHOLDER / 404 & PAGINATION ===")
        for label, path in [
            ("single-openai-known", "/v1/models/m1"),
            ("single-openai-unknown", "/v1/models/no-such-model"),
            ("single-gemini-known", "/v1beta/models/m1"),
            ("single-gemini-unknown", "/v1beta/models/no-such-model"),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", "GET", headers=hg)
            sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", "GET", headers=hr)
            jg, jr = pj(bg), pj(br)
            if isinstance(jg, dict): jg.pop("created", None); jg.pop("created_at", None)
            if isinstance(jr, dict): jr.pop("created", None); jr.pop("created_at", None)
            eq(f"{label}:status", sg, sr)
            eq(f"{label}:keys", sorted(jg.keys()), sorted(jr.keys()))

        print("\n=== 8. ADMIN CONFIG PRESERVATION (SECRET + SETUP_COMPLETED) ===")
        # Re-save config omitting api_key and setup_completed
        st_g, _, _ = http_call(f"http://127.0.0.1:{gp}/api/config", "POST", {"providers": [{"name": "p1", "type": "openai_compatible", "base_url": f"http://127.0.0.1:{g_sp}/p1/v1", "models": ["m1"]}], "active_providers": ["p1"]}, hg)
        st_r, _, _ = http_call(f"http://127.0.0.1:{rp}/api/config", "POST", {"providers": [{"name": "p1", "type": "openai_compatible", "base_url": f"http://127.0.0.1:{r_sp}/p1/v1", "models": ["m1"]}], "active_providers": ["p1"]}, hr)
        eq("config-resave-status", st_g, st_r)
        _, _, cg = http_call(f"http://127.0.0.1:{gp}/api/config", "GET", headers=hg)
        _, _, cr = http_call(f"http://127.0.0.1:{rp}/api/config", "GET", headers=hr)
        jg, jr = pj(cg), pj(cr)
        pg = (jg.get("config") or jg).get("providers") or []
        pr = (jr.get("config") or jr).get("providers") or []
        eq("config-setup-completed-preserved", (jg.get("config") or jg).get("setup_completed"), (jr.get("config") or jr).get("setup_completed"))
        eq("config-secret-masked-preserved", bool(pg[0].get("api_key")), bool(pr[0].get("api_key")))
        eq("config-no-plaintext-secret", "sk-secret-deep-1" in cg.decode(), "sk-secret-deep-1" in cr.decode())

        total = passed + len(failed)
        print(f"\n=== DEEP PARITY SUMMARY: {passed}/{total} EXACT MATCHES ===")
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
