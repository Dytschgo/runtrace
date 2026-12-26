"""Black-box agent recovery against an isolated hub. No real configuration or history."""
import datetime
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time


PROMPT = 'RedactionProbe PASSWORD=super-secret {"password":"first word, hidden-tail"} apiKey=short-key'


def check_redaction(rows):
    prompts = [r["data"]["content_redacted"] for r in rows if r["kind"] == "prompt"]
    assert prompts == ["RedactionProbe [REDACTED:secret_assignment] {[REDACTED:secret_assignment]} [REDACTED:secret_assignment]"]
    stored = json.dumps(rows)
    assert all(value not in stored for value in ("super-secret", "hidden-tail", "short-key"))


def check(root, hub, agent):
    if os.name == "nt":
        # The shell decides whether to allocate a console before Rust main runs.
        image = agent.read_bytes()
        pe = struct.unpack_from("<I", image, 0x3C)[0]
        assert image[pe:pe+4] == b"PE\0\0"
        assert struct.unpack_from("<H", image, pe+24+68)[0] == 2, "expected Windows GUI subsystem"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    url = f"http://127.0.0.1:{port}"
    tokens = {name: secrets.token_hex(32) for name in ("local", "laptop")}
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("RUNTRACE_", "T3UI_")) and not k.lower().endswith("_proxy")}
    config = root / "hub.toml"
    env.update(HOME=str(root), USERPROFILE=str(root), RUNTRACE_CONFIG=str(config),
               RUNTRACE_NO_UPDATE_CHECK="1", RUNTRACE_TEST_FIXTURES="1", TMPDIR=str(root))
    config.write_text(f'''
[server]
host = "127.0.0.1"
port = {port}
allowed_hosts = ["localhost:{port}"]
[dashboard]
assets_path = ""
[storage]
duckdb_path = "{root.as_posix()}/test.duckdb"
archive_path = "{root.as_posix()}/archive"
hot_retention_days = 30
content_retention_days = 90
zstd_level = 3
memory_limit_mb = 512
[capture]
default_policy = "redacted_only"
store_stream_chunks = false
[source]
instance_id = "sentinel"
display_name = "Test"
sqlite_path = "{root.as_posix()}/absent.sqlite"
poll_seconds = 60
collect_on_serve = false
[update]
check = false
[quota]
checks = false
''' + ''.join(f'[[sync.agents]]\nname="{k}"\ntoken="{v}"\n' for k, v in tokens.items()),
                      encoding="utf-8")
    date = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    source = Path(subprocess.check_output([sys.executable, Path(__file__).resolve().with_name("memory_fixture.py"),
                                           "--output-dir", root / "synthetic",
                                           "--rows", "1100", "--bytes-per-row", "16",
                                           "--occurred-at", date], env=env, text=True).strip())
    assert root in source.parents

    def message(mid):
        with sqlite3.connect(source) as db:
            body = dict(id=mid, threadId="t", runId="r", role="user", createdBy="user",
                        text=PROMPT, createdAt=date, updatedAt=date, streaming=False)
            db.execute("INSERT INTO orchestration_v2_projection_messages VALUES(?,?,?,?,?,?)",
                       (json.dumps(body), date, mid, "t", "r", date))
        db.close()

    def send(name="local", mode="--once", success=True):
        path = root / (name + ".toml")
        path.write_text(f'name="{name}"\ndisplay_name="{name}"\nurl="{url}"\n'
                        f'token="{tokens[name]}"\nsqlite_path="{source.as_posix()}"\nnative=false\n', encoding="utf-8")
        result = subprocess.run([agent, mode, path], cwd=root, env=env, timeout=90, capture_output=True)
        assert (result.returncode == 0) == success, (name, mode, result.returncode)

    def request(path, body=None, token=""):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            conn.request("POST" if body else "GET", path, body,
                         {"Authorization": "Bearer " + token} if token else {})
            response = conn.getresponse()
            payload = response.read()
            return response.status, json.loads(payload) if payload else {}
        finally:
            conn.close()

    message("first")
    send(success=False)
    # Different policies get separate caches. No excluded project can
    # generate a pending batch, even when the hub cannot be reached.
    original = (root / "local.toml").read_text(encoding="utf-8")
    for stem, option, expected in [("excluded", 'exclude_projects=["p"]', 0),
                                   ("metadata", 'policy="metadata_only"', 1)]:
        path = root / (stem + ".toml")
        path.write_text(original + option + "\n", encoding="utf-8")
        attempt = subprocess.run([agent, "--once", path], cwd=root, env=env,
                                 timeout=60, capture_output=True)
        assert attempt.returncode == expected
        policy_cache = sqlite3.connect(path.with_suffix(".cache.sqlite"))
        queued = policy_cache.execute("SELECT body FROM pending").fetchone()
        policy_cache.close()
        if stem == "excluded":
            assert queued is None
        else:
            prompts = [r for r in json.loads(queued[0])["rows"] if r["kind"] == "prompt"]
            assert len(prompts) == 1 and not prompts[0]["data"].get("content_redacted")

    cache = sqlite3.connect(root / "local.cache.sqlite")
    page = cache.execute("SELECT body FROM pending").fetchone()[0].encode()
    check_redaction(json.loads(page)["rows"])
    # A proxy returning HTTP 200 with an unrelated receipt must not advance the cache.
    class WrongReceipt(BaseHTTPRequestHandler):
        def do_POST(self):
            self.server.received = self.rfile.read(int(self.headers["Content-Length"]))
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"receipt":"wrong"}')

        def log_message(self, *args):
            pass

    server = daemon = None
    try:
        with HTTPServer(("127.0.0.1", port), WrongReceipt) as proxy:
            proxy.timeout = 10
            daemon = subprocess.Popen([agent, "--run", root / "local.toml"], env=env, cwd=root)
            proxy.handle_request()
            assert proxy.received == page
        assert cache.execute("SELECT body FROM pending").fetchone()[0].encode() == page
        message("offline")
        source_hash = hashlib.sha256(source.read_bytes()).digest()
        server = subprocess.Popen([hub, "serve"], env=env, cwd=root, stdout=subprocess.DEVNULL)
        for _ in range(200):
            assert server.poll() is None
            try:
                if request("/health/ready")[0] == 200:
                    break
            except OSError:
                time.sleep(.1)
        push = "/sync/v1/push"
        assert request(push, b"{}", "bad")[0] == 401
        assert request(push, page, tokens["laptop"])[0] == 400
        assert request(push, b"{}", tokens["local"])[0] == 400
        status, ack = request(push, page, tokens["local"])
        assert status == 200 and ack["receipt"] == hashlib.sha256(page).hexdigest(), status
        assert ack["changed"] == 1000
        # Discard the acknowledgment, as if a successful response was lost.
        assert request(push, page, tokens["local"])[1]["changed"] == 0
        # The same process should retry after five seconds without any manual restart.
        for _ in range(200):
            assert daemon.poll() is None
            if (root / "local.status").read_text().split("\n")[0].endswith("synced"):
                break
            time.sleep(.1)
        else:
            raise AssertionError("No automatic catch-up")
        send(success=False)  # A second process must not race this one.
        daemon.terminate()
        daemon.wait(timeout=15)
        assert cache.execute("SELECT count(*) FROM pending").fetchone()[0] == 0
        send(mode="--repair")
        send("laptop")
        status, result = request("/api/v1/usage/machines")
        assert status == 200, status
        machines = {row["identity"]: row for row in result["data"]}
        assert set(machines) == set(tokens), machines.keys()
        for row in machines.values():
            assert row["observed_prompts"] == 2 and row["observed_tool_calls"] == 1100
        assert hashlib.sha256(source.read_bytes()).digest() == source_hash
        check_device(root, hub, agent, env, port, request)
        server.terminate()
        server.wait(timeout=15)
        send()  # Warm scan makes no network requests.
        print("PASS exclusions, metadata only, offline, wrong receipt, automatic reconnect, process lock, redaction, credential isolation, replay, catch-up, repair, two machines, warm scan, connect, native history, MCP, new code, dashboard changes, removal")
    finally:
        if daemon is not None and daemon.poll() is None:
            daemon.kill()
            daemon.wait()
        cache.close()
        if server is not None and server.poll() is None:
            server.kill()
            server.wait()


def check_device(root, hub, agent, env, port, request):
    """A computer without T3 Code, from `runtrace device add` to `runtrace-agent disconnect`."""
    home, app = root / "device", root / "device" / "agent"
    session = home / ".claude/projects/p/01840000-0000-7000-8000-00000000000a.jsonl"
    session.parent.mkdir(parents=True)
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    common = dict(sessionId=session.stem, cwd=str(home / "project"), timestamp=now, version="2")
    session.write_text("".join(json.dumps(common | line, separators=(",", ":")) + "\n" for line in [
        dict(type="user", uuid="u1", message=dict(role="user", content=PROMPT)),
        dict(type="assistant", uuid="a1", parentUuid="u1", requestId="r1", message=dict(
            id="m1", role="assistant", model="claude-opus-5-6", stop_reason="end_turn",
            content=[dict(type="text", text="Done")], usage=dict(input_tokens=5, output_tokens=7))),
    ]), encoding="utf-8")
    device = {k: v for k, v in env.items() if k != "RUNTRACE_TEST_FIXTURES" and not k.startswith("XDG_")}
    device.update(HOME=str(home), USERPROFILE=str(home), RUNTRACE_USER_HOME=str(home), RUNTRACE_AGENT_HOME=str(app))
    codex_cfg = home / ".codex" / "config.toml"
    codex_cfg.parent.mkdir(parents=True)
    codex_cfg.write_text('# keep comment\nmodel = "gpt-5"\n', encoding="utf-8")
    if os.name == "nt":
        device["RUNTRACE_AGENT_NO_START"] = "1"
    else:
        # Stands in for the login service: it runs the installed program once.
        tools = root / "tools"
        tools.mkdir()
        for name in ("systemctl", "launchctl"):
            (tools / name).write_text('#!/bin/sh\ncase "$*" in *restart*|*bootstrap*) '
                                      '"$RUNTRACE_AGENT_HOME/runtrace-agent" --once "$RUNTRACE_AGENT_HOME/agent.toml";; esac\n')
            (tools / name).chmod(0o700)
        device["PATH"] = f"{tools}{os.pathsep}{device['PATH']}"

    def run(program, *args, env, ok=True, **kw):
        result = subprocess.run([program, *args], cwd=root, env=env, timeout=120, text=True, capture_output=True, **kw)
        assert (result.returncode == 0) == ok, (args[0], result.returncode, result.stderr)
        return result.stdout + result.stderr

    def code(*args):
        text = run(hub, "device", "add", "mac", *args, env=env)
        token, rest = next(w for w in text.split() if w.startswith("rtc1-")).split("-")[1:]
        assert bytes.fromhex(rest).decode() == f"mac\nhttps://localhost:{port}"
        return token, f"rtc1-{token}-" + f"mac\nhttp://127.0.0.1:{port}".encode().hex()

    push = "/sync/v1/push"
    assert run(agent, "status", env=device, ok=False).count("not connected") == 1
    token, connection = code()  # The running hub accepts it without a restart.
    assert request("/health/ready")[1]["sync"]["agents"]["mac"]["last_contact_at"] is None
    run(agent, "connect", f"rtc1-{'0' * 64}-" + connection.split("-")[2], env=device, ok=False)
    assert not app.exists(), "a refused code must install nothing"
    text = run(agent, "connect", connection, env=device)
    assert "Connected to" in text and token not in text
    installed = app / ("runtrace-agent.exe" if os.name == "nt" else "runtrace-agent")
    settings = app / "agent.toml"
    if os.name == "nt":
        settings.write_text(settings.read_text() + f"history_home = '{home}'\n")
        run(agent, "--once", settings, env=device)
    else:
        assert settings.stat().st_mode & 0o077 == 0 and "claude" in text
    machines = {row["identity"]: row for row in request("/api/v1/usage/machines")[1]["data"]}
    assert machines["mac"]["observed_prompts"] == 1, machines["mac"]
    status, found = request("/api/v1/search?instance=mac&q=RedactionProbe&include_content=true")
    assert status == 200
    check_redaction(found["data"])
    assert "synced" in (app / "agent.status").read_text()
    # MCP permission is off by default, so connect must not register any agent config.
    claude_cfg = home / ".claude.json"
    assert not claude_cfg.exists()
    assert "runtrace" not in codex_cfg.read_text(encoding="utf-8")
    # Startup and discovery work locally even when MCP is refused; tools/call explains how to allow it.
    init_req = json.dumps(dict(jsonrpc="2.0", id=1, method="initialize", params={})) + "\n"
    list_req = json.dumps(dict(jsonrpc="2.0", id=2, method="tools/list")) + "\n"
    call = json.dumps(dict(jsonrpc="2.0", id=3, method="tools/call",
                           params=dict(name="usage_by_machine", arguments={}))) + "\n"
    refused = [json.loads(line) for line in run(installed, "mcp", env=device, input=init_req + list_req + call).splitlines()]
    assert len(refused) == 3
    assert refused[0]["result"]["protocolVersion"] == "2024-11-05"
    assert len(refused[1]["result"]["tools"]) == 27
    assert refused[2]["result"]["isError"] is True
    assert "allow-mcp mac" in refused[2]["result"]["content"][0]["text"]
    # Registration preview writes nothing; apply registers installed agents and skips absent ones.
    preview = run(installed, "mcp", "install", "--dry-run", env=device)
    assert "Not installed (skipped):" in preview and not claude_cfg.exists()
    install_out = run(installed, "mcp", "install", env=device)
    assert "allow-mcp mac" in install_out
    assert claude_cfg.exists() and not (home / ".grok").exists() and not (home / ".config" / "muse").exists()
    claude_entry = json.loads(claude_cfg.read_text(encoding="utf-8"))["mcpServers"]["runtrace"]
    assert Path(claude_entry["command"]).resolve() == installed.resolve() and claude_entry["args"] == ["mcp"]
    codex_text = codex_cfg.read_text(encoding="utf-8")
    assert "# keep comment" in codex_text and 'model = "gpt-5"' in codex_text and "mcp_servers.runtrace" in codex_text
    assert "already registered" in run(installed, "mcp", "install", env=device)
    run(hub, "device", "allow-mcp", "mac", env=env)
    status_out = run(installed, "status", env=device)
    assert "MCP registered in: claude, codex" in status_out
    # Launch MCP using the exact command and arguments written into Claude's config.
    session_out = [
        json.loads(line)
        for line in run(claude_entry["command"], *claude_entry["args"], env=device, input=init_req + list_req + call).splitlines()
    ]
    assert len(session_out) == 3 and len(session_out[1]["result"]["tools"]) == 27
    assert session_out[2]["result"]["isError"] is False
    assert "mac" in session_out[2]["result"]["content"][0]["text"]
    assert "last contact" in run(hub, "device", "list", env=env)
    renewed, connection = code("--renew")
    assert request(push, None, token)[0] == 401 and request(push, None, renewed)[0] == 200
    run(agent, "connect", connection, env=device)
    # An update keeps the path that MCP registrations hold, also while such a session has the program open.
    session_open = subprocess.Popen([installed, "mcp"], env=device, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        run(agent, "connect", env=device)
        assert installed.read_bytes() == Path(agent).read_bytes() and session_open.poll() is None
        assert "mac" in run(installed, "mcp", env=device, input=call)
        assert "result" in json.loads(session_open.communicate(call, timeout=60)[0])
    finally:
        session_open.kill()
        session_open.wait()
    run(agent, "connect", env=device)
    assert not list(app.glob("agent-*.exe")), "replaced copies are removed once nothing uses them"
    if os.name != "nt":
        assert "Up to date" in run(installed, "status", env=device)
        # Files an older version left readable are made private when the agent starts.
        for name in ("agent.cache.sqlite", "agent.lock"):
            (app / name).chmod(0o644)
        run(agent, "connect", env=device)
        for name in ("agent.cache.sqlite", "agent.lock"):
            assert (app / name).stat().st_mode & 0o077 == 0, f"{name} can be read by others"
    # The dashboard does the same, but only when it is open on the hub itself.
    def ask(**extra):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
        try:
            conn.request("POST", "/api/v1/devices", json.dumps(dict(action="renew", name="mac")), extra)
            response = conn.getresponse()
            return response.status, json.loads(response.read())
        finally:
            conn.close()
    assert ask()[0] == 403
    assert ask(**{"x-runtrace-action": "device", "x-forwarded-for": "100.64.0.9"})[0] == 403
    status, made = ask(**{"x-runtrace-action": "device"})
    assert status == 200 and made["code"] in made["unix"] and made["code"] in made["windows"]
    assert request(push, None, renewed)[0] == 401 and request(push, None, made["code"].split("-")[1])[0] == 200
    run(hub, "device", "remove", "mac", env=env)
    assert "does not accept" in run(installed, "status", env=device)
    run(agent, "disconnect", env=device)
    assert "runtrace" not in claude_cfg.read_text(encoding="utf-8") and "runtrace" not in codex_cfg.read_text(encoding="utf-8")
    assert not app.exists() and session.exists()
    # An unreachable hub still completes initialize/tools/list locally and returns a clear error on tools/call.
    with socket.socket() as closed_sock:
        closed_sock.bind(("127.0.0.1", 0))
        closed_port = closed_sock.getsockname()[1]
    offline_app = root / "offline-agent"
    offline_app.mkdir()
    (offline_app / "agent.toml").write_text(
        f'name="offline"\ndisplay_name="offline"\nurl="http://127.0.0.1:{closed_port}"\ntoken="{"a" * 64}"\n',
        encoding="utf-8",
    )
    offline_env = dict(device, RUNTRACE_AGENT_HOME=str(offline_app))
    offline_replies = [
        json.loads(line)
        for line in run(agent, "mcp", env=offline_env, input=init_req + list_req + call).splitlines()
    ]
    assert len(offline_replies) == 3
    assert offline_replies[0]["result"]["protocolVersion"] == "2024-11-05"
    assert len(offline_replies[1]["result"]["tools"]) == 27
    assert offline_replies[2]["result"]["isError"] is True
    assert "Could not reach the Runtrace hub" in offline_replies[2]["result"]["content"][0]["text"]


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="runtrace-agent-") as directory:
        check(Path(directory).resolve(), *(Path(p).resolve() for p in sys.argv[1:]))
