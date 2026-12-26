#!/usr/bin/env python3
"""Phase-3 Go-vs-Rust differential parity suite: auth, cross-protocol, admin APIs.

Runs freshly built Go and Rust gateways side by side against isolated temp dirs
and separate loopback stubs. Never touches ~/.lapwing or real credentials.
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


def make_stub_handler():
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
            model = body.get("model", "m1")
            if body.get("stream"):
                chunks = [
                    f'data: {json.dumps({"id":"c1","object":"chat.completion.chunk","created":1700000000,"model":model,"choices":[{"index":0,"delta":{"role":"assistant","content":"hello "},"finish_reason":None}]})}\n\n',
                    f'data: {json.dumps({"id":"c1","object":"chat.completion.chunk","created":1700000000,"model":model,"choices":[{"index":0,"delta":{"content":"world"},"finish_reason":"stop"}]})}\n\n',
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
                "id": "chatcmpl-p3",
                "object": "chat.completion",
                "created": 1700000000,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "parity-ok"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18},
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


def main():
    tmp = f"/tmp/lpa_{os.getpid()}"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp, exist_ok=True)
    procs = []
    passed = 0
    failed = []

    def eq(name, gv, rv, detail=""):
        nonlocal passed
        if gv == rv:
            passed += 1
            print(f"[OK]   {name}")
        else:
            failed.append((name, f"go={gv!r} rs={rv!r} {detail}"))
            print(f"[FAIL] {name}: go={gv!r} rs={rv!r} {detail}")

    try:
        go_bin = os.path.join(tmp, "lapwing-go")
        rs_bin = os.path.join(ROOT, "rust/target/release/lapwingd")
        env_build = dict(os.environ)
        if os.path.isdir("/tmp/gosdk/go/bin"):
            env_build["PATH"] = "/tmp/gosdk/go/bin:" + env_build.get("PATH", "")
        subprocess.run(["go", "build", "-o", go_bin, "./cmd/server"], cwd=ROOT, env=env_build, check=True)

        sp = free_port()
        threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", sp), make_stub_handler()).serve_forever, daemon=True).start()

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

        mkey = "sk-master-parity-123"
        cfg = {
            "api_key": mkey,
            "providers": [{
                "name": "p1",
                "type": "openai_compatible",
                "base_url": f"http://127.0.0.1:{sp}/p1/v1",
                "api_key": "sk-up-1",
                "models": ["m1"],
                "model_status": {"m1": {"available": True}},
            }],
            "active_providers": ["p1"],
            "routes": [{
                "id": "rc",
                "strategy": "priority",
                "enabled": True,
                "targets": [{"provider": "p1", "model": "m1", "enabled": True}],
            }],
        }
        for p, h in ((gp, hg), (rp, hr)):
            st, _, b = http_call(f"http://127.0.0.1:{p}/api/config", "POST", cfg, h)
            assert st == 200, f"cfg save :{p}: {st} {b}"

        print("=== 1. MASTER KEY AUTH PARITY ===")
        auth_endpoints = [
            ("models-openai", "GET", "/v1/models", None),
            ("models-gemini", "GET", "/v1beta/models", None),
            ("chat", "POST", "/v1/chat/completions", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}),
            ("responses", "POST", "/v1/responses", {"model": "rc", "input": "hi"}),
            ("messages", "POST", "/v1/messages", {"model": "rc", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            ("gemini", "POST", "/v1beta/models/rc:generateContent", {"contents": [{"parts": [{"text": "hi"}]}]}),
        ]
        # Note: admin token bypasses master key on Rust; test without X-Lapwing-Token!
        hg_pub = {"Host": f"127.0.0.1:{gp}"}
        hr_pub = {"Host": f"127.0.0.1:{rp}"}
        for name, method, path, body in auth_endpoints:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", method, body, hg_pub)
            sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", method, body, hr_pub)
            eq(f"auth-missing:{name}:status", sg, sr)
            eq(f"auth-missing:{name}:body", pj(bg), pj(br))

            sg2, _, _ = http_call(f"http://127.0.0.1:{gp}{path}", method, body, {**hg_pub, "Authorization": "Bearer wrong"})
            sr2, _, _ = http_call(f"http://127.0.0.1:{rp}{path}", method, body, {**hr_pub, "Authorization": "Bearer wrong"})
            eq(f"auth-wrong:{name}:status", sg2, sr2)

            sg3, _, _ = http_call(f"http://127.0.0.1:{gp}{path}", method, body, {**hg_pub, "Authorization": f"Bearer {mkey}"})
            sr3, _, _ = http_call(f"http://127.0.0.1:{rp}{path}", method, body, {**hr_pub, "Authorization": f"Bearer {mkey}"})
            eq(f"auth-bearer:{name}:status", sg3, sr3)

        # x-api-key, x-goog-api-key, ?key=
        for label, path, extra, q in [
            ("x-api-key", "/v1/messages", {"X-API-Key": mkey}, ""),
            ("x-goog-api-key", "/v1beta/models/rc:generateContent", {"X-Goog-Api-Key": mkey}, ""),
            ("query-key", "/v1beta/models/rc:generateContent", {}, f"?key={mkey}"),
        ]:
            body = {"model": "rc", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]} if "messages" in path else {"contents": [{"parts": [{"text": "hi"}]}]}
            sg, _, _ = http_call(f"http://127.0.0.1:{gp}{path}{q}", "POST", body, {**hg_pub, **extra})
            sr, _, _ = http_call(f"http://127.0.0.1:{rp}{path}{q}", "POST", body, {**hr_pub, **extra})
            eq(f"auth-alt:{label}", sg, sr)

        print("\n=== 2. CROSS-PROTOCOL NON-STREAM & STREAM PARITY ===")
        ah = {"Authorization": f"Bearer {mkey}"}
        for pname, path, obj in [
            ("chat", "/v1/chat/completions", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}),
            ("responses", "/v1/responses", {"model": "rc", "input": "hi"}),
            ("messages", "/v1/messages", {"model": "rc", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            ("gemini", "/v1beta/models/rc:generateContent", {"contents": [{"parts": [{"text": "hi"}]}]}),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", "POST", obj, {**hg_pub, **ah})
            sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", "POST", obj, {**hr_pub, **ah})
            jg, jr = pj(bg), pj(br)
            eq(f"xproto:{pname}:status", sg, sr)
            eq(f"xproto:{pname}:top-keys", sorted(jg.keys()), sorted(jr.keys()))
            if pname == "gemini":
                eq(f"xproto:{pname}:modelVersion", jg.get("modelVersion"), jr.get("modelVersion"))
                eq(f"xproto:{pname}:usage-keys", sorted((jg.get("usageMetadata") or {}).keys()), sorted((jr.get("usageMetadata") or {}).keys()))
            else:
                eq(f"xproto:{pname}:model", jg.get("model"), jr.get("model"))
                eq(f"xproto:{pname}:usage-keys", sorted((jg.get("usage") or {}).keys()), sorted((jr.get("usage") or {}).keys()))
                if pname == "responses":
                    eq(f"xproto:{pname}:id-prefix", (jg.get("id") or "").startswith("resp_"), (jr.get("id") or "").startswith("resp_"))
                elif pname == "messages":
                    eq(f"xproto:{pname}:id-prefix", (jg.get("id") or "").startswith("msg_"), (jr.get("id") or "").startswith("msg_"))

        for pname, path, obj in [
            ("chat-sse", "/v1/chat/completions", {"model": "rc", "stream": True, "messages": [{"role": "user", "content": "hi"}]}),
            ("responses-sse", "/v1/responses", {"model": "rc", "stream": True, "input": "hi"}),
            ("messages-sse", "/v1/messages", {"model": "rc", "stream": True, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            ("gemini-sse", "/v1beta/models/rc:streamGenerateContent?alt=sse", {"contents": [{"parts": [{"text": "hi"}]}]}),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", "POST", obj, {**hg_pub, **ah})
            sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", "POST", obj, {**hr_pub, **ah})
            eq(f"xproto-stream:{pname}:status", sg, sr)
            eq(f"xproto-stream:{pname}:has-hello", b"hello" in bg, b"hello" in br)
            eq(f"xproto-stream:{pname}:has-world", b"world" in bg, b"world" in br)

        print("\n=== 3. ADMIN API PARITY (STATS / CHART / LOGS / SCORES / MCP / SKILLS / AGENTS) ===")
        for rng, want_len in [("24h", 24), ("3d", 3), ("7d", 7), ("30d", 30)]:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}/api/chart?range={rng}", "GET", headers=hg)
            sr, _, br = http_call(f"http://127.0.0.1:{rp}/api/chart?range={rng}", "GET", headers=hr)
            jg, jr = pj(bg), pj(br)
            lg = len(jg.get("points") or jg.get("data") or jg) if isinstance(jg, (dict, list)) else -1
            lr = len(jr.get("points") or jr.get("data") or jr) if isinstance(jr, (dict, list)) else -1
            eq(f"chart:{rng}:status-keys", (sg, sorted(jg.keys()) if isinstance(jg, dict) else type(jg).__name__), (sr, sorted(jr.keys()) if isinstance(jr, dict) else type(jr).__name__))
            eq(f"chart:{rng}:len", lg, lr, f"want={want_len}")

        for label, path in [
            ("scores", "/api/models/scores?models=gpt-4o,claude-sonnet-4"),
            ("agents", "/api/agents"),
            ("mcp-servers", "/api/mcp/servers"),
            ("skills", "/api/skills"),
            ("logs-analytics", "/api/logs/analytics?range=24h"),
        ]:
            sg, _, bg = http_call(f"http://127.0.0.1:{gp}{path}", "GET", headers=hg)
            sr, _, br = http_call(f"http://127.0.0.1:{rp}{path}", "GET", headers=hr)
            jg, jr = pj(bg), pj(br)
            eq(f"admin:{label}:status", sg, sr)
            if isinstance(jg, dict) and isinstance(jr, dict):
                if label == "logs-analytics":
                    # Rust intentionally restored upstream v0.1.18 per-harness `clients` analytics alongside `providers`.
                    eq(f"admin:{label}:top-keys", sorted(list(jg.keys()) + ["clients"]), sorted(jr.keys()))
                else:
                    eq(f"admin:{label}:top-keys", sorted(jg.keys()), sorted(jr.keys()))

        # MCP tools/list exact 7 tool names parity
        mcp_req = {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
        sg, _, bg = http_call(f"http://127.0.0.1:{gp}/mcp/lapwing", "POST", mcp_req, {**hg, **ah})
        sr, _, br = http_call(f"http://127.0.0.1:{rp}/mcp/lapwing", "POST", mcp_req, {**hr, **ah})
        tg = sorted(t["name"] for t in (pj(bg).get("result") or {}).get("tools") or []) if isinstance(pj(bg), dict) else []
        tr = sorted(t["name"] for t in (pj(br).get("result") or {}).get("tools") or []) if isinstance(pj(br), dict) else []
        eq("mcp:tools-list", (sg, tg), (sr, tr))

        # Stats key parity
        sg, _, bg = http_call(f"http://127.0.0.1:{gp}/api/stats", "GET", headers=hg)
        sr, _, br = http_call(f"http://127.0.0.1:{rp}/api/stats", "GET", headers=hr)
        jg, jr = pj(bg), pj(br)
        eq("admin:stats:status", sg, sr)
        eq("admin:stats:keys", sorted(jg.keys()), sorted(jr.keys()))

        total = passed + len(failed)
        print(f"\n=== PHASE-3 PARITY SUMMARY: {passed}/{total} EXACT MATCHES ===")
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
