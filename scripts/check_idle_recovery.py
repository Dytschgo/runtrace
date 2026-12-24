"""Exercise the release binary's HTTP wake failure and recovery on disposable storage."""
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def check(exe, root):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    config = root / "config.toml"
    db = root / "test.duckdb"
    config.write_text(f'''
[server]
host = "127.0.0.1"
port = {port}
idle_release_minutes = 1
[dashboard]
assets_path = ""
[storage]
duckdb_path = "{db.as_posix()}"
archive_path = "{root.as_posix()}/archive"
hot_retention_days = 30
content_retention_days = 90
zstd_level = 3
memory_limit_mb = 512
[capture]
default_policy = "redacted_only"
store_stream_chunks = false
[source]
instance_id = "local"
display_name = "Test"
sqlite_path = "{root.as_posix()}/absent.sqlite"
poll_seconds = 60
collect_on_serve = false
''', encoding="utf-8")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("RUNTRACE_", "T3UI_"))}
    env.update(HOME=str(root), RUNTRACE_CONFIG=str(config), RUNTRACE_NO_UPDATE_CHECK="1",
               RUNTRACE_TEST_FIXTURES="1")
    server = subprocess.Popen([exe, "serve"], env=env, cwd=root, stdout=subprocess.DEVNULL)

    def get(path, accept="application/json"):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            conn.request("GET", path, headers={"Accept": accept})
            response = conn.getresponse()
            return response.status, response.read()
        finally:
            conn.close()

    try:
        deadline = time.monotonic() + 100
        while time.monotonic() < deadline:
            if server.poll() is not None:
                raise RuntimeError("Test process exited during startup")
            time.sleep(1)
            try:
                status, body = get("/health/ready")
            except ConnectionRefusedError:
                continue
            report = json.loads(body)
            assert status == 200 and report["ready"] and report["pid"] == server.pid
            if report["memory_mode"] == "idle" and report["duckdb_memory_limit_mb"] is None:
                break
        else:
            raise TimeoutError("Service did not park")
        saved = db.rename(root / "saved.duckdb")
        try:
            status, page = get("/", "text/html")
            assert status == 503 and b"Retry" in page
            status, body = get("/api/v1/overview")
            assert status == 503 and json.loads(body)["error"]["code"] == "database_unavailable"
            status, body = get("/health/ready")
            failure = json.loads(body)
            assert status == 503 and not failure["ready"] and failure["database_wake_failed_at"]
            assert get("/health/live")[0] == 200 and not db.exists()
            local = subprocess.check_output([exe, "status", "--json"], env=env, cwd=root)
            # Without the file, canonical storage identity cannot be proved.
            assert json.loads(local)["state"] == "port_in_use"
        finally:
            saved.rename(db)
        assert get("/health/ready")[0] == 503
        local = json.loads(subprocess.check_output([exe, "status", "--json"], env=env, cwd=root))
        assert local["state"] == "running" and local["pid"] == server.pid and not local["ready"]
        assert get("/api/v1/overview")[0] == 200
        status, body = get("/health/ready")
        report = json.loads(body)
        assert status == 200 and report["ready"] and report["pid"] == server.pid
        assert report["database_wake_failed_at"] is None
        print("Passed idle, degraded readiness, HTML retry, liveness, CLI identity and recovery")
    finally:
        server.terminate()
        try:
            server.wait(timeout=15)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="runtrace-wake-") as temp:
        check(Path(sys.argv[1]).resolve(strict=True), Path(temp).resolve())
