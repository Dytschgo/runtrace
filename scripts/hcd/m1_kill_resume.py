"""Hard-kill a first import of synthetic history and verify durable resume."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import time

import duckdb


def tool_payload(index, occurred, updated, output):
    return json.dumps(dict(
        id=f"item-{index}", threadId="t", runId="r", type="command_execution",
        status="completed", updatedAt=updated, startedAt=occurred, completedAt=occurred,
        output=output,
    ))


def create_source(path, count):
    older = "2026-01-01T00:00:00Z"
    recent = "2026-11-28T00:00:00Z"
    with sqlite3.connect(path) as db:
        db.executescript("""
            CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, title TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
            CREATE TABLE orchestration_v2_projection_threads(payload_json TEXT, updated_at TEXT, project_id TEXT);
            CREATE TABLE orchestration_v2_projection_runs(payload_json TEXT, thread_id TEXT, ordinal INTEGER);
            CREATE TABLE orchestration_v2_projection_messages(payload_json TEXT, updated_at TEXT, message_id TEXT PRIMARY KEY, thread_id TEXT, run_id TEXT, created_at TEXT);
            CREATE TABLE orchestration_v2_projection_turn_items(turn_item_id TEXT PRIMARY KEY, thread_id TEXT, run_id TEXT, updated_at TEXT, type TEXT, status TEXT, payload_json TEXT);
        """)
        db.execute("INSERT INTO projection_projects VALUES ('p','Synthetic',?,?,NULL)", (older, older))
        thread = dict(id="t", projectId="p", title="Synthetic", createdAt=older, updatedAt=older)
        db.execute("INSERT INTO orchestration_v2_projection_threads VALUES (?,?,'p')", (json.dumps(thread), older))
        run = dict(id="r", threadId="t", status="completed", ordinal=1, requestedAt=older, completedAt=older)
        db.execute("INSERT INTO orchestration_v2_projection_runs VALUES (?,'t',1)", (json.dumps(run),))
        db.executemany("""
            INSERT INTO orchestration_v2_projection_turn_items
            VALUES (?,'t','r',?,'command_execution','completed',?)
        """, [
            (f"item-{i}", date, tool_payload(i, date, date, "synthetic text " * 60))
            for i in range(count) for date in [recent if i == count - 1 else older]
        ])


def run_import(command, env, case, label):
    start = time.perf_counter()
    with (case / f"{label}.stderr.log").open("w") as stderr:
        proc = subprocess.run(command, env=env, cwd=case, capture_output=False,
                              stdout=subprocess.PIPE, stderr=stderr, text=True, timeout=180)
    proc.check_returncode()
    report = json.loads(proc.stdout)
    assert not report["partial_sync"], f"{label} had a partial sync; see {case}"
    return report["changed"], round(time.perf_counter() - start, 3)


def kill_import(command, env, case, target):
    with (case / "killed.stderr.log").open("w") as stderr:
        proc = subprocess.Popen(command, env=env, cwd=case, stdout=subprocess.DEVNULL, stderr=stderr)
        deadline = time.perf_counter() + 120
        observed = None
        try:
            while proc.poll() is None and time.perf_counter() < deadline:
                files = {path.name for path in (case / "archive").glob("cold-*")}
                staged = sum(name.endswith(".tmp") for name in files)
                published = len(files) - staged
                hit = {
                    "staged": staged or published,
                    "published": published,
                    "later_batch": published >= 3,
                }[target]
                if hit:
                    observed = (staged, published)
                    break
                time.sleep(0.002)
            assert observed is not None and proc.poll() is None, f"Missed first publication; see {case}"
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()
    return observed


def verify(case, expected, expected_events):
    with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
        for hot, cold, key, rows in [
            ("records", "cold_record_keys", "id", expected),
            ("events", "cold_event_keys", "event_id", expected_events),
        ]:
            count, unique = db.execute(f"""
                SELECT count(*), count(DISTINCT {key})
                FROM (SELECT {key} FROM {hot} UNION ALL SELECT {key} FROM {cold})
            """).fetchone()
            assert count == unique == rows, f"{hot} count or duplicate mismatch"
        assert db.execute("SELECT count(*) FROM source_revisions").fetchone()[0] == expected - 1
        assert db.execute("SELECT count(*) FROM project_sync_checkpoints").fetchone()[0] == 1
        paths = set()
        for path, digest, count in db.execute("SELECT path,sha256,row_count FROM cold_segments").fetchall():
            parquet = Path(path)
            assert parquet.parent.resolve() == (case / "archive").resolve()
            paths.add(parquet.resolve())
            with parquet.open("rb") as content:
                assert hashlib.file_digest(content, "sha256").hexdigest() == digest
            assert db.execute("SELECT count(*) FROM read_parquet(?)", [path]).fetchone()[0] == count
        assert paths == {p.resolve() for p in (case / "archive").glob("cold-*")}
        return len(paths)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--kills", type=int, default=20)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True)
    source = out / "synthetic.sqlite"
    count = 5000
    expected = count + 4
    create_source(source, count)
    template = (Path(__file__).resolve().parents[2] / "config/default.toml").read_text()
    env = dict(os.environ, RUST_LOG="off", RUNTRACE_NOW="2026-11-29T12:00:00Z")
    for override in ("RUNTRACE_DB", "RUNTRACE_SOURCE", "T3UI_DB", "T3UI_SOURCE"):
        env.pop(override, None)
    results = []
    for i in range(args.kills):
        case = out / f"case-{i + 1:02}"
        case.mkdir()
        config = template.replace('"./data/t3-usage.duckdb"', json.dumps(str(case / "usage.duckdb")))
        config = config.replace('"./data/archive"', json.dumps(str(case / "archive")))
        config = config.replace('sqlite_path = ""', f"sqlite_path = {json.dumps(str(source))}")
        config_path = case / "config.toml"
        config_path.write_text(config)
        command = [str(args.exe.resolve()), "--config", str(config_path), "import", "--all"]
        target = ("staged", "published", "later_batch")[i % 3]
        staged, published = kill_import(command, env, case, target)
        changed, seconds = run_import(command, env, case, "resume")
        assert 0 < changed <= expected
        if target == "later_batch":
            assert changed < expected, "Later kill did not resume a committed prefix"
        files = verify(case, expected, expected)
        with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
            assert db.execute("SELECT count(*) FROM records WHERE kind='tool'").fetchone()[0] == 1
        results.append(dict(kill_target=target, staged_files=staged, published_files=published,
                            committed_before_kill=expected - changed, resume_seconds=seconds,
                            verified_files=files))
        (out / "results.json").write_text(json.dumps({"cases": results}, indent=2))
    assert args.kills > 0
    changed, noop_seconds = run_import(command, env, case, "noop")
    assert changed == 0
    older, updated = "2026-01-01T00:00:00Z", "2026-11-29T11:00:00Z"
    with sqlite3.connect(source) as db:
        db.execute("""
            UPDATE orchestration_v2_projection_turn_items SET updated_at=?,payload_json=?
            WHERE turn_item_id='item-0'
        """, (updated, tool_payload(0, older, updated, "edited synthetic content")))
    changed, edit_seconds = run_import(command, env, case, "edit")
    assert changed == 1
    verify(case, expected, expected + 1)
    (out / "results.json").write_text(json.dumps({
        "cases": results, "noop_seconds": noop_seconds,
        "edit_seconds": edit_seconds, "changed_after_edit": changed,
    }, indent=2))
    print(json.dumps({"verified_kills": len(results), "noop_seconds": noop_seconds,
                      "edit_seconds": edit_seconds}))


if __name__ == "__main__":
    main()
