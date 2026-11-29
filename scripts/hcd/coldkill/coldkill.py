"""Measure Runtrace cold eviction crash safety on a disposable Windows store."""

import argparse
import hashlib
import json
import msvcrt
import os
from pathlib import Path
import random
import re
import shutil
import stat
import statistics
import subprocess
import tempfile
import time


SCRATCH = Path("D:/Scratch/Runtrace")
ROOT = SCRATCH / "hcd-coldkill"
NOW = "2026-11-29T12:00:00Z"
TIMEOUT = 60
POLL_SECONDS = 0.0005


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path, value):
    temporary = path.with_suffix(".pending")
    with temporary.open("w", encoding="utf-8") as file:
        json.dump(value, file, indent=2)
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
    temporary.replace(path)


def checked_path(path):
    """Reject reparse points between the drive root and the supplied path."""
    for component in (*reversed(path.parents), path):
        try:
            attributes = component.lstat().st_file_attributes
        except FileNotFoundError:
            continue
        if attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise RuntimeError(f"Refusing reparse point: {component}")
    if not path.resolve().is_relative_to(ROOT.resolve()):
        raise RuntimeError(f"Path escapes the task scratch directory: {path}")
    return path


def files_under(path):
    checked_path(path)
    for folder, directories, files in os.walk(path, followlinks=False):
        for name in directories:
            checked_path(Path(folder) / name)
        for name in files:
            yield checked_path(Path(folder) / name)


def checksum(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def prepare_case(case, hot_days=30, source=None):
    for name in ("archive", "tmp", "home"):
        (case / name).mkdir()
    if source:
        shutil.copyfile(source / "fixture.duckdb", case / "fixture.duckdb")
    def path_literal(name):
        return json.dumps((case / name).as_posix())

    (case / "runtrace.toml").write_text(f"""
[server]
host = "127.0.0.1"
port = 4420
[dashboard]
[storage]
duckdb_path = {path_literal("fixture.duckdb")}
archive_path = {path_literal("archive")}
purge_ledger_path = {path_literal("purges.jsonl")}
hot_retention_days = {hot_days}
content_retention_days = 365
zstd_level = 8
memory_limit_mb = 2048
[capture]
default_policy = "redacted_only"
store_stream_chunks = false
[source]
instance_id = "coldkill-fixture"
display_name = "Cold kill fixture"
sqlite_path = {path_literal("unused.sqlite")}
poll_seconds = 60
collect_on_serve = false
[quota]
checks = false
notifications = false
[update]
check = false
""".lstrip(), encoding="utf-8")


def child_env(case):
    env = {
        key: value for key, value in os.environ.items()
        if not key.upper().startswith(("RUNTRACE_", "T3UI_"))
    }
    env.update(
        RUNTRACE_TEST_FIXTURES="1", RUNTRACE_NOW=NOW,
        RUNTRACE_HOME=str(case / "home"),
        TEMP=str(case / "tmp"),
        TMP=str(case / "tmp"),
    )
    return env


def cli(executable, case, *arguments):
    return [executable, "--config", case / "runtrace.toml", *arguments]


def completed(command, case, label):
    stdout_path = case / f"{label}.stdout.log"
    stderr_path = case / f"{label}.stderr.log"
    with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
        result = subprocess.run(
            command, cwd=case, env=child_env(case), stdout=stdout, stderr=stderr,
            creationflags=subprocess.CREATE_NO_WINDOW, timeout=TIMEOUT,
        )
    report = {"exit_code": result.returncode, "stdout": str(stdout_path), "stderr": str(stderr_path)}
    if result.returncode == 0:
        report["json"] = read_json(stdout_path)
    return report


def require_success(report):
    if report["exit_code"]:
        raise RuntimeError(f"Command failed: {report}")
    return report["json"]


def size(path):
    try:
        return path.stat().st_size
    except FileNotFoundError:
        return 0


def watch_compaction(executable, case, schedule=None):
    """Watch ordinary CLI publication. Only kill through our own process handle."""
    archive = case / "archive"
    wal = case / "fixture.duckdb.wal"
    label = "calibrate" if schedule is None else "kill"
    stdout_path = case / f"{label}.stdout.log"
    stderr_path = case / f"{label}.stderr.log"
    observed = {}
    target = None
    killed = False
    with stdout_path.open("wb") as stdout, stderr_path.open("wb") as stderr:
        start = time.perf_counter()
        with subprocess.Popen(
            cli(executable, case, "archive", "compact"), cwd=case, env=child_env(case),
            stdout=stdout, stderr=stderr, creationflags=subprocess.CREATE_NO_WINDOW,
        ) as process:
            previous_wal_size = size(wal)
            try:
                while process.poll() is None:
                    files = sorted(path.name for path in archive.iterdir())
                    wal_size = size(wal)
                    elapsed = time.perf_counter() - start
                    if elapsed > TIMEOUT:
                        raise TimeoutError(f"{label} exceeded {TIMEOUT} seconds")
                    if files:
                        observed.setdefault("first_archive_s", elapsed)
                    if any(name.endswith(".parquet") for name in files):
                        observed.setdefault("first_rename_s", elapsed)
                        if wal_size > previous_wal_size:
                            observed.setdefault("first_wal_growth_after_rename_s", elapsed)
                    previous_wal_size = wal_size
                    if size(stdout_path):
                        observed.setdefault("completion_s", elapsed)
                        break
                    if schedule:
                        anchor = observed.get(schedule["anchor"])
                        if anchor is not None:
                            target = anchor + schedule["delay_s"]
                        if target is not None and elapsed >= target:
                            observed["files_at_kill"] = files
                            observed["wal_bytes_at_kill"] = wal_size
                            process.kill()  # TerminateProcess on Windows.
                            observed["kill_s"] = time.perf_counter() - start
                            killed = True
                            break
                    time.sleep(POLL_SECONDS)
                exit_code = process.wait(timeout=TIMEOUT)
            finally:
                if process.poll() is None:
                    process.kill()
                    process.wait(timeout=TIMEOUT)
    observed["exit_s"] = time.perf_counter() - start
    if exit_code == 0:
        observed.setdefault("completion_s", observed["exit_s"])
    observed.update(pid=process.pid, exit_code=exit_code, schedule=schedule, target_s=target)
    observed["terminated"] = killed and exit_code == 1 and not size(stdout_path) and not size(stderr_path)
    observed["stdout"] = str(stdout_path)
    observed["stderr"] = str(stderr_path)
    return observed


def inspect(snapshot, case, seed, expected=None, maintenance_complete=True):
    report = require_success(completed(
        [snapshot, case / "runtrace.toml"], case, "snapshot",
    ))
    roots = (
        seed / "archive", case / "archive", case / "fixture.duckdb.tmp", case / "tmp",
    )
    registered = set()
    missing = []
    mismatches = []
    for entry in report["manifest"]:
        path = checked_path(Path(entry["path"]))
        registered.add(path.resolve())
        if not path.is_file():
            missing.append(entry)
            continue
        actual = checksum(path)
        if actual != entry["sha256"]:
            mismatches.append({**entry, "actual_sha256": actual})
    leftovers = sorted({
        str(path) for root in roots for path in files_under(root)
        if path.resolve() not in registered
    })
    current = report["logical"].get("tables", {})
    differences = {
        table: {"expected": before, "actual": current.get(table)}
        for table, before in (expected or {}).items()
        if table in current and any(
            before[field] != current[table][field]
            for field in ("rows", "sha256", "duplicate_keys")
        )
    }
    report.update(
        missing=missing, checksum_mismatches=mismatches, logical_differences=differences,
        orphaned=leftovers if maintenance_complete else [],
        unregistered_before_completed_maintenance=[] if maintenance_complete else leftovers,
    )
    return report


def verdict(inspection, maintenance_complete):
    if any(inspection[key] for key in (
        "missing", "checksum_mismatches", "orphaned", "logical_differences",
    )):
        return "unclean"
    tables = inspection["logical"].get("tables", {})
    if not tables or not maintenance_complete or any(row["eligible_hot"] for row in tables.values()):
        return "inconclusive"
    return "clean"


def case_directory(parent, prefix):
    return Path(tempfile.mkdtemp(prefix=prefix, dir=parent))


def discard_clean(case, parent):
    if checked_path(case).resolve().parent != checked_path(parent).resolve():
        raise RuntimeError(f"Refusing to remove unexpected trial path: {case}")
    for _ in files_under(case):
        pass
    shutil.rmtree(case)


def calibrate(executable, snapshot, run):
    seed = case_directory(run, "seed-")
    prepare_case(seed, hot_days=60)
    fixture = require_success(completed(
        [snapshot, seed / "runtrace.toml", "seed-fixture"], seed, "fixture",
    ))
    aged = require_success(completed(cli(executable, seed, "archive", "compact"), seed, "seed-cold"))

    cases = []
    for index in range(3):
        case = case_directory(run, "calibrate-")
        prepare_case(case, source=seed)
        if index == 0:
            before = inspect(snapshot, case, seed)
            expected = before["logical"]["tables"]
            if (
                not aged["moved_rows"] or not before["manifest"]
                or any(not row["eligible_hot"] or row["duplicate_keys"] for row in expected.values())
                or before["missing"] or before["checksum_mismatches"] or before["orphaned"]
            ):
                raise RuntimeError(f"Invalid mixed hot/cold fixture: {before}")
        timing = watch_compaction(executable, case)
        if timing["exit_code"] != 0 or "first_rename_s" not in timing:
            raise RuntimeError(f"Calibration did not observe successful publication: {timing}")
        timing["move"] = read_json(Path(timing["stdout"]))
        if index == 0:
            after = inspect(snapshot, case, seed, expected)
            if verdict(after, True) != "clean":
                raise RuntimeError(f"Uninterrupted compaction failed verification: {after}")
        cases.append(timing)

    windows = [entry["completion_s"] - entry["first_archive_s"] for entry in cases]
    publication_windows = [
        entry["first_wal_growth_after_rename_s"] - entry["first_rename_s"]
        for entry in cases if entry.get("first_wal_growth_after_rename_s", 0) > entry["first_rename_s"]
    ]
    return {
        "seed_case": str(seed), "seed_db_sha256": checksum(seed / "fixture.duckdb"),
        "fixture": fixture, "preexisting_cold": aged,
        "expected": expected, "before": before, "uninterrupted_after": after, "timings": cases,
        "window_s": statistics.median(windows),
        "publication_window_s": statistics.median(publication_windows) if publication_windows else POLL_SECONDS,
        "observed_publication_windows": len(publication_windows),
    }


def score(results):
    clean = [result for result in results if result["status"] == "clean"]
    unclean = [result for result in results if result["status"] == "unclean"]
    inconclusive = [result for result in results if result["status"] == "inconclusive"]
    confirmed = [result for result in results if result["timing"]["terminated"]]
    distribution = {}
    for arm in ("uniform", "publication"):
        points = [
            result["timing"] for result in confirmed
            if result["timing"]["schedule"]["arm"] == arm
        ]
        distribution[arm] = {
            "count": len(points),
            "before_first_observed_rename": sum("first_rename_s" not in point for point in points),
            "at_or_after_first_observed_rename": sum("first_rename_s" in point for point in points),
            "planned_delay_ms": [round(point["schedule"]["delay_s"] * 1000, 3) for point in points],
            "elapsed_from_archive_start_ms": [
                round((point["kill_s"] - point["first_archive_s"]) * 1000, 3)
                for point in points
            ],
        }
    return {
        "score": 1 if unclean else None if inconclusive else 1 + 9 * min(len(clean), 1000) / 1000,
        "launches": len(results), "kills_attempted": len(confirmed), "kills_clean": len(clean),
        "kills_unclean": len(unclean),
        "kills_inconclusive": sum(result["timing"]["terminated"] for result in inconclusive),
        "launch_errors": sum(not result["timing"]["terminated"] for result in inconclusive),
        "misses": sum(result["status"] == "miss" for result in results),
        "first_failure": unclean[0] if unclean else None,
        "distribution": distribution,
    }


def trial(executable, snapshot, case, calibration, rng, index):
    seed = Path(calibration["seed_case"])
    prepare_case(case, source=seed)
    publication = index % 4 == 0
    schedule = {
        "arm": "publication" if publication else "uniform",
        "anchor": "first_rename_s" if publication else "first_archive_s",
        "delay_s": rng.random() * calibration["publication_window_s" if publication else "window_s"],
    }
    timing = watch_compaction(executable, case, schedule)
    result = {"launch": index, "case": str(case), "timing": timing}
    if not timing["terminated"]:
        result["status"] = "miss" if timing["exit_code"] == 0 else "inconclusive"
        return result
    try:
        recovery = completed(cli(executable, case, "archive", "compact"), case, "recover")
        result["recovery"] = recovery
        inspection = inspect(
            snapshot, case, seed, calibration["expected"], recovery["exit_code"] == 0,
        )
    except (RuntimeError, OSError, ValueError, subprocess.TimeoutExpired) as error:
        result.update(status="inconclusive", verification_error=str(error))
    else:
        result.update(status=verdict(inspection, recovery["exit_code"] == 0), inspection=inspection)
    return result


def run_trials(args, run):
    executable = args.exe.resolve(strict=True)
    snapshot = args.snapshot.resolve(strict=True)
    metadata = {
        "seed": args.seed, "now": NOW,
        "exe_sha256": checksum(executable), "snapshot_sha256": checksum(snapshot),
        "harness_sha256": checksum(Path(__file__)),
    }
    metadata_path = run / "run.json"
    if metadata_path.exists() and read_json(metadata_path) != metadata:
        raise RuntimeError("Run seed, build, or harness changed. Use a new run name.")
    write_json(metadata_path, metadata)
    calibration_path = run / "calibration.json"
    if not calibration_path.exists():
        write_json(calibration_path, calibrate(executable, snapshot, run))
    calibration = read_json(calibration_path)
    seed_database = checked_path(Path(calibration["seed_case"]) / "fixture.duckdb")
    if checksum(seed_database) != calibration["seed_db_sha256"]:
        raise RuntimeError("Seed database changed. Use a new run name.")
    results = load_results(run)
    rng = random.Random(args.seed)
    for _ in results:
        rng.random()
    began = time.monotonic()
    for index in range(len(results), args.kills * 3):
        summary = score(results)
        if (
            summary["kills_clean"] >= args.kills or summary["kills_unclean"]
            or any(result["status"] == "inconclusive" for result in results)
            or (args.minutes is not None and time.monotonic() - began >= args.minutes * 60)
        ):
            break
        case = case_directory(run, f"trial-{index:04d}-")
        trial_start = time.perf_counter()
        result = trial(executable, snapshot, case, calibration, rng, index)
        result["trial_seconds"] = time.perf_counter() - trial_start
        write_json(run / f"result-{index:04d}.json", result)
        results.append(result)
        print(f"Launch {index}: {result['status']} ({result['timing']['schedule']['arm']})", flush=True)
        if result["status"] == "clean":
            discard_clean(case, run)
    summary = score(results)
    write_json(run / "summary.json", summary)
    print(json.dumps(summary, indent=2))
    if not summary["kills_unclean"] and (
        any(result["status"] == "inconclusive" for result in results)
        or (summary["kills_clean"] < args.kills and len(results) >= args.kills * 3)
    ):
        raise SystemExit("Measurement stopped before the kill target. See trial logs.")


def load_results(run):
    return [read_json(path) for path in sorted(run.glob("result-*.json"))]


def main():
    global ROOT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", required=True, help="Run name inside the task scratch directory")
    parser.add_argument("--exe", type=Path)
    parser.add_argument("--snapshot", type=Path)
    parser.add_argument("--seed", type=int, default=20261129)
    parser.add_argument("--kills", type=int, default=1000, choices=range(1, 1001), metavar="1..1000")
    parser.add_argument("--minutes", type=float, help="Optional wall time limit per invocation after calibration")
    parser.add_argument("--score-only", action="store_true")
    args = parser.parse_args()
    temp = Path(os.environ.get("TEMP", ".")).absolute()
    if temp.name == "tmp" and temp.parent.parent == SCRATCH:
        ROOT = temp.parent
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,79}", args.run):
        parser.error("Run name must contain only ASCII letters, digits, underscores and hyphens")
    run = checked_path(ROOT / "runs" / args.run)
    if args.score_only:
        if not (run / "calibration.json").is_file():
            parser.error("No calibrated run at that location")
        print(json.dumps(score(load_results(run)), indent=2))
        return
    if not args.exe or not args.snapshot or (args.minutes is not None and args.minutes <= 0):
        parser.error("Expected --exe and --snapshot, and a positive --minutes if specified")
    if Path(os.environ.get("TEMP", ".")).resolve() != (ROOT / "tmp").resolve():
        parser.error("Dot-source scripts/scratch-env.ps1 with your task name first")
    run.mkdir(parents=True, exist_ok=True)
    with checked_path(run / "runner.lock").open("a+b") as lock:
        lock.seek(0)
        msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        run_trials(args, run)


if __name__ == "__main__":
    main()
