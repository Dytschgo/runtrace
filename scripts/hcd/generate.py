"""Build the reusable scale fixture without opening any installed Runtrace store."""

import argparse
import datetime as dt
import hashlib
from pathlib import Path
import subprocess
import time

import duckdb

from common import (REPOSITORY, ZSTD_LEVEL, config, executable, iso, isolated_env,
                    read_json, scratch, sql_string, store_path, utcnow, write_json)


DATABASE = "synthetic.duckdb"
RECORD_SQL = Path(__file__).with_name("records.sql").read_text(encoding="utf-8")
KEYS = {
    "records": "id, generation, instance_id, kind, source_id, project_id, thread_id, occurred_at, "
               "payload_hash, source_updated_at, source_version",
    "events": "event_id, generation",
}
EVENT_SQL = """
SELECT sha256(id || ':' || event_hash) AS event_id, id AS entity_id,
       kind || '.observed' AS event_type, occurred_at, event_at AS received_at,
       event_hash AS payload_hash, instance_id, project_id, thread_id,
       capture_quality, capture_source, source_version, event_at AS source_updated_at,
       thread_no
FROM record_batch r CROSS JOIN LATERAL range(0, r.revisions) AS rev(n)
CROSS JOIN LATERAL (
    SELECT strftime(occurred_at::TIMESTAMPTZ + rev.n * INTERVAL 1 SECOND, '%Y-%m-%dT%H:%M:%S.000Z') AS event_at,
           IF(rev.n = r.revisions - 1, r.payload_hash, sha256(r.payload_hash || ':revision:' || rev.n)) AS event_hash
)
ORDER BY thread_no, occurred_at, entity_id, rev.n
"""


def connect(path, read_only=False):
    return duckdb.connect(str(path), read_only=read_only,
                          config={"threads": "4", "storage_compatibility_version": "v1.2.0",
                                  "TimeZone": "UTC"})


def counts(db):
    tables = db.execute("SELECT table_name FROM information_schema.tables WHERE table_schema='main' "
                        "AND table_type='BASE TABLE' ORDER BY table_name").fetchall()
    hot = {name: db.execute(f'SELECT count(*) FROM "{name}"').fetchone()[0] for name, in tables}
    cold = {name: {"segments": 0, "rows": 0} for name in ("records", "events", "quota_samples", "quota_events")}
    for name, rows, segments in db.execute("SELECT table_name, sum(row_count), count(*) FROM cold_segments "
                                          "GROUP BY table_name").fetchall():
        cold[name] = {"segments": segments, "rows": rows}
    kinds = dict(db.execute("SELECT kind, count(*) FROM (SELECT kind FROM records UNION ALL "
                            "SELECT kind FROM cold_record_keys) GROUP BY kind ORDER BY kind").fetchall())
    names = {"records": "cold_record_keys", "events": "cold_event_keys",
             "quota_samples": "cold_quota_sample_keys", "quota_events": "cold_quota_event_keys"}
    for name, index in names.items():
        if cold[name]["rows"] != hot[index]:
            raise RuntimeError(f"{name} manifest and cold key counts disagree")
    return {"native_tables": hot, "cold_tables": cold, "record_kinds": kinds,
            "logical_tables": {name: hot[name] + info["rows"] for name, info in cold.items()}}


def metadata(db, as_of):
    db.execute("""
        INSERT INTO records BY NAME
        WITH entities AS (
            SELECT 'instance' kind, 'synthetic' source_id, '' project_id,
                   json_object('display_name', 'Synthetic workstation') data
            UNION ALL
            SELECT 'project', 'project-' || i, 'project-' || i,
                   json_object('name', 'Synthetic project ' || i, 't3_project_id', 'project-' || i)
            FROM range(getvariable('projects')::BIGINT) AS p(i)
        )
        SELECT sha256('synthetic' || chr(0) || kind || chr(0) || source_id) AS id,
               kind, 'synthetic' AS instance_id, source_id, project_id, '' AS thread_id, '' AS run_id,
               ? AS occurred_at, occurred_at AS source_updated_at, 'partial' AS capture_quality,
               't3_sqlite_v2' AS capture_source, 'v2' AS source_version, occurred_at AS captured_at,
               sha256(data::VARCHAR) AS payload_hash, data, length(data::VARCHAR) AS json_characters,
               3 AS facts_version, 2 AS search_version, data::VARCHAR AS preview_doc
        FROM entities
    """, [as_of])
    db.execute("INSERT INTO events SELECT sha256(id || ':' || payload_hash), id, kind || '.observed', "
               "occurred_at, captured_at, payload_hash, instance_id, project_id, thread_id, "
               "capture_quality, capture_source, source_version, source_updated_at FROM records")


def quota(db, threads):
    intervals = min(120 * 48, threads * 2)
    db.execute("""
        INSERT INTO quota_samples
        WITH samples AS (
            SELECT provider, window_kind, minutes, i, getvariable('epoch') - (i + 1) * 1800 AS sampled
            FROM (VALUES ('openai'), ('anthropic'), ('xai')) p(provider)
            CROSS JOIN (VALUES ('five_hour', 300), ('weekly', 10080)) w(window_kind, minutes)
            CROSS JOIN range(?) AS intervals(i)
        )
        SELECT provider, window_kind, strftime(to_timestamp(sampled), '%Y-%m-%dT%H:%M:%S.000Z'),
               round(95.0 * (sampled % (minutes * 60)) / (minutes * 60), 2),
               strftime(to_timestamp((sampled // (minutes * 60) + 1) * (minutes * 60)), '%Y-%m-%dT%H:%M:%S.000Z'),
               minutes, 'synthetic', 'synthetic'
        FROM samples
    """, [intervals])
    db.execute("INSERT INTO quota_events SELECT provider, 'limit_hit', sampled_at, window_kind, reset_at, source "
               "FROM quota_samples WHERE used_percent >= 88 AND window_kind='five_hour' "
               "AND substr(sampled_at, 12, 2) IN ('09', '14', '19')")


def bulk_cold(db, directory, table, source, threads_per_file, first, as_of, generation):
    part = f"thread_no // {threads_per_file}"
    batch_dir = directory / "archive" / f"{table}-{first:06}"
    columns = "thread_no, revisions" if table == "records" else "thread_no"
    # One writer gives exactly one immutable file per partition.
    db.execute("SET threads=1")
    try:
        db.execute(f"COPY (SELECT * EXCLUDE ({columns}), {part} AS segment FROM {source}) "
                   f"TO {sql_string(batch_dir.as_posix())} (FORMAT PARQUET, COMPRESSION ZSTD, "
                   f"COMPRESSION_LEVEL {ZSTD_LEVEL}, ROW_GROUP_SIZE 2048, PARTITION_BY (segment))")
    finally:
        db.execute("SET threads=4")
    file_map = {int(folder.name.removeprefix("segment=")): list(folder.glob("*.parquet"))
                for folder in batch_dir.glob("segment=*")}
    group_sizes = db.execute(f"SELECT {part}, count(*) FROM {source} GROUP BY 1 ORDER BY 1").fetchall()
    if set(file_map) != {segment for segment, _ in group_sizes} or any(len(files) != 1 for files in file_map.values()):
        raise RuntimeError(f"Unexpected Parquet partitions in {batch_dir}")
    entries = []
    mapping = []
    for segment, size in group_sizes:
        generation += 1
        path, = file_map[segment]
        with path.open("rb") as stream:
            checksum = hashlib.file_digest(stream, "sha256").hexdigest()
        entries.append((generation, table, path.as_posix(), size, checksum, as_of))
        mapping.append((segment, generation))
    db.execute("CREATE OR REPLACE TEMP TABLE segment_map(segment BIGINT, generation BIGINT)")
    db.execute("INSERT INTO segment_map SELECT unnest(?), unnest(?)", list(zip(*mapping)))
    db.execute("INSERT INTO cold_segments SELECT unnest(?), unnest(?), unnest(?), unnest(?), unnest(?), unnest(?)",
               list(zip(*entries)))
    key_table = "cold_record_keys" if table == "records" else "cold_event_keys"
    db.execute(f"INSERT INTO {key_table} SELECT {KEYS[table]} FROM {source} "
               f"JOIN segment_map ON {part}=segment")
    return generation


def populate(args, directory):
    started = time.perf_counter()
    as_of = args.as_of or utcnow().replace(microsecond=0)
    as_of_text = iso(as_of)
    projects = min(160, args.threads - 1)
    cold_threads = args.threads * 3 // 4
    native_threads = min(500, max(1, cold_threads // 10))
    generation = 0
    directory.mkdir()
    (directory / "archive").mkdir()
    with connect(directory / DATABASE) as db:
        for path in sorted((REPOSITORY / "migrations").glob("*.sql")):
            db.execute(path.read_text(encoding="utf-8-sig"))
            db.execute("INSERT INTO schema_migrations VALUES (?, ?)", [int(path.name.split("_")[0]), as_of_text])
        for name, value in {"seed": args.seed, "projects": projects, "threads": args.threads,
                            "cold_threads": cold_threads, "epoch": round(as_of.timestamp())}.items():
            db.execute(f"SET VARIABLE {name} = {value}")
        metadata(db, as_of_text)
        quota(db, args.threads)
        # Align batch boundaries to the Parquet partition sizes. Keep a small
        # cohort native so `archive compact` exercises the same schema and keys.
        boundaries = sorted({0, native_threads, cold_threads, args.threads, *range(4800, args.threads, 4800)})
        for first, last in zip(boundaries, boundaries[1:]):
            db.execute(f"SET VARIABLE first={first}; SET VARIABLE last={last}")
            db.execute("CREATE OR REPLACE TEMP TABLE record_batch AS " + RECORD_SQL)
            db.execute("CREATE OR REPLACE TEMP TABLE event_batch AS " + EVENT_SQL)
            if native_threads <= first < cold_threads:
                generation = bulk_cold(db, directory, "records", "record_batch", 100, first, as_of_text, generation)
                generation = bulk_cold(db, directory, "events", "event_batch", 160, first, as_of_text, generation)
            else:
                db.execute("INSERT INTO records BY NAME SELECT * EXCLUDE (thread_no, revisions) FROM record_batch")
                db.execute("INSERT INTO events BY NAME SELECT * EXCLUDE (thread_no) FROM event_batch")
            print(f"Generated {last}/{args.threads} threads", flush=True)
        db.execute("CHECKPOINT")
        inventory = counts(db)
    expected = args.threads * 100
    if inventory["logical_tables"]["events"] != expected:
        raise RuntimeError(f"Expected {expected} logical events, got {inventory}")
    write_json(directory / "fixture.json", {
        "seed": args.seed, "as_of": as_of_text, "threads": args.threads, "projects": projects,
        "cold_threads": cold_threads, "native_eviction_threads": native_threads,
        "duckdb_python_version": duckdb.__version__, "bulk_seconds": time.perf_counter() - started,
        "native_compaction": None, "inventory": inventory,
    })


def seed_collector_metadata(db, as_of):
    # The importer stores one revision for each source entity it has seen.
    # Prompts and answers both come from the message projection.
    db.execute("""
        INSERT INTO source_revisions
        SELECT instance_id, if(kind IN ('prompt', 'answer'), 'message', kind), source_id, payload_hash
        FROM (SELECT instance_id, kind, source_id, payload_hash FROM records
              UNION ALL SELECT instance_id, kind, source_id, payload_hash FROM cold_record_keys)
        WHERE kind <> 'instance'
    """)
    db.execute("INSERT INTO checkpoints VALUES ('synthetic', ?, ?)", [as_of, as_of])
    db.execute("INSERT INTO project_sync_checkpoints SELECT instance_id, source_id, ?, ? "
               "FROM records WHERE kind='project'", [as_of, as_of])


def compact(args, root, directory):
    fixture = read_json(directory / "fixture.json")
    if fixture["native_compaction"] is not None:
        raise RuntimeError("Fixture already compacted")
    path = config(directory, 4419, collect=False)
    env = dict(isolated_env(directory), RUNTRACE_NOW=fixture["as_of"])
    exe = executable(root, args.exe)
    started = time.perf_counter()
    with (directory / "compact.log").open("wb") as log:
        subprocess.run([str(exe), "--config", str(path), "archive", "compact"], cwd=directory,
                       env=env, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=1800)
    with connect(directory / DATABASE) as db:
        db.execute("BEGIN")
        seed_collector_metadata(db, fixture["as_of"])
        after = counts(db)
        if after["logical_tables"] != fixture["inventory"]["logical_tables"]:
            raise RuntimeError("Eviction changed logical row counts")
        if after["cold_tables"]["events"]["rows"] != fixture["cold_threads"] * 100 - min(
                fixture["cold_threads"], fixture["projects"] + 1):
            raise RuntimeError("Unexpected post-compaction cold event count")
        db.execute("COMMIT; CHECKPOINT")
    fixture["inventory"] = after
    fixture["native_compaction"] = {"seconds": time.perf_counter() - started}
    write_json(directory / "fixture.json", fixture)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    generate = commands.add_parser("populate")
    generate.add_argument("--seed", type=int, default=20261129)
    generate.add_argument("--as-of", type=dt.datetime.fromisoformat)
    commands.add_parser("compact").add_argument("--exe", type=Path)
    for command in commands.choices.values():
        command.add_argument("--threads", type=int, default=100_000)
    args = parser.parse_args()
    if args.threads < 20:
        parser.error("--threads must be at least 20")
    if args.command == "populate" and (not 0 <= args.seed < 2**31 or
            (args.as_of is not None and args.as_of.utcoffset() is None)):
        parser.error("--seed must be a nonnegative 32-bit integer and --as-of must include a timezone")
    root = scratch()
    directory = store_path(root, args.threads)
    if args.command == "populate":
        populate(args, directory)
    else:
        compact(args, root, directory)
    print(directory / "fixture.json")


if __name__ == "__main__":
    main()
