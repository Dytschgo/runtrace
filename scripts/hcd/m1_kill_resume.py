"""Hard-kill a first import and verify durable resume."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import time
import zlib

import duckdb
from m1_compare_import import describe


def tool_payload(index, occurred, updated, output):
    return json.dumps(dict(
        id=f"item-{index}", threadId="t", runId="r", type="command_execution",
        status="completed", updatedAt=updated, startedAt=occurred, completedAt=occurred,
        output=output,
    ))


def create_source(path, count, indexed_tools=0):
    older = "2026-01-01T00:00:00Z"
    recent = "2026-11-28T00:00:00Z"

    def tool_rows():
        for i in range(count):
            date = recent if i < indexed_tools or i == count - 1 else older
            output = "synthetic text " * 60
            if i < indexed_tools:
                output += " ".join(f"word{i:04}part{j:02}" for j in range(32))
            yield f"item-{i}", date, tool_payload(i, date, date, output)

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
        """, tool_rows())


def run_import(command, env, case, label, timeout=180):
    start = time.perf_counter()
    with (case / f"{label}.stderr.log").open("w") as stderr:
        proc = subprocess.run(command, env=env, cwd=case, capture_output=False,
                              stdout=subprocess.PIPE, stderr=stderr, text=True, timeout=timeout)
    proc.check_returncode()
    report = json.loads(proc.stdout)
    assert not report["partial_sync"], f"{label} had a partial sync; see {case}"
    return report["changed"], round(time.perf_counter() - start, 3)


def kill_import(command, env, case, target, *, attempt=1, timeout=120):
    previous = {path.name.removesuffix(".tmp") for path in (case / "archive").glob("cold-*")}
    log = case / f"killed-{attempt:02}.stderr.log"
    if target == "postings":
        env = dict(env, RUST_LOG="runtrace_import_profile=trace")
    with log.open("w") as stderr, log.open(encoding="utf-8", errors="replace") as progress:
        proc = subprocess.Popen(command, env=env, cwd=case, stdout=subprocess.DEVNULL, stderr=stderr)
        deadline = time.perf_counter() + timeout
        observed = None
        posting_stage = None
        try:
            while proc.poll() is None and time.perf_counter() < deadline:
                files = {path.name for path in (case / "archive").glob("cold-*")
                         if path.name.removesuffix(".tmp") not in previous}
                staged = sum(name.endswith(".tmp") for name in files)
                published = len(files) - staged
                if target == "postings":
                    for line in progress:
                        if "initial_posting_build_started" in line:
                            posting_stage = "build"
                        elif "initial_posting_append_started" in line:
                            posting_stage = "append"
                        elif "initial_posting_runs" in line or "initial_posting_append" in line:
                            posting_stage = None
                hit = {
                    "staged": staged or published,
                    "published": published,
                    "later_batch": published >= 3,
                    "postings": posting_stage is not None,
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
    return (*observed, posting_stage)


def setup(case, source, template, exe):
    case.mkdir()
    config = template.replace('"./data/t3-usage.duckdb"', json.dumps(str(case / "usage.duckdb")))
    config = config.replace('"./data/archive"', json.dumps(str(case / "archive")))
    config = config.replace('sqlite_path = ""', f"sqlite_path = {json.dumps(str(source))}")
    config_path = case / "config.toml"
    config_path.write_text(config)
    return [str(exe.resolve()), "--config", str(config_path), "import", "--all"]


def full_history(args, out, template, env):
    case = out / "store"
    command = setup(case, args.source.resolve(), template, args.exe)
    if args.readers is not None:
        command += ["--immutable-source-readers", str(args.readers)]
    results = {"cases": []}
    result_path = out / "results.json"
    for i in range(args.kills):
        target = kill_target(args, i)
        staged, published, posting_stage = kill_import(command, env, case, target, attempt=i + 1, timeout=args.timeout)
        results["cases"].append(dict(kill_target=target, posting_stage=posting_stage,
                                    staged_files=staged, published_files=published))
        result_path.write_text(json.dumps(results, indent=2))
    changed, seconds = run_import(command, env, case, "resume", timeout=args.timeout)
    results.update(resume_changed=changed, resume_seconds=seconds)
    result_path.write_text(json.dumps(results, indent=2))
    expected = describe(args.expect, logical=True)
    actual = describe(case / "usage.duckdb", logical=True)
    tables = ("records", "events", "source_revisions", "checkpoints", "project_sync_checkpoints")
    results["digests"] = {name: {"expected": expected[name], "actual": actual[name]} for name in tables}
    with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
        paths = {Path(path).resolve() for (path,) in db.execute("SELECT path FROM cold_segments").fetchall()}
        results["orphans"] = len({path.resolve() for path in (case / "archive").glob("cold-*")} - paths)
        cleanup = db.execute("SELECT path FROM archive_file_cleanup").fetchall()
        # Windows keeps ownership entries after unlink in case a power cut restores a name.
        results["retained_cleanup_records"] = len(cleanup)
        results["pending_cleanup"] = sum(
            os.path.lexists(path) or os.path.lexists(f"{path}.tmp") for (path,) in cleanup
        )
        for hot, cold, key in (("records", "cold_record_keys", "id"), ("events", "cold_event_keys", "event_id")):
            results[f"{hot}_duplicates"] = db.execute(f"""
                SELECT count(*) - count(DISTINCT {key})
                FROM (SELECT {key} FROM {hot} UNION ALL SELECT {key} FROM {cold})
            """).fetchone()[0]
    result_path.write_text(json.dumps(results, indent=2))
    assert all(expected[name] == actual[name] for name in tables), "Resumed logical digests differ"
    for label in ("orphans", "pending_cleanup", "records_duplicates", "events_duplicates"):
        assert results[label] == 0, f"Unexpected {label}"
    changed, noop_seconds = run_import(command, env, case, "noop", timeout=args.timeout)
    assert changed == 0
    results.update(noop_seconds=noop_seconds)
    result_path.write_text(json.dumps(results, indent=2))
    print(json.dumps({"verified_kills": args.kills, "resume_seconds": seconds, "noop_seconds": noop_seconds}))


def verify(case, expected, expected_events, *, allow_record_replacements=False):
    with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
        for hot, cold, key, rows in [
            ("records", "cold_record_keys", "id", expected),
            ("events", "cold_event_keys", "event_id", expected_events),
        ]:
            visible = ""
            if allow_record_replacements and hot == "records":
                visible = "WHERE NOT EXISTS (SELECT 1 FROM records h WHERE h.id=c.id)"
            count, unique = db.execute(f"""
                SELECT count(*), count(DISTINCT {key})
                FROM (SELECT {key} FROM {hot} UNION ALL SELECT c.{key} FROM {cold} c {visible})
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


def register_posting_reader(db):
    def decode(blob):
        size, = struct.unpack_from("<I", blob)
        data = zlib.decompress(blob[4:])
        assert len(data) == size
        groups = []
        offset = 0
        while offset < size:
            term_bytes, count = struct.unpack_from("<IH", data, offset)
            offset += 6
            token = data[offset:offset + term_bytes].decode("ascii")
            offset += term_bytes
            ordinals = struct.unpack_from(f"<{count}H", data, offset)
            offset += count * 2
            groups.append({"token": token, "ordinals": list(ordinals)})
        return groups

    group = duckdb.struct_type({"token": duckdb.sqltypes.VARCHAR,
                               "ordinals": duckdb.list_type(duckdb.sqltypes.USMALLINT)})
    db.create_function("m1_decode_postings", decode, [duckdb.sqltypes.BLOB], duckdb.list_type(group))


def posting_memberships_sql(segment_filter="true"):
    return f"""
        SELECT bucket,token,instance_id,project_id,model,provider_family,kind,doc.at_us,doc.id
        FROM (SELECT * EXCLUDE(documents),unnest(documents) doc FROM analytics_search_postings)
        UNION ALL
        SELECT p.bucket,p.token,d.instance_id,d.project_id,d.model,d.provider_family,d.kind,d.at_us,d.id
        FROM (
            SELECT bucket,segment,entry.token AS token,unnest(entry.ordinals) AS ordinal
            FROM (SELECT bucket,segment,unnest(m1_decode_postings(postings)) AS entry
                  FROM analytics_import_search_postings WHERE {segment_filter})
        ) p
        JOIN (SELECT * FROM analytics_import_search_documents WHERE {segment_filter}) d
        USING (segment,ordinal)
    """


def verify_postings(db):
    register_posting_reader(db)
    expected = """
        SELECT bucket,token,instance_id,project_id,model,provider_family,kind,at_us,id
        FROM (SELECT *,unnest(list_distinct(regexp_extract_all(search_text,'[a-z0-9]+'))) token
              FROM analytics_records)
    """
    diff, rows = db.execute(f"""
        WITH expected AS ({expected}), actual AS ({posting_memberships_sql()})
        SELECT (SELECT count(*) FROM ((FROM expected EXCEPT ALL FROM actual)
                                     UNION ALL (FROM actual EXCEPT ALL FROM expected))),
               (SELECT count(*) FROM actual)
    """).fetchone()
    assert rows > 0 and diff == 0, "Posting memberships differ after recovery"
    return rows


def kill_target(args, index):
    targets = ("staged", "published", "later_batch")
    if args.during_postings:
        targets += ("postings",)
    return targets[index % len(targets)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--kills", type=int, default=20)
    parser.add_argument("--source", type=Path, help="frozen source for repeated kills against one store")
    parser.add_argument("--expect", type=Path, help="completed store to compare with the resumed full history")
    parser.add_argument("--readers", type=int, help="explicit frozen-source reader override")
    parser.add_argument("--timeout", type=float, default=900, help="full-history timeout per attempt")
    parser.add_argument("--during-postings", action="store_true", help="also kill during a streamed posting run")
    args = parser.parse_args()
    if bool(args.source) != bool(args.expect) or args.kills < 1:
        parser.error("supply --source and --expect together; --kills must be positive")
    out = args.out.resolve()
    out.mkdir(parents=True)
    template = (Path(__file__).resolve().parents[2] / "config/default.toml").read_text()
    env = dict(os.environ, RUST_LOG="off", RUNTRACE_TEST_FIXTURES="1", RUNTRACE_NOW="2026-11-29T12:00:00Z",
               RUNTRACE_REQUEST_USAGE_ROOT=str(out / "empty-agent-logs"))
    for override in ("RUNTRACE_DB", "RUNTRACE_SOURCE", "T3UI_DB", "T3UI_SOURCE"):
        env.pop(override, None)
    if args.source:
        full_history(args, out, template, env)
        return
    source = out / "synthetic.sqlite"
    count = 5000
    expected = count + 4
    # Keep enough content inside the retention window to catch the posting
    # worker while it is active, without holding it open with a test delay.
    create_source(source, count, indexed_tools=1024 if args.during_postings else 0)
    results = []
    for i in range(args.kills):
        case = out / f"case-{i + 1:02}"
        command = setup(case, source, template, args.exe)
        target = kill_target(args, i)
        staged, published, posting_stage = kill_import(command, env, case, target)
        changed, seconds = run_import(command, env, case, "resume")
        assert 0 < changed <= expected
        if target == "later_batch":
            assert changed < expected, "Later kill did not resume a committed prefix"
        files = verify(case, expected, expected)
        with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
            assert db.execute(
                "SELECT count(*) FROM analytics_records WHERE kind='tool' AND source_id=?",
                [f"item-{count - 1}"],
            ).fetchall()[0][0] == 1
            posting_memberships = verify_postings(db) if args.during_postings else None
        results.append(dict(kill_target=target, staged_files=staged, published_files=published,
                            posting_stage=posting_stage, posting_memberships=posting_memberships,
                            committed_before_kill=expected - changed, resume_seconds=seconds,
                            verified_files=files))
        (out / "results.json").write_text(json.dumps({"cases": results}, indent=2))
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
    verify(case, expected, expected + 1, allow_record_replacements=True)
    if args.during_postings:
        with duckdb.connect(str(case / "usage.duckdb"), read_only=True) as db:
            verify_postings(db)
    (out / "results.json").write_text(json.dumps({
        "cases": results, "noop_seconds": noop_seconds,
        "edit_seconds": edit_seconds, "changed_after_edit": changed,
    }, indent=2))
    print(json.dumps({"verified_kills": len(results), "noop_seconds": noop_seconds,
                      "edit_seconds": edit_seconds}))


if __name__ == "__main__":
    main()
