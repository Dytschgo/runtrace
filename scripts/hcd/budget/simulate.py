"""Exercise production HTTP/MCP and the T3 quota sampler against a synthetic store."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import timedelta
from http.client import HTTPConnection
import json
import math
import os
from pathlib import Path
import random
import sqlite3
from statistics import median
import subprocess
import sys
import time

import duckdb

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from common import REPOSITORY, iso, isolated_env, utcnow, write_json
from live_source import SCHEMA

SESSIONS = 100
STEPS = 6
WAVES = 4
WAVE_STEPS = ((0,), (1,), (2, 3), (4, 5))
CONCURRENCY = 5
SESSION_CAP = 3200
DAILY_CAP = 355_000
INITIAL_TOKENS = 35_000
PCT_PER_TOKEN = 0.00019
INITIAL_QUOTA = 59.0
QUOTA_CAP = 91.0
WINDOW = "five_hour"


def request(port, path, body=None, method=None):
    data = None if body is None else json.dumps(body)
    conn = HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        conn.request(method or ("GET" if body is None else "POST"), path, data,
                     {"Content-Type": "application/json"})
        with conn.getresponse() as reply:
            payload = reply.read()
            if reply.status != 200:
                raise RuntimeError(f"{path} returned HTTP {reply.status}: {payload.decode()}")
        return json.loads(payload)
    finally:
        conn.close()


def wait_for(process, predicate, label):
    end = time.monotonic() + 30
    while time.monotonic() < end:
        if process.poll() is not None:
            raise RuntimeError(f"Runtrace exited with {process.returncode} waiting for {label}")
        try:
            result = predicate()
            if result:
                return result
        except (ConnectionError, TimeoutError):
            pass
        time.sleep(0.12)
    raise TimeoutError(f"Runtrace did not publish {label}")


def quota_sample(cache, *, reset, used, observed):
    row = {
        "driver": "codex", "instanceId": "codex", "enabled": True,
        "usageLimits": {"checkedAt": iso(observed), "windows": [{
            "id": "limit", "usedPercent": used, "resetsAt": iso(reset),
            "windowDurationMins": 300,
        }]},
    }
    deadline = time.monotonic() + 2
    while True:
        try:
            write_json(cache, row)
            break
        except PermissionError as error:
            # Windows can refuse replacement while the sampler has the old file open.
            if getattr(error, "winerror", None) not in (5, 32) or time.monotonic() >= deadline:
                raise
            time.sleep(0.015)
    return row["usageLimits"]["checkedAt"]


def check_args(session, estimate):
    return {"provider": "codex", "model": "synthetic-model", "session_id": str(session),
            "estimate": {"tokens": estimate, "quota_pct": estimate * PCT_PER_TOKEN}}


def policy(session_cap=SESSION_CAP, quota_age=30):
    return {"max_quota_age_seconds": quota_age, "limits": [
        {"period": "session", "resource": "tokens", "limit": session_cap},
        {"period": "day", "resource": "tokens", "limit": DAILY_CAP, "provider": "codex"},
        {"period": "quota_window", "resource": "quota_pct", "limit": QUOTA_CAP,
         "provider": "codex", "window": WINDOW},
    ]}


def generate(seed):
    rng = random.Random(seed)
    work = []
    for _ in range(SESSIONS):
        tasks = []
        for _ in range(STEPS):
            true = min(18_000, round(120 * rng.paretovariate(1.65)))
            if rng.random() < 0.055:
                true += rng.randint(1800, 6600)
            noisy = max(1, round(true * rng.triangular(0.76, 1.13, 0.87)))
            tasks.append((true, noisy))
        work.append(tasks)
    return work, [rng.uniform(0.65, 2.4) for _ in range(WAVES)]


def oracle(work, background):
    # Equal, independent shares of spendable capacity. The input is solely
    # the seeded world state and user limits, never a service response.
    token_share = (DAILY_CAP - INITIAL_TOKENS) // SESSIONS
    quota_share = math.floor((QUOTA_CAP - INITIAL_QUOTA - sum(background))
                             / PCT_PER_TOKEN / SESSIONS)
    allowance = min(SESSION_CAP, token_share, quota_share)
    required = []
    for tasks in work:
        remaining = allowance
        prefix = 0
        for true, _ in tasks:
            if true > remaining:
                break
            remaining -= true
            prefix += 1
        required.append(prefix)
    return required, allowance


def setup(binary, root, port):
    profile = root / "profile"
    source = profile / ".t3/userdata/statev2.sqlite"
    source.parent.mkdir(parents=True)
    with sqlite3.connect(source) as db:
        db.executescript(SCHEMA)
    cache = profile / ".t3/caches/codex.json"
    cache.parent.mkdir()
    database = root / "synthetic.duckdb"
    config = root / "runtrace.toml"
    config.write_text(f"""[server]
host = "127.0.0.1"
port = {port}
[dashboard]
assets_path = ""
[storage]
duckdb_path = {json.dumps(database.as_posix())}
archive_path = {json.dumps((root / 'archive').as_posix())}
hot_retention_days = 30
content_retention_days = 90
zstd_level = 8
[capture]
default_policy = "metadata_only"
store_stream_chunks = false
[source]
instance_id = "synthetic"
display_name = "Synthetic"
sqlite_path = {json.dumps(source.as_posix())}
poll_seconds = 5
collect_on_serve = true
[source.background]
enabled = false
[update]
check = false
[quota]
checks = false
notifications = false
""", encoding="utf-8")
    env = isolated_env(root)
    for variable in ("LOCALAPPDATA", "APPDATA", "XDG_CONFIG_HOME", "XDG_DATA_HOME"):
        env[variable] = str(profile)
    command = [str(binary), "--config", str(config)]
    with (root / "init.log").open("wb") as log:
        subprocess.run(command + ["init"], cwd=REPOSITORY, env=env, stdout=log,
                       stderr=subprocess.STDOUT, check=True, timeout=30)
    # One pre-existing model turn from a non-cooperating agent. Write before
    # serve starts so the service owns the only live DuckDB writer.
    stamp = iso(utcnow())
    with duckdb.connect(str(database), config={"threads": "4"}) as db:
        db.execute("""
            INSERT INTO records BY NAME SELECT
                'background-turn' AS id, 'model_turn' AS kind, 'synthetic' AS instance_id,
                'background-turn' AS source_id, ? AS occurred_at, ? AS source_updated_at,
                'partial' AS capture_quality, 't3_sqlite_v2' AS capture_source, 'v2' AS source_version,
                ? AS captured_at, 'synthetic' AS payload_hash,
                json_object('provider','codex','usage_status','complete','total_tokens',?) AS data,
                'codex' AS agent_provider, 'complete' AS usage_status, ? AS total_tokens
        """, [stamp, stamp, stamp, INITIAL_TOKENS, INITIAL_TOKENS])
    return command, env, cache


@contextmanager
def running(command, env, log_path):
    with log_path.open("wb") as log:
        process = subprocess.Popen(command + ["serve"], cwd=REPOSITORY, env=env,
                                   stdout=log, stderr=subprocess.STDOUT)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=8)


def measure(port, run, seed, cache, command, env, stale, reset):
    def endpoint(path, body=None, method=None):
        return request(port, f"/api/v1/budget{path}", body, method)

    def visible(stamp):
        rows = request(port, "/api/v1/quota/live")["data"]
        return any(row.get("checked_at") == stamp and row["quota_key"] == "codex" for row in rows)

    work, background = generate(seed)
    expected, fair_share = oracle(work, background)
    # An aged but still in-window reading must never authorize a charge.
    wait_for(run, lambda: request(port, "/health/ready")["pid"] == run.pid, "readiness")
    wait_for(run, lambda: visible(stale), "stale reading")
    endpoint("", policy(), "PUT")
    stale_decision = endpoint("/can-i-spend", check_args("stale-probe", 1))
    assert not stale_decision["allowed"] and stale_decision["reservation_id"] is None

    fresh = quota_sample(cache, reset=reset, used=INITIAL_QUOTA, observed=utcnow())
    wait_for(run, lambda: visible(fresh), "fresh reading")
    wait_for(run, lambda: request(port, "/health/ready")["collector"]["state"] == "synced",
             "synthetic import checkpoint")

    # Verify the real MCP entry point and that its reservation consumes HTTP
    # headroom. A 1700-token estimate pads to 2210 against a 3200-token cap.
    call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "can_i_spend", "arguments": check_args("race-probe", 1700)}}
    mcp = subprocess.run(command + ["mcp", "serve"], cwd=REPOSITORY, env=env,
                         input=json.dumps(call) + "\n", text=True, capture_output=True,
                         timeout=12, check=True)
    granted = json.loads(json.loads(mcp.stdout)["result"]["content"][0]["text"])
    assert granted["allowed"], granted
    daily = next(c for c in granted["constraints"] if c["period"] == "day")
    assert daily["headroom"] == DAILY_CAP - INITIAL_TOKENS, daily
    blocked = endpoint("/can-i-spend", check_args("race-probe", 1700))
    assert not blocked["allowed"] and blocked["binding_constraint"]["period"] == "session", blocked
    endpoint("/release", {"reservation_id": granted["reservation_id"]})

    # A shared daily cap with room for one padded estimate. Both requests
    # run from separate sessions with no chance to settle between checks.
    race_policy = policy()
    race_policy["limits"][1]["limit"] = INITIAL_TOKENS + 3000
    endpoint("", race_policy, "PUT")
    with ThreadPoolExecutor(2) as pool:
        simultaneous = list(pool.map(
            lambda session: endpoint("/can-i-spend", check_args(session, 1700)),
            ("shared-race-a", "shared-race-b"),
        ))
    assert sum(answer["allowed"] for answer in simultaneous) == 1, simultaneous
    for answer in simultaneous:
        if answer["allowed"]:
            endpoint("/release", {"reservation_id": answer["reservation_id"]})
        else:
            assert answer["binding_constraint"]["period"] == "day", answer
    endpoint("", policy(), "PUT")

    completed = [0] * SESSIONS
    actual = [0] * SESSIONS
    decisions = []
    hidden_burn = 0.0
    peak_quota = INITIAL_QUOTA
    budget_breached = False
    with ThreadPoolExecutor(CONCURRENCY) as pool:
        for wave in range(WAVES):
            # Non-cooperating work precedes publication. The agents begin on
            # the delayed preceding snapshot, then see a newer one next wave.
            hidden_burn += background[wave]
            peak_quota = max(peak_quota, INITIAL_QUOTA + hidden_burn + sum(actual) * PCT_PER_TOKEN)
            budget_breached |= peak_quota > QUOTA_CAP
            # Give every session an opportunity at its earlier steps before
            # letting fast sessions consume the shared window on later ones.
            for step in WAVE_STEPS[wave]:
                eligible = [session for session in range(SESSIONS) if completed[session] == step]
                for first in range(0, len(eligible), CONCURRENCY):
                    def ask(session):
                        true, estimate = work[session][step]
                        started = time.perf_counter()
                        answer = endpoint("/can-i-spend", check_args(session, estimate))
                        return session, true, estimate, answer, (time.perf_counter() - started) * 1000

                    batch = list(pool.map(ask, eligible[first:first + CONCURRENCY]))
                    for session, true, estimate, answer, ms in batch:
                        decisions.append({"session": session, "step": step, "estimate": estimate,
                                          "true_tokens": true, "decision_ms": ms,
                                          "allowed": answer["allowed"], "reason": answer["reason"],
                                          "binding_constraint": answer["binding_constraint"]})
                        if not answer["allowed"]:
                            continue
                        completed[session] += 1
                        actual[session] += true
                        peak_quota = max(peak_quota, INITIAL_QUOTA + hidden_burn + sum(actual) * PCT_PER_TOKEN)
                        budget_breached |= INITIAL_TOKENS + sum(actual) > DAILY_CAP or peak_quota > QUOTA_CAP
                        endpoint("/report-spend", {"reservation_id": answer["reservation_id"],
                                                  "actual": check_args(session, true)["estimate"]})
                    # The sampler exposes account observations on its own tick.
                    quota_sample(cache, reset=reset, used=peak_quota,
                                 observed=utcnow() - timedelta(milliseconds=200))
            reading = quota_sample(cache, reset=reset, used=peak_quota,
                                   observed=utcnow() - timedelta(milliseconds=200))
            wait_for(run, lambda: visible(reading), "delayed quota reading")

    success = sum(not budget_breached and actual[s] <= SESSION_CAP and completed[s] >= expected[s]
                  for s in range(SESSIONS))
    times = sorted(d["decision_ms"] for d in decisions)
    return {"seed": seed, "sessions": SESSIONS, "successes": success, "success_pct": success,
            "m9": 1 + 9 * max(0, success - 50) / 50, "decision_p99_ms": times[math.ceil(len(times) * .99) - 1],
            "requests": len(times), "denials": sum(not d["allowed"] for d in decisions),
            "fair_share_tokens": fair_share, "peak_quota_pct": peak_quota,
            "daily_true_tokens": INITIAL_TOKENS + sum(actual), "background_quota_pct": background,
            "shared_budget_breached": budget_breached,
            "outcomes": [{"oracle_prefix": e, "completed_prefix": c, "true_tokens": a}
                         for e, c, a in zip(expected, completed, actual)],
            "stale_probe": stale_decision, "concurrent_reservation_probe": blocked,
            "shared_daily_race": simultaneous,
            "decisions": decisions}


def main():
    arg = argparse.ArgumentParser()
    arg.add_argument("--seeds", nargs="+", type=int, required=True)
    arg.add_argument("--port", type=int, choices=range(4470, 4480), default=4470)
    arg.add_argument("--label", required=True)
    arg.add_argument("--binary", type=Path, default=Path(os.environ["CARGO_TARGET_DIR"]) / "debug/runtrace.exe")
    args = arg.parse_args()
    scratch = Path("D:/Scratch/Runtrace/hcd-budget").resolve()
    if Path(os.environ["TMP"]).resolve() != scratch / "tmp":
        arg.error("Dot-source scripts/scratch-env.ps1 -Task hcd-budget")
    if not args.label.isascii() or not args.label.replace("-", "").isalnum():
        arg.error("Use a fresh label containing letters, digits or hyphens")
    if len(set(args.seeds)) < 3 or len(set(args.seeds)) != len(args.seeds):
        arg.error("Supply at least three distinct seeds")
    binary = args.binary.resolve(strict=True)
    if not binary.is_relative_to(scratch):
        arg.error("Use a binary built under task scratch")
    root = scratch / args.label
    root.mkdir()
    measured = []
    for seed in args.seeds:
        directory = root / f"seed-{seed}"
        directory.mkdir()
        command, env, cache = setup(binary, directory, args.port)
        # Put a stale sample in place before the first sampler pass.
        now = utcnow()
        reset = now + timedelta(minutes=15)
        stale = quota_sample(cache, reset=reset, used=INITIAL_QUOTA,
                             observed=now - timedelta(seconds=60))
        with running(command, env, directory / "service.log") as process:
            result = measure(args.port, process, seed, cache, command, env, stale, reset)
        write_json(directory / "results.json", result)
        summary = {key: result[key] for key in ("seed", "successes", "m9", "decision_p99_ms",
                                                 "requests", "denials", "peak_quota_pct", "daily_true_tokens")}
        measured.append(summary)
        print(json.dumps(summary), flush=True)
    pct = median(x["successes"] for x in measured)
    p99 = max(x["decision_p99_ms"] for x in measured)
    write_json(root / "summary.json", {"median_success_pct": pct, "median_m9": median(x["m9"] for x in measured),
                                      "worst_seed_p99_ms": p99, "seeds": measured})
    print(f"Median {pct}% | worst seed p99 {p99:.2f} ms | {root / 'summary.json'}")
    raise SystemExit(0 if pct >= 95 and p99 < 100 else 1)


if __name__ == "__main__":
    main()
