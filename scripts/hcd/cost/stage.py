"""Stage model-turn projections from a frozen T3 SQLite file, without copying content."""

import argparse
import json
from pathlib import Path
import re
import sqlite3

import duckdb


def nonempty(value):
    return value.strip() or None if isinstance(value, str) else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    args = parser.parse_args()
    root = args.out_dir.resolve()
    root.mkdir(parents=True, exist_ok=True)
    dest = root / "store.duckdb"
    aliases = root / "session-links.sqlite"
    if dest.exists() or aliases.exists():
        parser.error("Use a fresh output directory")
    repo = Path(__file__).resolve().parents[3]
    prefix = "orchestration_v2_projection_"
    with sqlite3.connect(args.source.resolve().as_uri() + "?mode=ro&immutable=1", uri=True) as src:
        rows = src.execute(f"""
            SELECT p.rowid,p.thread_id,t.project_id,p.started_at,p.completed_at,p.provider_thread_id,
                json_extract(p.payload_json,'$.model'),json_extract(p.payload_json,'$.turnTokenUsage'),
                CASE WHEN json_extract(p.payload_json,'$.nativeTurnRef.strength')='strong'
                     THEN json_extract(p.payload_json,'$.nativeTurnRef.nativeId') END,
                json_extract(r.payload_json,'$.modelSelection.model'),
                CASE WHEN r.run_id IS NULL THEN json_extract(t.payload_json,'$.modelSelection.model') END,
                coalesce(r.provider_instance_id,pt.provider_instance_id,r.provider,pt.provider),
                CASE WHEN json_extract(p.payload_json,'$.nativeTurnRef.strength')='strong'
                          AND json_extract(p.payload_json,'$.nativeTurnRef.driver')='codex'
                     THEN json_extract(p.payload_json,'$.tokenUsage') END
            FROM {prefix}provider_turns p JOIN {prefix}threads t ON t.thread_id=p.thread_id
            LEFT JOIN {prefix}nodes n ON p.node_id=n.node_id LEFT JOIN {prefix}runs r ON r.run_id=n.run_id
            LEFT JOIN {prefix}provider_threads pt ON pt.provider_thread_id=p.provider_thread_id
            WHERE p.status IN ('completed','failed','interrupted','cancelled','rolled_back')
        """)
        facts = []
        for row_id, thread, project, start, end, native_thread, raw_model, raw_usage, native_turn, requested, fallback, driver, raw_last in rows:
            usage = json.loads(raw_usage) if raw_usage else {}
            resolved = nonempty(raw_model)
            models = usage.get("models")
            if not resolved and isinstance(models, list) and len(models) == 1:
                resolved = nonempty(models[0])
            status = usage.get("usageStatus") if usage.get("usageScope") == "main_agent" else "unavailable"

            def count(key):
                token = usage.get(key)
                return token if status != "unavailable" and type(token) is int and token >= 0 else None

            last = json.loads(raw_last) if raw_last else {}
            last_request = dict(
                input=last.get("inputTokens"), cached=last.get("cachedInputTokens"),
                output=last.get("outputTokens"), reasoning=last.get("reasoningOutputTokens"),
                total=last.get("usedTokens"), at=last.get("updatedAt"),
                multiple_models=isinstance(models, list) and len(models) > 1,
            ) if last else None
            facts.append(dict(
                id=str(row_id), thread=thread, project=project or "", started=start or "", completed=end or "",
                native_thread=native_thread, native_turn=native_turn,
                model=resolved or nonempty(requested) or nonempty(fallback),
                resolved=resolved, driver=driver, status=status,
                input=count("inputTokens"), reads=count("cachedInputTokens"), writes=count("cacheCreationTokens"),
                output=count("outputTokens"), reasoning=count("reasoningTokens"),
                last_request=last_request,
            ))
        with sqlite3.connect(aliases) as links:
            links.execute(f"CREATE TABLE {prefix}provider_threads (thread_id,provider_thread_id,payload_json)")
            links.executemany(f"INSERT INTO {prefix}provider_threads VALUES (?,?,?)", src.execute(f"""
                SELECT thread_id,provider_thread_id,json_object('nativeThreadRef',json_extract(payload_json,'$.nativeThreadRef'))
                FROM {prefix}provider_threads WHERE json_extract(payload_json,'$.nativeThreadRef.strength')='strong'
            """))
    facts_version = int(re.search(r"const FACTS_CURRENT: i32 = (\d+);",
                                  (repo / "crates/core/src/storage.rs").read_text(encoding="utf-8"))[1])
    with duckdb.connect(str(dest)) as db:
        for migration in sorted((repo / "migrations").glob("*.sql")):
            db.execute(migration.read_text(encoding="utf-8"))
        db.execute("""
            WITH stage AS (
                SELECT unnest(from_json(?, '[
                    {"id":"VARCHAR","thread":"VARCHAR","project":"VARCHAR","started":"VARCHAR",
                    "completed":"VARCHAR","native_thread":"VARCHAR","native_turn":"VARCHAR",
                    "model":"VARCHAR","resolved":"VARCHAR",
                    "driver":"VARCHAR","status":"VARCHAR","input":"BIGINT","reads":"BIGINT",
                    "writes":"BIGINT","output":"BIGINT","reasoning":"BIGINT","last_request":"JSON"}
                ]'), recursive := true)
            )
            INSERT INTO records(id,kind,instance_id,source_id,project_id,thread_id,occurred_at,source_updated_at,
                capture_quality,capture_source,source_version,captured_at,payload_hash,data,model,resolved_model,
                agent_provider,input_tokens,cached_input_tokens,cache_write_tokens,output_tokens,reasoning_tokens,
                total_tokens,usage_status,usage_scope,facts_version,preview_doc)
            SELECT sha256(id),'model_turn','frozen',id,project,thread,started,completed,
                'partial','t3_sqlite_v2','frozen-projection',started,sha256(id),doc,model,resolved,driver,input,reads,
                writes,output,reasoning,CASE WHEN status='complete' THEN input+output END,status,'main_agent',?,doc
            FROM (SELECT *,json_object('provider_thread_id',native_thread,'native_turn_id',native_turn,
                'started_at',started,'completed_at',completed,
                'provider',driver,'model',model,'resolved_model',resolved,'usage_status',status,
                'input_tokens',input,'cached_input_tokens',reads,'cache_write_tokens',writes,
                'output_tokens',output,'reasoning_tokens',reasoning,'codex_last_request',last_request) AS doc FROM stage)
        """, [json.dumps(facts), facts_version])
    print(f"Staged {len(facts)} terminal model turns")


if __name__ == "__main__":
    main()
