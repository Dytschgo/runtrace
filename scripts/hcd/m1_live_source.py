"""Append synthetic T3 rows during a real first import, then check catch-up."""
import argparse
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time
import uuid

import duckdb
from m1_kill_resume import run_import, setup


def append_run(db, prefix, date):
    project, thread, run = (f"{prefix}-{kind}" for kind in ("project", "thread", "run"))
    db.execute("""
        INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at)
        VALUES (?,'Synthetic','','[]',?,?)
    """, (project, date, date))
    db.execute("""
        INSERT INTO orchestration_v2_projection_threads(
            thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
        VALUES (?,?,'Synthetic','codex','default','default',?,?,?)
    """, (thread, project, date, date, json.dumps(dict(
        id=thread, projectId=project, title="Synthetic", createdAt=date, updatedAt=date,
    ))))
    db.execute("""
        INSERT INTO orchestration_v2_projection_runs(
            run_id,thread_id,ordinal,provider,status,requested_at,completed_at,payload_json)
        VALUES (?,?,1,'codex','completed',?,?,?)
    """, (run, thread, date, date, json.dumps(dict(
        id=run, threadId=thread, ordinal=1, status="completed",
        requestedAt=date, updatedAt=date, completedAt=date,
    ))))
    return thread, run


def append_tools(db, thread, run, prefix, date, batch):
    rows = []
    for i in range(32):
        key = f"{prefix}-tool-{batch}-{i}"
        payload = json.dumps(dict(
            id=key, threadId=thread, runId=run, type="command_execution", status="completed",
            startedAt=date, updatedAt=date, completedAt=date, output="Synthetic WAL append",
        ))
        rows.append((key, thread, run, batch * 32 + i, date, payload))
    db.executemany("""
        INSERT INTO orchestration_v2_projection_turn_items(
            turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
        VALUES (?,?,?,?,'command_execution','completed',?,?)
    """, rows)


def imported_tools(store, prefix):
    with duckdb.connect(str(store), read_only=True) as db:
        query = """
            SELECT source_id,source_updated_at FROM {} WHERE kind='tool' AND starts_with(source_id,?)
        """
        physical = db.execute(
            f"{query.format('records')} UNION ALL {query.format('cold_record_keys')} ORDER BY 1",
            [prefix, prefix],
        ).fetchall()
        indexed = db.execute(query.format("analytics_records") + " ORDER BY 1", [prefix]).fetchall()
        assert physical == indexed, "Search read model and logical records disagree"
        return physical


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--source", required=True, type=Path, help="checkpointed input to copy")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--timeout", type=float, default=900)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True)
    source = out / "live.sqlite"
    shutil.copyfile(args.source, source)
    template = (Path(__file__).resolve().parents[2] / "config/default.toml").read_text()
    case = out / "store"
    command = setup(case, source, template, args.exe)
    empty_sessions = out / "empty-agent-logs"
    empty_sessions.mkdir()
    env = dict(os.environ, RUST_LOG="off", RUNTRACE_TEST_FIXTURES="1", RUNTRACE_REQUEST_USAGE_ROOT=str(empty_sessions))
    for override in ("RUNTRACE_DB", "RUNTRACE_SOURCE", "T3UI_DB", "T3UI_SOURCE"):
        env.pop(override, None)
    date = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    prefix = f"m1-wal-{uuid.uuid4()}"

    with sqlite3.connect(source, timeout=5) as writer:
        assert writer.execute("PRAGMA journal_mode=WAL").fetchone()[0] == "wal"
        before_thread, before_run = append_run(writer, f"{prefix}-before", date)
        writer.commit()
        with (
            tempfile.TemporaryFile(mode="w+t", encoding="utf-8", dir=case) as output,
            (case / "first.stderr.log").open("w") as errors,
        ):
            start = time.perf_counter()
            with subprocess.Popen(command, cwd=case, env=env, stdout=output, stderr=errors) as proc:
                deadline = start + args.timeout
                commits = 0
                try:
                    while proc.poll() is None and time.perf_counter() < deadline:
                        if next((case / "archive").glob("cold-*.parquet"), None):
                            break
                        time.sleep(0.05)
                    assert proc.poll() is None and time.perf_counter() < deadline, "No initial publication"
                    after_thread, after_run = append_run(writer, f"{prefix}-after", date)
                    for batch in range(6):
                        assert proc.poll() is None, "First import completed before the live writes"
                        append_tools(writer, before_thread, before_run, prefix, date, 2 * batch)
                        append_tools(writer, after_thread, after_run, prefix, date, 2 * batch + 1)
                        writer.commit()
                        commits += 1
                        time.sleep(0.25)
                    assert proc.wait(timeout=max(1, deadline - time.perf_counter())) == 0
                finally:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
            first_seconds = time.perf_counter() - start
            output.seek(0)
            first = json.load(output)
            assert not any(first.get(key) for key in ("partial_sync", "paused", "deferred"))
        expected = writer.execute("""
            SELECT turn_item_id,updated_at FROM orchestration_v2_projection_turn_items
            WHERE turn_item_id GLOB ? ORDER BY 1
        """, (prefix + "*",)).fetchall()
    store = case / "usage.duckdb"
    assert imported_tools(store, prefix) == [], "Initial import read rows beyond the pinned snapshot"
    changed, catch_up_seconds = run_import(command, env, case, "catch-up", timeout=args.timeout)
    assert imported_tools(store, prefix) == expected, "Follow-up import differs from the source"
    noop, noop_seconds = run_import(command, env, case, "noop", timeout=args.timeout)
    assert noop == 0, "Unchanged source produced another observation"
    result = dict(
        first_seconds=round(first_seconds, 3), first_records=first["changed"], writer_commits=commits,
        source_rows=len(expected), initial_post_snapshot_rows=0, catch_up_rows=len(expected),
        catch_up_changes=changed, catch_up_seconds=catch_up_seconds, noop_seconds=noop_seconds,
    )
    (out / "live-result.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result))


if __name__ == "__main__":
    main()
