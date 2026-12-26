#!/usr/bin/env python3
"""Phase-4 Go-vs-Rust differential parity suite:
  - Cross-protocol failover (Responses/Messages/Gemini -> OpenAI)
  - Malformed admin payloads & error codes
  - Backup preview error codes
  - Unfreeze, toggle pause/resume, logs/clear
  - Exact model scores values
  - MCP tools/call (list_models, unknown tool, path-traversal guard)
  - Media endpoints (missing prompt 400, paused 503)
Never touches ~/.lapwing or real keys.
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

    def reset(self):
        with self.lock:
            self.modes.clear()

    def set(self, key, status, payload):
        with self.lock:
            self.modes[key] = (status, payload)

    def lookup(self, prov):
        with self.lock:
            return self.modes.get(prov)


def make_stub(state: StubState):
    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a):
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
            mode = state.lookup(prov)
            if mode:
                st, payload = mode
                data = json.dumps(payload).encode()
                self.send_response(st)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            resp = {
                "id": "chatcmpl-p4",
                "object": "chat.completion",
                "created": 1700000000,
                "model": body.get("model", ""),
                "choices": [{"index": 0, "message": {"role": "assistant", "content": f"ok-{prov}"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 6, "completion_tokens": 4, "total_tokens": 10},
            }
            data = json.dumps(resp).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    return H


def call(url, method="GET", body=None, headers=None, timeout=10):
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
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, {k.lower(): v for k, v in r.headers.items()}, r.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()


def wait_up(port):
    for _ in range(80):
        try:
            st, _, _ = call(f"http://127.0.0.1:{port}/api/health", timeout=2)
            if st == 200:
                return
        except Exception:
            pass
        time.sleep(0.1)
    raise RuntimeError(f":{port} failed to start")


def pj(raw):
    try:
        return json.loads(raw.decode("utf-8", errors="replace"))
    except Exception:
        return raw.decode("utf-8", errors="replace")


def main():
    tmp = f"/tmp/lpe_{os.getpid()}"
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
        eb = dict(os.environ)
        if os.path.isdir("/tmp/gosdk/go/bin"):
            eb["PATH"] = "/tmp/gosdk/go/bin:" + eb.get("PATH", "")
        subprocess.run(["go", "build", "-o", go_bin, "./cmd/server"], cwd=ROOT, env=eb, check=True)

        gs, rs = StubState(), StubState()
        gsp, rsp = free_port(), free_port()
        threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", gsp), make_stub(gs)).serve_forever, daemon=True).start()
        threading.Thread(target=http.server.ThreadingHTTPServer(("127.0.0.1", rsp), make_stub(rs)).serve_forever, daemon=True).start()

        gp, rp = free_port(), free_port()
        gd, rd = os.path.join(tmp, "go"), os.path.join(tmp, "rs")
        for d in (gd, rd):
            os.makedirs(os.path.join(d, "home"), exist_ok=True)
            os.makedirs(os.path.join(d, "xdg"), exist_ok=True)
        procs.append(subprocess.Popen([go_bin], env=dict(os.environ, HOME=gd+"/home", XDG_CONFIG_HOME=gd+"/xdg", GATEWAY_DATA_DIR=gd, PORT=str(gp)), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        procs.append(subprocess.Popen([rs_bin], env=dict(os.environ, HOME=rd+"/home", XDG_CONFIG_HOME=rd+"/xdg", GATEWAY_DATA_DIR=rd, PORT=str(rp)), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        wait_up(gp); wait_up(rp)
        rt = open(rd + "/admin.token").read().strip()
        hg = {"Host": f"127.0.0.1:{gp}"}
        hr = {"Host": f"127.0.0.1:{rp}", "X-Lapwing-Token": rt}

        def save(p, h, sp):
            cfg = {
                "providers": [
                    {"name": "p1", "type": "openai_compatible", "base_url": f"http://127.0.0.1:{sp}/p1/v1", "api_key": "sk-1", "models": ["m1"], "model_status": {"m1": {"available": True}}},
                    {"name": "pb", "type": "openai_compatible", "base_url": f"http://127.0.0.1:{sp}/pb/v1", "api_key": "sk-2", "models": ["mb"], "model_status": {"mb": {"available": True}}},
                ],
                "active_providers": ["p1", "pb"],
                "routes": [{"id": "rc", "strategy": "priority", "enabled": True, "targets": [{"provider": "p1", "model": "m1", "enabled": True}, {"provider": "pb", "model": "mb", "enabled": True}]}],
            }
            st, _, _ = call(f"http://127.0.0.1:{p}/api/config", "POST", cfg, h)
            assert st == 200

        save(gp, hg, gsp); save(rp, hr, rsp)

        def unfreeze():
            for p, h in ((gp, hg), (rp, hr)):
                call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"all": True}, h)
                for n in ("p1", "pb"):
                    call(f"http://127.0.0.1:{p}/api/providers/unfreeze", "POST", {"provider": n}, h)
            gs.reset(); rs.reset()

        print("=== 1. CROSS-PROTOCOL FAILOVER (402 / 429 / 401 / 400-CTX) ===")
        for label, code, msg in [
            ("402-balance", 402, "your balance will not cover this job"),
            ("429-rate", 429, "too many requests"),
            ("401-auth", 401, "invalid_api_key"),
            ("400-ctx", 400, "context_length_exceeded: too many tokens"),
        ]:
            for pname, path, body in [
                ("responses", "/v1/responses", {"model": "rc", "input": "hi"}),
                ("messages", "/v1/messages", {"model": "rc", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
                ("gemini", "/v1beta/models/rc:generateContent", {"contents": [{"parts": [{"text": "hi"}]}]}),
            ]:
                unfreeze()
                gs.set("p1", code, {"error": {"message": msg}})
                rs.set("p1", code, {"error": {"message": msg}})
                sg, hgr, bg = call(f"http://127.0.0.1:{gp}{path}", "POST", body, hg)
                sr, hrr, br = call(f"http://127.0.0.1:{rp}{path}", "POST", body, hr)
                eq(f"xproto-fo:{label}:{pname}", (sg, hgr.get("x-provider")), (sr, hrr.get("x-provider")))

        print("\n=== 2. ADMIN BAD-JSON & BACKUP ERROR PARITY ===")
        for label, path, body in [
            ("bad-json-config", "/api/config", "{bad"),
            ("bad-json-routes", "/api/routes", "{bad"),
            ("bad-json-backup-preview", "/api/backup/preview", "{bad"),
            ("empty-backup-preview", "/api/backup/preview", {"backup": ""}),
        ]:
            sg, _, _ = call(f"http://127.0.0.1:{gp}{path}", "POST", body, {**hg, "Content-Type": "application/json"})
            sr, _, _ = call(f"http://127.0.0.1:{rp}{path}", "POST", body, {**hr, "Content-Type": "application/json"})
            eq(label, sg, sr)

        print("\n=== 3. EXACT MODEL SCORES VALUES ===")
        sg, _, bg = call(f"http://127.0.0.1:{gp}/api/models/scores?models=gpt-4o,claude-sonnet-4,gemini-2.5-pro,no-such-model-xyz", "GET", headers=hg)
        sr, _, br = call(f"http://127.0.0.1:{rp}/api/models/scores?models=gpt-4o,claude-sonnet-4,gemini-2.5-pro,no-such-model-xyz", "GET", headers=hr)
        jg, jr = pj(bg), pj(br)
        eq("scores:status", sg, sr)
        eq("scores:exact-map", jg.get("scores"), jr.get("scores"))
        eq("scores:unknown-omitted", "no-such-model-xyz" in (jg.get("scores") or {}), "no-such-model-xyz" in (jr.get("scores") or {}))

        print("\n=== 4. UNFREEZE / TOGGLE PAUSE-RESUME / LOGS CLEAR ===")
        sg, _, bg = call(f"http://127.0.0.1:{gp}/api/providers/unfreeze", "POST", {"all": True}, hg)
        sr, _, br = call(f"http://127.0.0.1:{rp}/api/providers/unfreeze", "POST", {"all": True}, hr)
        eq("unfreeze-all:status-keys", (sg, sorted(pj(bg).keys())), (sr, sorted(pj(br).keys())))

        call(f"http://127.0.0.1:{gp}/api/gateway/toggle", "POST", {}, hg)
        call(f"http://127.0.0.1:{rp}/api/gateway/toggle", "POST", {}, hr)
        # Media paused 503 check
        sg_m, _, _ = call(f"http://127.0.0.1:{gp}/v1/images/generations", "POST", {"prompt": "cat"}, hg)
        sr_m, _, _ = call(f"http://127.0.0.1:{rp}/v1/images/generations", "POST", {"prompt": "cat"}, hr)
        eq("media-paused-503", sg_m, sr_m)

        # Resume
        call(f"http://127.0.0.1:{gp}/api/gateway/toggle", "POST", {}, hg)
        call(f"http://127.0.0.1:{rp}/api/gateway/toggle", "POST", {}, hr)
        sg_r, _, _ = call(f"http://127.0.0.1:{gp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, hg)
        sr_r, _, _ = call(f"http://127.0.0.1:{rp}/v1/chat/completions", "POST", {"model": "rc", "messages": [{"role": "user", "content": "hi"}]}, hr)
        eq("gateway-resumed-200", sg_r, sr_r)

        # Media missing prompt 400
        for label, path, body in [
            ("media-img-missing-prompt", "/v1/images/generations", {}),
            ("media-tts-missing-input", "/v1/audio/speech", {}),
        ]:
            sg_e, _, _ = call(f"http://127.0.0.1:{gp}{path}", "POST", body, hg)
            sr_e, _, _ = call(f"http://127.0.0.1:{rp}{path}", "POST", body, hr)
            eq(label, sg_e, sr_e)

        # Logs clear
        sg_c, _, _ = call(f"http://127.0.0.1:{gp}/api/logs/clear", "POST", {}, hg)
        sr_c, _, _ = call(f"http://127.0.0.1:{rp}/api/logs/clear", "POST", {}, hr)
        eq("logs-clear:status", sg_c, sr_c)
        _, _, lg = call(f"http://127.0.0.1:{gp}/api/logs?limit=5", "GET", headers=hg)
        _, _, lr = call(f"http://127.0.0.1:{rp}/api/logs?limit=5", "GET", headers=hr)
        eq("logs-clear:total", pj(lg).get("total"), pj(lr).get("total"))

        print("\n=== 5. MCP TOOLS/CALL PARITY ===")
        for label, params in [
            ("mcp-list-models", {"name": "list_models", "arguments": {}}),
            ("mcp-unknown-tool", {"name": "no_such_tool", "arguments": {}}),
            ("mcp-transcribe-traversal", {"name": "transcribe_audio", "arguments": {"file_path": "/etc/passwd"}}),
        ]:
            req = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params}
            sg, _, bg = call(f"http://127.0.0.1:{gp}/mcp/lapwing", "POST", req, hg)
            sr, _, br = call(f"http://127.0.0.1:{rp}/mcp/lapwing", "POST", req, hr)
            jg, jr = pj(bg), pj(br)
            eq(f"{label}:status", sg, sr)
            eq(f"{label}:isError", (jg.get("result") or {}).get("isError"), (jr.get("result") or {}).get("isError"))
            eq(f"{label}:has-error", "error" in jg, "error" in jr)

        total = passed + len(failed)
        print(f"\n=== PHASE-4 PARITY SUMMARY: {passed}/{total} EXACT MATCHES ===")
        if failed:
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
