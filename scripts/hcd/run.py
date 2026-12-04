"""Measure Runtrace HTTP and MCP latency together against a copied synthetic store."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import ctypes
import datetime as dt
import hashlib
import http.client
import json
from pathlib import Path
import os
from queue import Empty, Queue
import shutil
import subprocess
import threading
import time
from urllib.parse import urlencode

from common import (RUN_PORTS, SOURCE, config, executable, inside, iso, isolated_env, read_json, scratch, stage,
                    store_path, utcnow, write_json)
from generate import DATABASE, connect
import live_source
from workload import BUDGET_ESTIMATE, BUDGET_PROVIDER, DASHBOARD, USAGE_AGGREGATES, plan


ANCHORS = {"M2": 2000.0, "M3": 3000.0}
CLIENT_TIMEOUT = 60
HTTP_WORKERS = 4


def host_times():
    idle, kernel, user = (ctypes.c_ulonglong() for _ in range(3))
    if ctypes.windll.kernel32.GetSystemTimes(ctypes.byref(idle), ctypes.byref(kernel),
                                            ctypes.byref(user)):
        return idle.value, kernel.value + user.value
    return None


def get_http(port, route, timeout):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        connection.request("GET", route, headers={"Accept": "application/json"})
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def health(port, pid):
    status, body = get_http(port, "/health/ready", 2)
    if status != 200:
        raise OSError(f"Readiness returned HTTP {status}")
    report = json.loads(body)
    if report.get("pid") != pid:
        raise RuntimeError("The benchmark port does not belong to the started Runtrace process")
    return report


def observe(port, pid):
    sample = {"observed_at": iso(utcnow())}
    try:
        ready = health(port, pid)
        sample.update(ready=ready["ready"], collector=ready["collector"],
                      quota_sampler=ready["quota_sampler"], poll_seconds=ready["poll_seconds"])
    except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
        sample["error"] = str(error)
    return sample


def until_ready(server, port, deadline):
    sample = {}
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise RuntimeError(f"Runtrace exited during startup (code {server.returncode})")
        sample = observe(port, server.pid)
        if sample.get("ready") and sample["collector"]["state"] == "synced":
            return sample
        time.sleep(.5)
    raise TimeoutError(f"No healthy initial collector cycle before startup deadline. Last readiness: {sample}")


def process(exe, path, env, log, *command, pipes=False):
    return subprocess.Popen([str(exe), "--config", str(path), *command], env=env, cwd=path.parent,
                            stdin=subprocess.PIPE if pipes else subprocess.DEVNULL,
                            stdout=subprocess.PIPE if pipes else log, stderr=log,
                            creationflags=subprocess.CREATE_NO_WINDOW)


def stop_process(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


class Mcp:
    def __init__(self, exe, path, env, log):
        self.launch = (exe, path, env, log)
        self.child = None
        self.sequence = 0

    def open(self, deadline):
        if self.child is not None:
            return
        self.lines = Queue()
        self.child = process(*self.launch, "mcp", "serve", pipes=True)
        self.reader = threading.Thread(target=self.read, args=(self.child.stdout, self.lines))
        self.reader.start()
        reply, _ = self.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                             "clientInfo": {"name": "runtrace-hcd", "version": "1"}}, deadline)
        if "result" not in reply:
            raise ValueError("MCP initialize failed")
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    @staticmethod
    def read(stream, lines):
        try:
            for line in stream:
                lines.put(line)
        finally:
            lines.put(None)

    def send(self, value):
        self.child.stdin.write((json.dumps(value) + "\n").encode())
        self.child.stdin.flush()

    def rpc(self, method, params, deadline):
        self.sequence += 1
        self.send({"jsonrpc": "2.0", "id": self.sequence, "method": method, "params": params})
        try:
            line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
        except Empty as error:
            raise TimeoutError("MCP response timed out") from error
        if line is None:
            raise EOFError("MCP stream closed")
        value = json.loads(line)
        if value.get("id") != self.sequence:
            raise ValueError("MCP response id did not match the request")
        return value, len(line)

    def tools(self, deadline):
        self.open(deadline)
        definitions = []
        cursor = None
        while True:
            result, _ = self.rpc("tools/list", {"cursor": cursor} if cursor else {}, deadline)
            page = result["result"]
            definitions.extend(page["tools"])
            next_cursor = page.get("nextCursor")
            if not next_cursor:
                break
            if next_cursor == cursor or time.monotonic() >= deadline:
                raise ValueError("MCP tools/list pagination did not finish")
            cursor = next_cursor
        if not definitions or len({tool["name"] for tool in definitions}) != len(definitions):
            raise ValueError("MCP tools/list returned no tools or repeated tool names")
        return sorted(definitions, key=lambda tool: tool["name"])

    def close(self):
        if self.child is None:
            return
        stop_process(self.child)
        self.reader.join()
        self.child.stdout.close()
        self.child.stdin.close()
        self.child = None


def copy_fixture(root, source, directory):
    db_path = directory / DATABASE
    archive = source / "archive"
    with connect(inside(root, source / DATABASE), read_only=True) as db:
        files = db.execute("SELECT path FROM cold_segments").fetchall()
    shutil.copy2(source / DATABASE, db_path)
    for name, in files:
        path = inside(archive, name)
        target = inside(directory, directory / "archive" / path.relative_to(archive))
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, target)
    with connect(db_path) as db:
        db.execute("UPDATE cold_segments SET path=? || substr(path, ?) WHERE starts_with(path, ?)",
                   [(directory / "archive").as_posix() + "/", len(archive.as_posix()) + 2,
                    archive.as_posix() + "/"])
        count = db.execute("SELECT count(*) FROM cold_segments WHERE NOT starts_with(path, ?)",
                           [(directory / "archive").as_posix() + "/"]).fetchone()[0]
        if count:
            raise RuntimeError("The run copy still refers to archive files outside itself")
        # Satisfy the ordinary one-hour cache so quota sampling reads neutral
        # sleep history throughout this trial instead of the host event log.
        power = {"state": "ready", "checked_epoch_ms": int(utcnow().timestamp() * 1000), "intervals": []}
        db.execute("INSERT INTO settings VALUES ('quota:power', ?) ON CONFLICT (key) DO UPDATE SET value=excluded.value",
                   [json.dumps(power)])
        db.execute("CHECKPOINT")


def outcome(item, status, elapsed=None, detail=None, size=0, began=None):
    ok = status == "ok"
    return dict(item, status=status, detail=detail, started_at=began, elapsed_ms=elapsed, bytes=size,
                effective_ms=elapsed if ok else max(ANCHORS[item["metric"]], elapsed or 0))


def measure(item, server, port, mcp, deadline, startup_error):
    if startup_error:
        return outcome(item, "startup_failure", detail=startup_error)
    if server.poll() is not None:
        return outcome(item, "server_exit", detail=server.returncode)
    start = time.monotonic()
    if start >= deadline:
        return outcome(item, "run_deadline")
    end = min(deadline, start + CLIENT_TIMEOUT)
    began = iso(utcnow())
    timer = time.perf_counter()
    size = 0
    try:
        if item["metric"] == "M2":
            params = {key: str(value).lower() if isinstance(value, bool) else value
                      for key, value in item["arguments"].items()}
            route = f"/api/v1/{item['operation']}?{urlencode(params)}"
            code, raw = get_http(port, route, end - start)
            size = len(raw)
            status, detail = ("ok", 200) if code == 200 else ("http_error", code)
        else:
            mcp.open(end)
            reply, size = mcp.rpc("tools/call", {"name": item["operation"], "arguments": item["arguments"]}, end)
            if reply.get("error") or reply.get("result", {}).get("isError") or "result" not in reply:
                status, detail = "rpc_error", reply.get("error", {}).get("code")
            else:
                status, detail = "ok", None
    except (OSError, EOFError, http.client.HTTPException, ValueError) as error:
        status = "timeout" if isinstance(error, TimeoutError) else "transport_error"
        detail = str(error)
        elapsed = (time.perf_counter() - timer) * 1000
        if item["metric"] == "M3":
            mcp.close()
        return outcome(item, status, elapsed, detail, size, began)
    return outcome(item, status, (time.perf_counter() - timer) * 1000, detail, size, began)


def run(args, root, source, directory, fixture):
    exe = executable(root, args.exe)
    with exe.open("rb") as binary:
        binary_sha256 = hashlib.file_digest(binary, "sha256").hexdigest()
    copy_fixture(root, source, directory)
    path = config(directory, args.port, collect=True)
    with connect(directory / DATABASE) as db:
        at = utcnow()
        db.execute("""INSERT INTO quota_samples BY NAME SELECT ? AS provider,
                     'five_hour' AS window_kind, ? AS sampled_at, ? AS reset_at,
                     15.0 AS used_percent, 300 AS window_minutes, 'synthetic' AS source""",
                   [BUDGET_PROVIDER, iso(at), iso(at + dt.timedelta(hours=5))])
        db.execute("CHECKPOINT")
    with path.open("a", encoding="utf-8") as settings:
        settings.write("\n[budget]\nmax_quota_age_seconds = 3600\n")
    env = isolated_env(directory)
    sqlite = directory / SOURCE
    sqlite.parent.mkdir(parents=True)
    live_source.create(sqlite)

    # Discover from this exact executable even when the scale server cannot start.
    catalog = stage(directory, "catalog")
    catalog.mkdir()
    with (directory / "catalog.log").open("wb") as log:
        mcp = Mcp(exe, config(catalog, args.port, collect=False), isolated_env(catalog), log)
        try:
            tools = mcp.tools(time.monotonic() + CLIENT_TIMEOUT)
        finally:
            mcp.close()

    samples = []
    writes = []
    writer_error = []
    stop = threading.Event()
    background = []
    startup_error = None
    initial = None
    rows = []
    launched_at = iso(utcnow())
    deadline = time.monotonic() + args.minutes * 60

    with ((directory / "server.log").open("wb") as server_log,
          (directory / "mcp.log").open("wb") as mcp_log,
          (directory / "requests.jsonl").open("w", encoding="utf-8") as journal):
        server = process(exe, path, env, server_log, "serve")
        mcp = Mcp(exe, path, env, mcp_log)
        try:
            try:
                initial = until_ready(server, args.port, min(deadline, time.monotonic() + 180))
                tools = mcp.tools(min(deadline, time.monotonic() + CLIENT_TIMEOUT))
            except (OSError, EOFError, ValueError, KeyError, RuntimeError) as error:
                startup_error = str(error)

            started_at = iso(utcnow())
            if startup_error is None:
                def monitor():
                    previous = host_times()
                    while not stop.is_set():
                        sample = observe(args.port, server.pid)
                        current = host_times()
                        if current and previous and current[1] > previous[1]:
                            idle = (current[0] - previous[0]) / (current[1] - previous[1])
                            sample["host_cpu_percent"] = round(100 * (1 - idle), 1)
                        previous = current
                        samples.append(sample)
                        stop.wait(1)

                def writer():
                    try:
                        live_source.write(sqlite, stop, writes)
                    except Exception as error:
                        writer_error.append(str(error))

                for target in (monitor, writer):
                    thread = threading.Thread(target=target)
                    thread.start()
                    background.append(thread)

            def request(item):
                return measure(item, server, args.port, mcp, deadline, startup_error)

            def run_tools(items):
                results = []
                for item in items:
                    if startup_error is None and item["operation"] in {"report_spend", "release_spend"}:
                        setup_deadline = min(deadline, time.monotonic() + CLIENT_TIMEOUT)
                        try:
                            mcp.open(setup_deadline)
                            reply, _ = mcp.rpc("tools/call", {"name": "can_i_spend", "arguments": {
                                "provider": BUDGET_PROVIDER, "estimate": BUDGET_ESTIMATE}}, setup_deadline)
                            decision = json.loads(reply["result"]["content"][0]["text"])
                            reservation = decision.get("reservation_id")
                            if not reservation:
                                raise ValueError(decision.get("reason", "Budget reservation was unavailable"))
                            item["arguments"]["reservation_id"] = reservation
                        except (OSError, EOFError, ValueError, KeyError) as error:
                            results.append(outcome(item, "budget_setup_error", detail=str(error)))
                            continue
                    results.append(request(item))
                return results

            with (ThreadPoolExecutor(max_workers=HTTP_WORKERS) as http_workers,
                  ThreadPoolExecutor(max_workers=1) as mcp_worker):
                for phase, (dashboard, agent) in enumerate(
                        plan(fixture, tools, args.phases, args.seed, args.usage_aggregates), 1):
                    tools_future = mcp_worker.submit(run_tools, agent)
                    http_futures = [http_workers.submit(request, item) for item in dashboard]
                    phase_rows = [future.result() for future in http_futures] + tools_future.result()
                    rows.extend(phase_rows)
                    for row in phase_rows:
                        journal.write(json.dumps(row) + "\n")
                    journal.flush()
                    failures = sum(row["status"] != "ok" for row in phase_rows)
                    print(f"{args.label} phase {phase}/{args.phases}: {len(phase_rows)} samples, {failures} failures", flush=True)
            finished_at = iso(utcnow())
            exit_code = server.poll()
        finally:
            stop.set()
            for thread in background:
                thread.join()
            try:
                mcp.close()
            finally:
                stop_process(server)

    last_sync = initial.get("collector", {}).get("last_successful_sync_at") if initial else None
    active = {}
    for sample in samples:
        collector = sample.get("collector", {})
        at = collector.get("last_successful_sync_at")
        if at and at != last_sync and started_at <= at <= finished_at and collector["state"] == "synced":
            active[at] = collector.get("report", {}).get("changed", 0)
    outcome_summary = {"binary_sha256": binary_sha256, "tool_count": len(tools),
                       "host_logical_cpus": os.cpu_count(),
                       "http_workers": HTTP_WORKERS, "mcp_workers": 1,
                       "client_timeout_seconds": CLIENT_TIMEOUT, "run_limit_minutes": args.minutes,
                       "seed": args.seed, "phases": args.phases,
                       "http_routes": list(DASHBOARD + (USAGE_AGGREGATES if args.usage_aggregates else ())),
                       "tools": [tool["name"] for tool in tools], "launch_at": launched_at,
                       "workload_started_at": started_at, "workload_finished_at": finished_at,
                       "workload_seconds": (dt.datetime.fromisoformat(finished_at) - dt.datetime.fromisoformat(started_at)).total_seconds(),
                       "startup_error": startup_error, "server_exit_code_during_run": exit_code,
                       "first_ready": initial, "collector_cycles": active, "health_samples": samples,
                       "source_writes": writes, "source_writer_errors": writer_error}
    write_json(directory / "raw.json", {"label": args.label, "fixture": fixture, "run": outcome_summary, "requests": rows})
    print(directory / "raw.json")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--label", required=True)
    parser.add_argument("--port", type=int, default=4410, choices=RUN_PORTS)
    parser.add_argument("--seed", type=int, default=20261129)
    parser.add_argument("--phases", type=int, default=20)
    parser.add_argument("--minutes", type=float, default=45)
    parser.add_argument("--threads", type=int, default=100_000)
    parser.add_argument("--fixture", type=Path, help="Use a prepared fixture directory inside this task's scratch root")
    parser.add_argument("--exe", type=Path)
    parser.add_argument("--usage-aggregates", action="store_true",
                        help="Add the three usage aggregate GETs to each phase")
    args = parser.parse_args()
    if args.phases < 1 or not 0 < args.minutes <= 45:
        parser.error("Use at least one phase and a run limit of at most 45 minutes")
    root = scratch()
    source = inside(root, args.fixture) if args.fixture else store_path(root, args.threads)
    fixture = read_json(inside(source, source / "fixture.json"))
    if fixture["native_compaction"] is None:
        parser.error("Finish the fixture with generate.py compact first")
    runs = inside(root, root / "runs")
    runs.mkdir(exist_ok=True)
    destination = stage(runs, args.label)
    destination.mkdir()
    run(args, root, source, destination, fixture)


if __name__ == "__main__":
    main()
