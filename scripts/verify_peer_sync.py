"""Negative controls against a real Runtrace process. No external sources or real credentials."""

import hashlib
import http.server
import json
import os
import pathlib
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

if len(sys.argv) != 2:
    raise SystemExit("Usage: python scripts/verify_peer_sync.py PATH_TO_RUNTRACE")
binary = pathlib.Path(sys.argv[1]).resolve()
peers = [
    "empty",
    "no-done",
    "stuck",
    "bad-count",
    "missing-count",
    "wrong-protocol",
    "bad-data",
    "extra",
    "flap",
    "moving",
]
seen = {p: 0 for p in peers}


class Mock(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        p = self.path.split("/")[1]
        route = self.path.split("?")[0].split("/")[-1]
        page = dict(protocol=1, records=[], next="", done=True)
        if route == "hello":
            seen[p] += 1
            reply = dict(protocol=1, instance_id="local", machine_id=p, version="test")
        elif route == "records":
            reply = page
            if p == "no-done":
                del reply["done"]
            if p == "stuck":
                if getattr(self.server, "stuck", False):
                    self.server.repeated = True
                    return self.send_error(503)
                self.server.stuck = True
                reply["done"] = False
            if p in ["bad-data", "extra"]:
                stamp = "2026-12-05T01:02:00.000Z"
                reply["records"] = [
                    dict(
                        kind="thread",
                        source_id="t1",
                        thread_id="t1",
                        run_id="",
                        project_id="p",
                        source_updated_at=stamp,
                        occurred_at=stamp,
                        capture_quality="complete",
                        capture_source="t3_sqlite_v2",
                        source_version="test",
                        captured_at=stamp,
                        data=None if p == "bad-data" else {"title": "One"},
                    )
                ]
                reply["next"] = (
                    stamp + "|" + hashlib.sha256(b"local\0thread\0t1").hexdigest()
                )
            if p == "moving":
                # A late commit between a terminal page and its summary.
                count = getattr(self.server, "moving_pages", 0) + 1
                self.server.moving_pages = count
                for i in range(1, min(count, 2) + 1):
                    stamp = f"2026-12-05T01:02:0{i}.000Z"
                    reply["records"].append(
                        dict(
                            kind="thread",
                            source_id=f"t{i}",
                            thread_id=f"t{i}",
                            project_id="p",
                            occurred_at=stamp,
                            source_updated_at=stamp,
                            captured_at=stamp,
                            capture_source="t3_sqlite_v2",
                            capture_quality="complete",
                            source_version="test",
                            data={"title": str(i)},
                        )
                    )
                    reply["next"] = (
                        stamp
                        + "|"
                        + hashlib.sha256(f"local\0thread\0t{i}".encode()).hexdigest()
                    )
        else:
            reply = dict(protocol=1, counts={})
            if p == "moving":
                reply["counts"] = {"thread": 2}
            if p == "bad-count":
                reply["counts"] = {"thread": -1}
            if p == "missing-count":
                del reply["counts"]
            if p == "wrong-protocol":
                reply["protocol"] = 3
            if p == "flap" and seen[p] > 1:
                reply["counts"] = {"thread": 1}
        b = json.dumps(reply).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)


with (
    tempfile.TemporaryDirectory() as temp,
    http.server.ThreadingHTTPServer(("127.0.0.1", 0), Mock) as server,
):
    threading.Thread(target=server.serve_forever, daemon=True).start()
    d = pathlib.Path(temp).resolve()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    (d / "data").mkdir()
    cfg = d / "config.toml"
    cfg.write_text(
        f'''[server]
host = "127.0.0.1"
port = {port}
[dashboard]
timezone = "UTC"
[storage]
duckdb_path = "{d.as_posix()}/data/test.duckdb"
archive_path = "{d.as_posix()}/data/archive"
hot_retention_days = 30
content_retention_days = 90
zstd_level = 3
memory_limit_mb = 512
[capture]
default_policy = "redacted_only"
store_stream_chunks = false
[source]
instance_id = "testhub"
display_name = "Test"
sqlite_path = "{d.as_posix()}/absent"
poll_seconds = 5
collect_on_serve = false
[update]
check = false
[quota]
checks = false
'''
        + "".join(
            f'[[sync.peers]]\nname="{p}"\nurl="http://127.0.0.1:{server.server_port}/{p}"\ntoken="{secrets.token_hex(32)}"\n'
            for p in peers
        )
    )
    # Never inherit a database or source override from the invoking shell.
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith("RUNTRACE_")}
    env["RUNTRACE_HOME"] = str(d)
    proc = subprocess.Popen(
        env=env,
        args=[str(binary), "--config", str(cfg), "serve"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        cwd=d,
    )
    try:
        first = None
        for _ in range(160):
            if proc.poll() is not None:
                raise RuntimeError(proc.stdout.read().decode()[-500:])
            time.sleep(0.15)
            try:
                with urllib.request.urlopen(
                    f"http://127.0.0.1:{port}/health/ready", timeout=2
                ) as r:
                    status = json.load(r)["sync"]["peers"]
            except OSError:
                continue
            if len(status) != len(peers) or any(
                v["state"] == "pulling" for v in status.values()
            ):
                continue
            if first is None:
                assert status["moving"]["state"] == "synced", status["moving"]["state"]
                assert status["moving"]["pages"] == 2
                assert status["moving"]["full_pass"] is False, (
                    "A concurrent write triggered a full replay"
                )
            if first is None and status["flap"]["state"] == "synced":
                first = status["flap"]["last_synced_at"]
            if seen["flap"] >= 2 and status["flap"]["state"] == "incomplete":
                break
        else:
            raise RuntimeError("fault checks timed out")
        assert first
        result = {k: v["state"] for k, v in status.items()}
        result["kept_last_good"] = first == status["flap"]["last_synced_at"]
        result["stuck_retried"] = getattr(server, "repeated", False)
        print(json.dumps(result, sort_keys=True), flush=True)
        assert (
            result["empty"] == "synced"
            and result["extra"] == "incomplete"
            and result["kept_last_good"]
            and not result["stuck_retried"]
        )
        for k in peers[1:7]:
            assert result[k] == "unreachable", (k, result)
    finally:
        proc.terminate()
        proc.wait(timeout=20)
        server.shutdown()
