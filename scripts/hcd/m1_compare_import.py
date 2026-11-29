"""Compare two completed M1 stores. Requires the DuckDB Python package.

Only counts and hashes are emitted. Each Parquet manifest is checked before
its physical filenames, generations, and batch boundaries are normalized.
"""

import argparse
import hashlib
import json
from pathlib import Path
import tempfile

import duckdb


WALL_CLOCK = {
    "records": {"captured_at"},
    "events": {"received_at"},
    "checkpoints": {"last_successful_sync_at"},
    "project_sync_checkpoints": {"last_successful_sync_at"},
    "schema_migrations": {"applied_at"},
}
COLD_KEYS = {
    "records": ("cold_record_keys", ["id"]),
    "events": ("cold_event_keys", ["event_id"]),
    "quota_samples": ("cold_quota_sample_keys", ["provider", "window_kind", "sampled_at"]),
    "quota_events": ("cold_quota_event_keys", ["provider", "kind", "happened_at"]),
}


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def row_hashes(db, sql, parameters=(), *, ordered=True):
    order = " ORDER BY h" if ordered else ""
    rows = db.execute(f"SELECT sha256(to_json(row)) AS h FROM ({sql}) row{order}", parameters)
    while batch := rows.fetchmany(4096):
        for (row_hash,) in batch:
            yield bytes.fromhex(row_hash)


def digest(hashes):
    sha = hashlib.sha256()
    count = 0
    for row_hash in hashes:
        count += 1
        sha.update(row_hash)
    return {"count": count, "sha256": sha.hexdigest()}


def hot_hashes(db, table, projection):
    """Bound JSON serialization for wide text records before hashing them."""
    first, last = db.execute(f"SELECT min(rowid),max(rowid) FROM {ident(table)}").fetchone()
    if first is None:
        return
    for lower in range(first, last + 1, 128):
        yield from row_hashes(db, f"SELECT {projection} FROM {ident(table)} WHERE rowid BETWEEN ? AND ?",
                              [lower, min(last, lower + 127)], ordered=False)


def describe(path, logical=False):
    scratch = tempfile.TemporaryDirectory(prefix="m1-compare-")
    db = duckdb.connect(str(path), read_only=True, config={
        "memory_limit": "512MB", "threads": "1", "preserve_insertion_order": False,
        "temp_directory": scratch.name,
    })
    try:
        tables = db.execute("SELECT table_name FROM information_schema.tables WHERE table_schema='main'").fetchall()
        result = {}
        for (table,) in tables:
            if table == "cold_segments" or (logical and table == "archive_file_cleanup"):
                continue
            if logical and table in COLD_KEYS:
                continue
            projection = "*"
            excluded = WALL_CLOCK.get(table, set())
            if table in {name for name, _ in COLD_KEYS.values()}:
                excluded = {"generation"}
            if excluded:
                projection += " EXCLUDE(" + ",".join(sorted(excluded)) + ")"
            if table == "settings":
                # Duration and progress timestamps are wall-clock observations.
                result[table] = digest(row_hashes(db, """
                    SELECT key, CASE
                        WHEN starts_with(key, 'collector_progress:') THEN
                            json_merge_patch(value::JSON, '{"finished_at":null,"started_at":null,"last_committed_at":null}')::VARCHAR
                        WHEN starts_with(key, 'import_report:') THEN
                            json_merge_patch(value::JSON, '{"duration_ms":null}')::VARCHAR
                        ELSE value END AS value
                    FROM settings
                """))
            else:
                result[table] = digest(row_hashes(db, f"SELECT {projection} FROM {ident(table)}"))
        manifest = db.execute("""
            SELECT table_name, generation, path, row_count, sha256
            FROM cold_segments ORDER BY table_name, generation
        """).fetchall()
        if any(entry[0] not in COLD_KEYS for entry in manifest):
            raise ValueError("Unexpected cold segment table")
        totals = {}
        for table, (index, keys) in COLD_KEYS.items():
            files = []
            generations = []
            total = 0
            for name, generation, file, rows, checksum in manifest:
                if name != table:
                    continue
                with Path(file).open("rb") as segment:
                    if hashlib.file_digest(segment, "sha256").hexdigest() != checksum:
                        raise ValueError("Cold segment checksum mismatch")
                if db.execute("SELECT count(*) FROM read_parquet(?)", [file]).fetchone()[0] != rows:
                    raise ValueError("Cold segment row count mismatch")
                files.append(file)
                generations.append(generation)
                total += rows
            totals[table] = total
            if not files and result[index]["count"]:
                raise ValueError("Cold index exists without Parquet")
            if logical:
                cols = [name for (name,) in db.execute("""
                    SELECT column_name FROM information_schema.columns
                    WHERE table_schema='main' AND table_name=? ORDER BY ordinal_position
                """, [table]).fetchall() if name not in WALL_CLOCK.get(table, set())]
                hashes = list(hot_hashes(db, table, ','.join(map(ident, cols))))
                same_index = " AND ".join(f"k.{ident(k)}=p.{ident(k)}" for k in keys)
                same_hot = " AND ".join(f"h.{ident(k)}=p.{ident(k)}" for k in keys)
                projection = ",".join(
                    "CAST(p.data AS JSON) AS data" if table == "records" and col == "data"
                    else f"k.{ident(col)}" if table == "records" and col in {"source_updated_at", "source_version"}
                    else f"p.{ident(col)}" for col in cols
                )
                for file, generation in zip(files, generations, strict=True):
                    hashes.extend(row_hashes(db, f"""
                        SELECT {projection} FROM read_parquet(?, hive_partitioning=false) p
                        JOIN {ident(index)} k ON {same_index} AND k.generation=?
                        WHERE NOT EXISTS(SELECT 1 FROM {ident(table)} h WHERE {same_hot})
                    """, [file, generation], ordered=False))
                result[table] = digest(sorted(hashes))
            if not files:
                continue
            key_cols = ",".join(map(ident, keys))
            sql = """
                SELECT p.* EXCLUDE(filename), m.generation
                FROM read_parquet(?, filename=true, hive_partitioning=false) p
                JOIN (SELECT unnest(?) AS filename, unnest(?) AS generation) m USING (filename)
            """
            args = [files, files, generations]
            mismatch = db.execute(f"""
                WITH expected AS (SELECT {key_cols}, max(generation) AS generation
                    FROM ({sql}) GROUP BY {key_cols}),
                actual AS (SELECT {key_cols}, generation FROM {ident(index)})
                SELECT EXISTS((SELECT * FROM expected EXCEPT ALL SELECT * FROM actual)
                    UNION ALL (SELECT * FROM actual EXCEPT ALL SELECT * FROM expected))
            """, args).fetchone()[0]
            if mismatch:
                raise ValueError("Cold index membership mismatch")
            if logical:
                continue
            excluded = WALL_CLOCK.get(table, set())
            projection = "*"
            if excluded:
                projection += " EXCLUDE(" + ",".join(sorted(excluded)) + ")"
            # Scan one file at a time. Only fixed-size hashes survive the
            # scan, so large JSON payloads stay within the segment bound.
            hashes = sorted(
                row_hash for file in files
                for row_hash in row_hashes(
                    db, f"SELECT {projection} FROM read_parquet(?, hive_partitioning=false)",
                    [file], ordered=False
                )
            )
            result[f"{table}_cold"] = digest(hashes)
        if logical:
            for index, _ in COLD_KEYS.values():
                del result[index]
        else:
            result["cold_segments"] = totals
        return result
    finally:
        db.close()
        scratch.cleanup()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--logical", action="store_true",
                        help="compare logical rows across hot and cold storage after verifying the cold manifest")
    a = parser.parse_args()
    baseline, candidate = describe(a.baseline, a.logical), describe(a.candidate, a.logical)
    differing = sorted(name for name in baseline.keys() | candidate.keys()
                       if baseline.get(name) != candidate.get(name))
    print(json.dumps({"equivalent": not differing, "differing_tables": differing,
                      "baseline": baseline, "candidate": candidate}, indent=2))
    raise SystemExit(bool(differing))


if __name__ == "__main__":
    main()
