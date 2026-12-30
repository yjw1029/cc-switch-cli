#!/usr/bin/env python3
"""End-to-end test of Claude stack mode with the real binary.

    stack_e2e.py path/to/cc-switch

Everything runs in a temporary home with invented providers and two fake upstreams
on 127.0.0.1. Standard library only. The one daemon started here is stopped again.
"""

import concurrent.futures
import http.server
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

BINARY = str(Path(sys.argv[1]).resolve())
KEYS = {"alpha": "secret-alpha-1", "beta": "secret-beta-1"}
TIERS = {
    "HAIKU": "claude-haiku-5-5",
    "SONNET": "claude-sonnet-5-6",
    "OPUS": "claude-opus-5-6",
    "FABLE": "claude-fable-5-2",
}
GLM = "ccs-claude-beta--z-ai/glm-5.4[1m]"


class Upstream(http.server.ThreadingHTTPServer):
    """A provider that speaks the Anthropic format and records what it was asked."""

    daemon_threads = True

    def __init__(self, name):
        super().__init__(("127.0.0.1", 0), Handler)
        self.name, self.requests, self.hold = name, [], threading.Event()
        self.hold.set()
        threading.Thread(target=self.serve_forever, daemon=True).start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_port}"


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        key = self.headers.get("x-api-key") or ""
        bearer = (self.headers.get("authorization") or "").removeprefix("Bearer ")
        self.server.requests.append(
            {"path": self.path.split("?")[0], "model": body["model"], "keys": {key, bearer} - {""}})
        message = {"id": "msg", "type": "message", "role": "assistant", "model": body["model"],
                   "content": [], "stop_reason": None,
                   "usage": {"input_tokens": 1, "output_tokens": 1}}
        if not body.get("stream"):
            message.update(content=[{"type": "text", "text": self.server.name}],
                           stop_reason="end_turn")
            return self.reply("application/json", json.dumps(message).encode())
        events = [
            {"type": "message_start", "message": message},
            {"type": "content_block_start", "index": 0,
             "content_block": {"type": "text", "text": ""}},
            {"type": "content_block_delta", "index": 0,
             "delta": {"type": "text_delta", "text": self.server.name}},
            {"type": "content_block_stop", "index": 0},
            {"type": "message_delta", "delta": {"stop_reason": "end_turn"},
             "usage": {"output_tokens": 1}},
            {"type": "message_stop"},
        ]
        encoded = [f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in events]
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(sum(map(len, encoded))))
        self.end_headers()
        self.wfile.write(encoded[0])
        self.wfile.flush()
        self.server.hold.wait(30)
        self.wfile.write(b"".join(encoded[1:]))

    def reply(self, kind, data):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Machine:
    def __init__(self, home):
        self.home, self.config = home, home / ".cc-switch"
        self.settings = home / ".claude/settings.json"
        self.output = []
        self.env = {
            "HOME": str(home), "PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8",
            "TMPDIR": str(home / "tmp"), "CC_SWITCH_ENFORCE_TEST_SANDBOX": "1",
            "CC_SWITCH_CONFIG_DIR": str(self.config), "CLAUDE_CONFIG_DIR": str(home / ".claude"),
            "CODEX_HOME": str(home / ".codex"), "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_CACHE_HOME": str(home / ".cache"), "XDG_DATA_HOME": str(home / ".data"),
            "XDG_STATE_HOME": str(home / ".state"), "XDG_RUNTIME_DIR": str(home / ".run"),
        }
        for name in ("tmp", ".claude", ".run"):
            (home / name).mkdir(mode=0o700)

    def cli(self, *args, ok=True):
        started = time.monotonic()
        result = subprocess.run([BINARY, *args], env=self.env, cwd=self.home, timeout=60,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True)
        self.output.append(result.stdout + result.stderr)
        took = time.monotonic() - started
        assert (result.returncode == 0) == ok, (args, result.returncode, self.output[-1][-900:])
        return result.stdout, took

    def show(self):
        return json.loads(self.cli("proxy", "stack", "show", "--json")[0])

    def sql(self, statement, *values):
        with sqlite3.connect(self.config / "cc-switch.db", timeout=10) as db:
            rows = db.execute(statement, values).fetchall()
        db.close()
        return rows

    def add_provider(self, name, upstream, extra_env=None, meta=None):
        env = {"ANTHROPIC_BASE_URL": upstream.url, "ANTHROPIC_AUTH_TOKEN": KEYS[name],
               **(extra_env or {})}
        self.sql("INSERT INTO providers (id, app_type, name, settings_config, meta, is_current)"
                 " VALUES (?, 'claude', ?, ?, ?, ?)", name, name, json.dumps({"env": env}),
                 json.dumps({"apiFormat": "anthropic", **(meta or {})}), int(name == "alpha"))

    def choose(self, route="alpha", members=("alpha", "beta"), mode="proxy", bindings=None):
        """Write the state the way a sync does: only the choice, device facts stay."""
        path = self.config / "live-state.json"
        state = json.loads(path.read_text()) if path.exists() else {"version": 1, "apps": {}}
        stack = {"enabled": mode == "proxy", "members": list(members),
                 "keys": {name: name for name in ("alpha", "beta")}}
        if bindings:
            stack["role_bindings"] = bindings
        state["apps"].setdefault("claude", {}).update(mode=mode, proxy_route=route, stack=stack)
        path.write_text(json.dumps(state))


def ask(base, model, stream=False, path="/v1/messages"):
    body = {"model": model, "max_tokens": 16, "stream": stream,
            "messages": [{"role": "user", "content": "hi"}]}
    request = urllib.request.Request(
        base + path, json.dumps(body).encode(),
        {"content-type": "application/json", "anthropic-version": "2023-06-01",
         "authorization": "Bearer PROXY_MANAGED"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(request, timeout=30) as response:
            return response.status, response.read().decode()
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode()


def step(text):
    print("ok  ", text, flush=True)


def scenario(machine, alpha, beta):
    port = free_port()
    machine.cli("proxy", "stack", "apply", "--help")
    machine.cli("provider", "list")  # creates the database
    machine.add_provider("alpha", alpha, {
        f"ANTHROPIC_DEFAULT_{tier}_MODEL": model for tier, model in TIERS.items()})
    machine.add_provider("beta", beta, {"CLAUDE_CODE_AUTO_MODE_SERVER": "0"}, {"stackModels": [
        {"model": "z-ai/glm-5.4", "displayName": "GLM-5.4", "oneM": True},
        {"model": "deepseek/deepseek-v4.1-flash-1214", "displayName": "DeepSeek", "oneM": True}]})
    machine.cli("proxy", "config", "--listen-port", str(port))
    machine.settings.write_text(json.dumps(
        {"theme": "dark", "permissions": {"allow": ["Read"]}, "env": {"MINE": "1"}}))
    machine.choose()
    original = machine.settings.read_bytes()

    with socket.socket() as blocker:
        blocker.bind(("127.0.0.1", port))
        blocker.listen()
        machine.cli("proxy", "stack", "apply", ok=False)
        assert str(port) in machine.output[-1], machine.output[-1][-600:]
        assert machine.settings.read_bytes() == original
    step("a blocked port fails and leaves settings.json alone")

    _, took = machine.cli("proxy", "stack", "apply")
    base = f"http://127.0.0.1:{port}"
    settings = json.loads(machine.settings.read_text())
    env = settings["env"]
    assert settings["theme"] == "dark" and settings["permissions"] == {"allow": ["Read"]}
    assert env["MINE"] == "1" and env["ANTHROPIC_BASE_URL"] == base
    assert env["CLAUDE_CODE_AUTO_MODE_SERVER"] == "0"
    for tier, model in TIERS.items():
        assert env[f"ANTHROPIC_DEFAULT_{tier}_MODEL"] == f"ccs-claude-alpha--{model}", tier
    picker = json.dumps(settings["modelPicker"])
    for wanted in (GLM, "ccs-claude-beta--deepseek/deepseek-v4.1-flash-1214[1m]",
                   "ccs-claude-alpha--claude-opus-5-6"):
        assert wanted.lower() in picker.lower(), wanted
    step(f"apply writes the stacked settings and returns ({took:.1f}s)")

    shown = machine.show()
    assert (shown["mode"], shown["enabled"], shown["route"]) == ("proxy", True, "alpha")
    assert shown["base_url"] == base and shown["daemon_running"] and shown["live_matches"]
    assert {m["key"] for m in shown["members"]} == {"alpha", "beta"}
    step("show --json reports the state")

    before = machine.settings.read_bytes(), machine.settings.stat().st_mtime_ns
    _, took = machine.cli("proxy", "stack", "apply")
    assert before == (machine.settings.read_bytes(), machine.settings.stat().st_mtime_ns)
    step(f"a second apply writes nothing ({took:.1f}s)")

    def routed(model, server, upstream_model, key, **options):
        other = beta if server is alpha else alpha
        count = len(server.requests), len(other.requests)
        status, text = ask(base, model, **options)
        assert status == 200 and server.name in text, (model, status, text[:300])
        assert (len(server.requests), len(other.requests)) == (count[0] + 1, count[1]), model
        seen = server.requests[-1]
        assert seen["model"] == upstream_model and seen["keys"] == {key}, (model, seen)

    for stream in (False, True):
        routed(GLM, beta, "z-ai/glm-5.4", KEYS["beta"], stream=stream)
        routed("ccs-claude-alpha--claude-opus-5-6", alpha, "claude-opus-5-6", KEYS["alpha"],
               stream=stream)
        for tier, model in TIERS.items():  # what the local Auto Review check asks for
            routed(f"claude-{tier.lower()}-5", alpha, model, KEYS["alpha"], stream=stream)
    step("prefixed and plain ids reach the right provider, model and key")

    count = len(alpha.requests) + len(beta.requests)
    for model in ("ccs-claude-nobody--x", "ccs-claude-broken"):
        status, text = ask(base, model)
        assert status == 400 and json.loads(text)["type"] == "error", (status, text[:300])
    assert len(alpha.requests) + len(beta.requests) == count
    step("ids that cannot be resolved get a 400 and never fall back")

    # A sync while the daemon runs, with a response still streaming.
    beta.hold.clear()
    with concurrent.futures.ThreadPoolExecutor() as pool:
        pending = pool.submit(ask, base, GLM, True)
        deadline = time.monotonic() + 10
        while not beta.requests or beta.requests[-1]["model"] != "z-ai/glm-5.4" \
                or len(alpha.requests) + len(beta.requests) == count:
            assert time.monotonic() < deadline, "the held request never arrived"
            time.sleep(0.05)
        new_key = "secret-beta-2"
        row = json.loads(machine.sql("SELECT settings_config FROM providers WHERE id='beta'")[0][0])
        row["env"]["ANTHROPIC_AUTH_TOKEN"] = new_key
        machine.sql("UPDATE providers SET settings_config=? WHERE id='beta'", json.dumps(row))
        machine.choose(bindings={"haiku": {"providerId": "beta", "modelId": "z-ai/glm-5.4"}})
        machine.cli("proxy", "stack", "apply")
        beta.hold.set()
        status, text = pending.result(30)
    assert status == 200 and "message_stop" in text, (status, text[-300:])
    step("a request in flight survives an apply that changes the state")
    routed(GLM, beta, "z-ai/glm-5.4", new_key)
    haiku = json.loads(machine.settings.read_text())["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"]
    assert haiku.startswith("ccs-claude-beta--z-ai/glm-5.4"), haiku
    step("the running proxy uses a changed key, and tiers follow a manual choice")

    machine.choose(route="beta", members=("beta",))
    machine.cli("proxy", "stack", "apply")
    status, _ = ask(base, "ccs-claude-alpha--claude-opus-5-6")
    assert status == 400, status
    machine.choose()
    machine.cli("proxy", "stack", "apply")
    routed("ccs-claude-alpha--claude-opus-5-6", alpha, "claude-opus-5-6", KEYS["alpha"])
    step("removing and adding a member takes effect")

    machine.cli("daemon", "stop")
    deadline = time.monotonic() + 20
    while machine.show()["daemon_running"]:
        assert time.monotonic() < deadline
        time.sleep(0.2)
    machine.cli("proxy", "stack", "apply")
    routed(GLM, beta, "z-ai/glm-5.4", new_key)
    step("apply brings a stopped daemon back")

    machine.choose(mode="direct")
    machine.cli("proxy", "stack", "apply")
    text = machine.settings.read_text()
    env = json.loads(text)["env"]
    assert env["ANTHROPIC_BASE_URL"] == alpha.url and env["ANTHROPIC_AUTH_TOKEN"] == KEYS["alpha"]
    assert "ccs-claude-" not in text and "PROXY_MANAGED" not in text and env["MINE"] == "1"
    step("direct mode restores a working direct configuration")

    logs = "".join(p.read_text(errors="replace") for p in machine.home.rglob("*.log*")
                   if p.is_file())
    for secret in (*KEYS.values(), new_key):
        assert secret not in "".join(machine.output) and secret not in logs
    step("no key appears in output or logs")


def main():
    home = Path(tempfile.mkdtemp(prefix="cce.", dir="/private/tmp" if sys.platform == "darwin" else "/tmp"))
    machine = Machine(home)
    passed = False
    try:
        scenario(machine, Upstream("alpha"), Upstream("beta"))
        passed = True
    finally:
        subprocess.run([BINARY, "daemon", "stop"], env=machine.env, cwd=home, timeout=30,
                       stdin=subprocess.DEVNULL, capture_output=True)
        if passed:
            time.sleep(1)
            shutil.rmtree(home, ignore_errors=True)
        else:
            print("kept for inspection:", home, file=sys.stderr)
    print("PASS")


if __name__ == "__main__":
    main()
