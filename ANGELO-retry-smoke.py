#!/usr/bin/env python3
"""Drive `codex app-server` over stdio against ANGELO-retry-stub.py (local only, no credentials).

Usage: ANGELO-retry-smoke.py CODEX_BINARY OUT_JSONL [REPORT=true|false] [RETRY_AFTER=2]
Writes every JSON line the app-server sends (each with a `_t` monotonic receipt time added) to
OUT_JSONL and prints the turn/retryScheduled notification and the measured wait.
"""

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

codex, out_path = sys.argv[1], Path(sys.argv[2])
report = (sys.argv[3] if len(sys.argv) > 3 else "true") == "true"
retry_after = sys.argv[4] if len(sys.argv) > 4 else "2"
here = Path(__file__).resolve().parent
port = 18765

stub_log = open(out_path.with_suffix(".stub.log"), "w")
stub = subprocess.Popen([sys.executable, "-I", str(here / "ANGELO-retry-stub.py"), str(port), retry_after], stderr=stub_log)
time.sleep(0.5)

home = Path(tempfile.mkdtemp(prefix="retry-smoke-"))
codex_home = home / "codex-home"
codex_home.mkdir()
work = home / "work"
work.mkdir()
(codex_home / "config.toml").write_text(f"""
model = "stub-model"
model_provider = "stub"
report_stream_retries = {"true" if report else "false"}

[analytics]
enabled = false

[model_providers.stub]
name = "stub"
base_url = "http://127.0.0.1:{port}/v1"
wire_api = "responses"
env_key = "STUB_DUMMY_KEY"
""")
env = {
    "PATH": "/usr/bin:/bin",
    "HOME": str(home),
    "CODEX_HOME": str(codex_home),
    "STUB_DUMMY_KEY": "dummy-not-a-key",
    # Anything not bound for the local stub goes to a dead proxy and fails.
    "HTTPS_PROXY": "http://127.0.0.1:9",
    "HTTP_PROXY": "http://127.0.0.1:9",
    "ALL_PROXY": "http://127.0.0.1:9",
    "NO_PROXY": "127.0.0.1,localhost",
    "RUST_LOG": "warn",
}
proc = subprocess.Popen([codex, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                        stderr=open(out_path.with_suffix(".stderr.log"), "w"), env=env, cwd=work, text=True)
lines = []
cond = threading.Condition()


def reader():
    for line in proc.stdout:
        t = time.monotonic()
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        with cond:
            lines.append((t, msg))
            cond.notify_all()


threading.Thread(target=reader, daemon=True).start()
next_id = 0


def send(method, params=None, notify=False):
    global next_id
    msg = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        msg["params"] = params
    if not notify:
        next_id += 1
        msg["id"] = next_id
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()
    return msg.get("id")


def wait_for(pred, timeout=60):
    deadline = time.monotonic() + timeout
    with cond:
        while True:
            for t, m in lines:
                if pred(m):
                    return t, m
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError("timed out")
            cond.wait(left)


try:
    rid = send("initialize", {"clientInfo": {"name": "angelo-retry-smoke", "title": None, "version": "0"},
                              "capabilities": {"experimentalApi": True}})
    wait_for(lambda m: m.get("id") == rid)
    send("initialized", notify=True)
    rid = send("thread/start", {"cwd": str(work)})
    _, resp = wait_for(lambda m: m.get("id") == rid)
    if "error" in resp:
        raise SystemExit(f"thread/start failed: {resp}")
    thread_id = resp["result"]["thread"]["id"]
    rid = send("turn/start", {"threadId": thread_id, "input": [{"type": "text", "text": "hello", "text_elements": []}]})
    t_turn = time.monotonic()
    _, done = wait_for(lambda m: m.get("method") == "turn/completed", timeout=120)
    with open(out_path, "w") as out:
        for t, m in lines:
            out.write(json.dumps({"_t": round(t, 3), **m}) + "\n")
    retries = [(t, m) for t, m in lines if m.get("method") == "turn/retryScheduled"]
    errors = [(t, m) for t, m in lines if m.get("method") == "error"]
    print(f"report={report} retryScheduled={len(retries)} error-notifications={len(errors)} turn status={done['params']['turn']['status']}")
    for t, m in retries:
        print(json.dumps(m))
    stub_log.flush()
    print(open(out_path.with_suffix('.stub.log')).read())
    if retries:
        t_notice = retries[0][0]
        print(f"notice at +{t_notice - t_turn:.3f}s after turn/start; turn/completed at +{[t for t, m in lines if m is done][0] - t_turn:.3f}s")
finally:
    proc.terminate()
    stub.terminate()
