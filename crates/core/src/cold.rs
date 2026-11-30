//! Registered Parquet segments and transaction-consistent logical reads.
//! Files are immutable. Only a committed manifest makes a file queryable.
use crate::{
    config::Config,
    storage::{Incoming, Store, clock, now, parse_time},
};
use anyhow::{Context, Result, ensure};
use duckdb::{Connection, params};
use serde_json::{Value, json};

mod backup;
mod reader;
pub use backup::make_backup_self_contained;
pub use reader::{ReadSnapshot, read_snapshot};
pub(crate) use reader::{
    RecordScope, backfill_record_bounds, event_count, install_views, latest_cold_record,
    read_selected, read_snapshot_for, record_index_source, source, source_for,
};

#[path = "cold_files.rs"]
mod files;
#[path = "cold_import.rs"]
mod import;
pub(crate) use import::ImportParquet;

#[cfg(test)]
#[path = "cold_crash_tests.rs"]
mod crash_tests;
pub(crate) use files::{
    ArchiveFiles, Publication, archive_directory, recover_archive, recover_files,
};

#[derive(Clone, Copy)]
pub(crate) struct Table {
    pub name: &'static str,
    pub keys: &'static [&'static str],
    age: &'static str,
}
pub(crate) const TABLES: [Table; 4] = [
    Table {
        name: "records",
        keys: &["id"],
        age: "occurred_at",
    },
    Table {
        name: "events",
        keys: &["event_id"],
        age: "occurred_at",
    },
    Table {
        name: "quota_samples",
        keys: &["provider", "window_kind", "sampled_at"],
        age: "sampled_at",
    },
    Table {
        name: "quota_events",
        keys: &["provider", "kind", "happened_at"],
        age: "happened_at",
    },
];
fn table(name: &str) -> Result<Table> {
    TABLES
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| anyhow::anyhow!("Unknown cold table"))
}
fn index(spec: Table) -> &'static str {
    match spec.name {
        "records" => "cold_record_keys",
        "events" => "cold_event_keys",
        "quota_samples" => "cold_quota_sample_keys",
        "quota_events" => "cold_quota_event_keys",
        _ => unreachable!(),
    }
}
fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}
fn ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

pub(crate) fn quoted_catalog(conn: &Connection) -> Result<String> {
    let catalog: String = conn.query_row("SELECT current_database()", [], |row| row.get(0))?;
    Ok(ident(&catalog))
}

/// One multi-file reader keeps the plan independent of segment count.
/// Generation still comes from the reader transaction's committed manifest.
fn raw_segments(files: &[(i64, String)]) -> String {
    if let [(generation, path)] = files {
        return format!(
            "SELECT *, {generation}::BIGINT AS _cold_generation
             FROM read_parquet({},hive_partitioning=false)",
            literal(path)
        );
    }
    let mut paths = Vec::with_capacity(files.len());
    let mut generations = Vec::with_capacity(files.len());
    for (generation, path) in files {
        // Store::open anchors old manifests; new publications use this format.
        let path = literal(path);
        paths.push(path.clone());
        generations.push(format!("({generation},{path})"));
    }
    format!(
        "SELECT p.* EXCLUDE(filename),m.generation AS _cold_generation FROM read_parquet([{}],filename=true,hive_partitioning=false) p JOIN (VALUES {}) m(generation,path) ON p.filename=m.path",
        paths.join(","),
        generations.join(",")
    )
}

fn absolute_segment_path(path: &std::path::Path) -> Result<String> {
    let absolute = std::fs::canonicalize(path)?;
    Ok(manifest_path(&absolute))
}

fn manifest_path(absolute: &std::path::Path) -> String {
    let text = absolute.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else {
        text.strip_prefix(r"\\?\")
            .unwrap_or(&text)
            .replace('\\', "/")
    }
}

fn sync_file(path: &std::path::Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

/// Upgrade unpublished relative manifests only when an existing file's checksum
/// proves the original location or the configured archive directory is correct.
pub(crate) fn anchor_relative_segments(c: &Config, s: &Store) -> Result<()> {
    let entries: Vec<(i64, String, String)> = s
        .conn
        .prepare("SELECT generation,path,sha256 FROM cold_segments")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<duckdb::Result<_>>()?;
    for (generation, path, digest) in entries {
        let original = std::path::Path::new(&path);
        if original.is_absolute() {
            continue;
        }
        let fallback = original
            .file_name()
            .map(|name| std::path::Path::new(&c.storage.archive_path).join(name));
        let mut resolved = None;
        for candidate in std::iter::once(original.to_path_buf()).chain(fallback) {
            if candidate.is_file() && crate::compression::checksum(&candidate)? == digest {
                resolved = Some(absolute_segment_path(&candidate)?);
                break;
            }
        }
        let resolved = resolved.ok_or_else(|| anyhow::anyhow!("Cannot resolve a registered relative segment. Set storage.archive_path to its original absolute directory."))?;
        s.conn.execute(
            "UPDATE cold_segments SET path=? WHERE generation=?",
            params![resolved, generation],
        )?;
    }
    Ok(())
}

/// Copy, compare, restore, and publish a bounded batch before evicting hot rows.
pub fn compact(c: &Config, s: &Store) -> Result<Value> {
    compact_with_hook(c, s, |_| Ok(()))
}
fn compact_with_hook(c: &Config, s: &Store, hook: impl FnMut(&str) -> Result<()>) -> Result<Value> {
    compact_selected(
        c,
        s,
        Selection::Age(
            crate::storage::retention_cutoff(c.storage.hot_retention_days).timestamp_micros(),
        ),
        hook,
    )
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Age(i64),
    Batch(&'a [String]),
}

struct ColdSlice {
    spec: Table,
    predicate: String,
    first: i64,
    end: i64,
}

fn compact_slices(
    c: &Config,
    s: &Store,
    directory: &std::path::Path,
    slices: &[ColdSlice],
    hook: &mut impl FnMut(&str) -> Result<()>,
) -> Result<i64> {
    let conn = &s.conn;
    let intent = conn.unchecked_transaction()?;
    let publications = slices
        .iter()
        .map(|slice| Publication::reserve(&intent, directory, segment_name(slice.spec)))
        .collect::<Result<Vec<_>>>()?;
    intent.commit()?;
    let result = (|| {
        hook("after_intent")?;
        let txn = conn.unchecked_transaction()?;
        txn.execute_batch("SET preserve_insertion_order=true")?;
        let mut moved = 0;
        for (slice, publication) in slices.iter().zip(&publications) {
            let ColdSlice {
                spec,
                predicate,
                first,
                end,
            } = slice;
            let (first, end) = (*first, *end);
            let file = manifest_path(&publication.temporary);
            // Membership filters can change scan order. Sort this bounded
            // slice to match the exact verifier's physical-row sequence.
            s.conn.execute_batch(&format!("COPY (SELECT * FROM main.{} WHERE {predicate} ORDER BY rowid) TO {} (FORMAT PARQUET, COMPRESSION ZSTD, COMPRESSION_LEVEL {}, ROW_GROUP_SIZE 2048)",ident(spec.name),literal(&file),c.storage.zstd_level))?;
            ensure!(
                crate::archive::verify_selected_table(
                    &s.conn,
                    spec.name,
                    &file.replace('\'', "''"),
                    predicate,
                    first,
                    end
                )? == 0,
                "Cold copy differs from hot rows"
            );
            hook("after_copy")?;
            let count = s.conn.execute(
                &format!("DELETE FROM main.{} WHERE {predicate}", ident(spec.name)),
                [],
            )? as i64;
            hook("after_delete")?;
            // Restore into native column types after deletion, before commit.
            s.conn.execute_batch(&format!("CREATE TEMP TABLE cold_restore_probe AS SELECT * FROM main.{} LIMIT 0; INSERT INTO cold_restore_probe BY NAME SELECT * FROM read_parquet({})",ident(spec.name),literal(&file)))?;
            ensure!(
                crate::archive::verify_streamed_table(
                    &s.conn,
                    "cold_restore_probe",
                    &file.replace('\'', "''")
                )? == 0,
                "Cold restore differs from Parquet"
            );
            s.conn.execute_batch("DROP TABLE cold_restore_probe")?;
            publication.publish()?;
            hook("after_rename")?;
            register_segment(&txn, *spec, publication, count, hook)?;
            moved += count;
        }
        hook("before_commit")?;
        txn.commit()?;
        hook("after_commit")?;
        Ok(moved)
    })();
    result.map_err(|error| publications[0].rollback(c, s, directory, error))
}

fn segment_name(spec: Table) -> String {
    format!("cold-{}-{}.parquet", spec.name, uuid::Uuid::now_v7())
}

fn register_manifest(
    conn: &Connection,
    spec: Table,
    publication: &Publication,
    count: i64,
) -> Result<(i64, String)> {
    let digest = crate::compression::checksum(&publication.final_path)?;
    let generation = next_generation(conn)?;
    insert_manifest(conn, spec, publication, count, generation, &digest)?;
    Ok((generation, digest))
}

fn next_generation(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT coalesce(max(generation),0)+1 FROM cold_segments")?
        .query_row([], |r| r.get(0))?)
}

fn insert_manifest(
    conn: &Connection,
    spec: Table,
    publication: &Publication,
    count: i64,
    generation: i64,
    digest: &str,
) -> Result<()> {
    conn.prepare_cached("INSERT INTO cold_segments VALUES (?,?,?,?,?,?)")?
        .execute(params![
            generation,
            spec.name,
            publication.path,
            count,
            digest,
            now()
        ])?;
    Ok(())
}

fn register_segment(
    conn: &Connection,
    spec: Table,
    publication: &Publication,
    count: i64,
    hook: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let (generation, digest) = register_manifest(conn, spec, publication, count)?;
    hook("after_manifest_insert")?;
    let source = format!("read_parquet({})", literal(&publication.path));
    if spec.name == "records" {
        conn.execute_batch(&format!("INSERT INTO cold_record_keys SELECT id,{generation},instance_id,kind,source_id,project_id,thread_id,occurred_at,payload_hash,source_updated_at,source_version FROM {source} ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,instance_id=excluded.instance_id,kind=excluded.kind,source_id=excluded.source_id,project_id=excluded.project_id,thread_id=excluded.thread_id,occurred_at=excluded.occurred_at,payload_hash=excluded.payload_hash,source_updated_at=excluded.source_updated_at,source_version=excluded.source_version"))?;
        conn.execute_batch(&format!(
            "INSERT INTO cold_record_bounds SELECT {generation},{},kind,min(us),max(us)
             FROM (SELECT kind,runtrace_time_us(occurred_at) us FROM {source}) GROUP BY kind",
            literal(&digest)
        ))?;
    } else {
        let keys = spec
            .keys
            .iter()
            .map(|k| ident(k))
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_batch(&format!(
            "INSERT INTO {} SELECT {keys},{generation} FROM {source} ON CONFLICT({keys}) DO UPDATE SET generation=excluded.generation",
            index(spec)
        ))?;
    }
    publication.complete(conn)?;
    Ok(())
}

pub(crate) const IMPORT_HOT_DOCUMENT_CHARS: usize = 4 * 1024;

/// Commit an initial import's durable files and metadata together. The rows
/// have unique, new identities and the writer owns publication.
pub(crate) fn publish_import(
    c: &Config,
    s: &Store,
    rows: Vec<Incoming>,
    hot_cutoff: Option<i64>,
    parquet: &mut ImportParquet<'_>,
    stream_analytics: bool,
    finish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let started = std::time::Instant::now();
    let instance = &c.source.instance_id;
    let mut hot = Vec::new();
    let mut cold = Vec::new();
    for mut row in rows {
        s.strip_expired(&row.kind, &row.date, &mut row.data);
        let payload = row.data.to_string();
        // Wide recent documents go straight to Parquet during a backfill.
        // Their native JSON, search text and WAL would all be live at commit.
        let cold_row = hot_cutoff.is_none_or(|cutoff| {
            parse_time(&row.date).is_some_and(|date| date.timestamp_micros() < cutoff)
        }) || (payload.len() > IMPORT_HOT_DOCUMENT_CHARS
            && payload.chars().count() > IMPORT_HOT_DOCUMENT_CHARS);
        let prepared = import::PreparedRecord::new(instance, row, payload)?;
        if cold_row {
            cold.push(prepared);
        } else {
            hot.push(prepared);
        }
    }
    let stream_analytics = stream_analytics && !cold.is_empty();
    let group_commits = parquet.group_commits && stream_analytics;
    let payload_bytes = cold.iter().map(|record| record.payload.len()).sum();
    if group_commits {
        parquet.flush_for_batch(s, payload_bytes)?;
    } else {
        parquet.flush(s)?;
    }
    if stream_analytics {
        debug_assert!(
            hot.is_empty(),
            "Offline streaming publishes every row to cold storage"
        );
        crate::read_model::stage_import(&s.conn)?;
    }
    let prepare = started.elapsed();
    let conn = &s.conn;
    let _writer = (!cold.is_empty())
        .then(|| s.archive_files.write())
        .transpose()?;
    let reservation = if cold.is_empty() {
        None
    } else {
        let directory = archive_directory(c, true)?.context("Archive directory missing")?;
        let publications = parquet.reserve(s, &directory, stream_analytics)?;
        Some((directory, publications))
    };
    let reserved = started.elapsed();
    let write_hot = |parquet: &ImportParquet<'_>, cold_source: Option<&str>| -> Result<()> {
        import::write_hot(&s.conn, parquet, instance, &hot).context("Append initial hot rows")?;
        if s.analytics_ready() {
            let ids = hot
                .iter()
                .map(|prepared| {
                    let row = &prepared.row;
                    crate::storage::id(instance, &row.kind, &row.source)
                })
                .collect::<Vec<_>>();
            crate::read_model::append_initial_records(s, &ids, cold_source)?;
        }
        Ok(())
    };
    let Some((directory, [records, events])) = reservation else {
        let txn = s.conn.unchecked_transaction()?;
        write_hot(parquet, None)?;
        finish()?;
        s.commit_read_model(txn)
            .context("Commit initial import hot batch")?;
        return Ok(());
    };
    let result = (|| {
        let count = cold.len() as i64;
        let (batch, documents) = parquet.prepare(conn, instance, &cold, stream_analytics)?;
        // Encoding and analytics now own their column batches. Publication
        // needs only the identity and attribution of each record.
        cold.iter_mut()
            .for_each(import::PreparedRecord::release_payload);
        let staged = started.elapsed();
        let write_files = || -> Result<_> {
            batch
                .publish(
                    [&records, &events],
                    c.storage.zstd_level,
                    count,
                    stream_analytics,
                )
                .context("Publish direct initial import Parquet")
        };
        // The exclusive writer can stage several bounded batches in one WAL
        // transaction. Each batch's payload buffers are released before the
        // next one arrives. Every file is durable before committing any keys.
        let standalone = if group_commits {
            parquet.begin_batch()?;
            None
        } else {
            Some(conn.unchecked_transaction()?)
        };
        let records_generation = next_generation(conn)?;
        let events_generation = records_generation + 1;
        let append_keys = || {
            let started = std::time::Instant::now();
            import::append_keys(conn, instance, &cold, records_generation, events_generation)
                .context("Append initial cold keys")?;
            tracing::trace!(
                target: "runtrace_import_profile",
                operation = "initial_key_append",
                rows = count,
                elapsed_us = started.elapsed().as_micros() as u64,
            );
            Ok::<_, anyhow::Error>(())
        };
        let ([records_digest, events_digest], finish) = if stream_analytics {
            let has_turns = cold
                .iter()
                .any(|prepared| prepared.row.kind == "model_turn");
            let has_threads = cold.iter().any(|prepared| prepared.row.kind == "thread");
            // Source revisions and derived rows are still private until both
            // files are durable and their manifests commit with these rows.
            let digests = std::thread::scope(|scope| -> Result<_> {
                let worker = scope.spawn(write_files);
                let postings =
                    scope.spawn(move || crate::search_index::import::Runs::build(documents));
                let written = (|| {
                    crate::read_model::append_import(
                        conn,
                        records_generation,
                        has_turns,
                        has_threads,
                    )?;
                    append_keys()?;
                    finish()?;
                    postings
                        .join()
                        .map_err(|_| anyhow::anyhow!("Initial posting worker stopped"))??
                        .append(conn, records_generation)
                        .context("Append streamed search postings")
                })();
                let waiting = std::time::Instant::now();
                let digests = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("Initial Parquet writer stopped"))??;
                tracing::trace!(
                    target: "runtrace_import_profile",
                    operation = "initial_parquet_wait",
                    elapsed_us = waiting.elapsed().as_micros() as u64,
                );
                written?;
                Ok(digests)
            })?;
            (digests, None)
        } else {
            (write_files()?, Some(finish))
        };
        let finished = started.elapsed();
        insert_manifest(
            conn,
            TABLES[0],
            &records,
            count,
            records_generation,
            &records_digest,
        )?;
        insert_manifest(
            conn,
            TABLES[1],
            &events,
            count,
            events_generation,
            &events_digest,
        )?;
        import::append_bounds(conn, &cold, records_generation, &records_digest)?;
        if !stream_analytics {
            append_keys()?;
        }
        records.complete(conn)?;
        events.complete(conn)?;
        if let Some(finish) = finish {
            let source = format!(
                "read_parquet({}, hive_partitioning=false)",
                literal(&records.path)
            );
            write_hot(parquet, Some(&source))?;
            finish()?;
        }
        let commit_started = started.elapsed();
        if let Some(txn) = standalone {
            s.commit_read_model(txn)
                .context("Commit initial import mixed batch")?;
        } else {
            parquet.finish_batch(s, payload_bytes)?;
        }
        tracing::trace!(
            target: "runtrace_import_profile",
            operation = "initial_cold_batch",
            rows = count,
            prepare_us = prepare.as_micros() as u64,
            reserve_us = (reserved - prepare).as_micros() as u64,
            stage_us = (staged - reserved).as_micros() as u64,
            parallel_work_us = (finished - staged).as_micros() as u64,
            manifest_us = (commit_started - finished).as_micros() as u64,
            commit_us = (started.elapsed() - commit_started).as_micros() as u64,
        );
        Ok(())
    })();
    result.map_err(|error| {
        parquet.discard_pending();
        parquet.invalidate_reservations();
        records.rollback(c, s, &directory, error)
    })
}

/// Spill only this offline import's committed records, including recent large outputs.
/// Existing unrelated hot history and quota state keep their normal age policy.
pub(crate) fn spill_committed(c: &Config, s: &Store, ids: &[String]) -> Result<Value> {
    compact_selected(c, s, Selection::Batch(ids), |_| Ok(()))
}

fn compact_selected(
    c: &Config,
    s: &Store,
    selection: Selection<'_>,
    mut hook: impl FnMut(&str) -> Result<()>,
) -> Result<Value> {
    let _writer = s.archive_files.write()?;
    let archive_directory = archive_directory(c, true)?.context("Archive directory missing")?;
    recover_files(c, s, &archive_directory)?;
    s.retain_record_content(c.storage.content_retention_days)?;
    let cutoff = match selection {
        Selection::Age(at) => Some(at),
        Selection::Batch(_) => None,
    };
    let budget = (c.storage.memory_limit_mb as usize * 1024 * 1024 / 16)
        .clamp(1024 * 1024, 64 * 1024 * 1024);
    let mut slices = Vec::new();
    for spec in TABLES {
        // Read only positions and bounded size metadata, never full documents.
        let estimate = if spec.name == "records" {
            "16384+4*coalesce(redacted_characters,0)"
        } else {
            "4096"
        };
        let eligible = match selection {
            Selection::Age(at) => format!("runtrace_time_us({})<{at}", ident(spec.age)),
            Selection::Batch(ids)
                if !ids.is_empty() && matches!(spec.name, "records" | "events") =>
            {
                let key = if spec.name == "records" {
                    "id"
                } else {
                    "entity_id"
                };
                format!(
                    "{key} IN ({})",
                    ids.iter()
                        .map(|id| literal(id))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
            Selection::Batch(_) => "false".into(),
        };
        let rows: Vec<(i64, i64)> = s
            .conn
            .prepare(&format!(
                "SELECT rowid,{estimate} FROM main.{} WHERE {eligible} ORDER BY rowid",
                ident(spec.name)
            ))?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let mut at = 0;
        while at < rows.len() {
            let start = at;
            let mut bytes = 0usize;
            while at < rows.len()
                && (at == start || bytes.saturating_add(rows[at].1.max(0) as usize) <= budget)
            {
                bytes = bytes.saturating_add(rows[at].1.max(0) as usize);
                at += 1;
            }
            let first = rows[start].0;
            let end = rows[at - 1].0 + 1;
            let predicate = format!("rowid>={first} AND rowid<{end} AND {eligible}");
            slices.push(ColdSlice {
                spec,
                predicate,
                first,
                end,
            });
        }
    }
    let mut moved = 0;
    let segments = slices.len();
    if cutoff.is_some() {
        for slice in &slices {
            moved += compact_slices(
                c,
                s,
                &archive_directory,
                std::slice::from_ref(slice),
                &mut hook,
            )?;
        }
    } else if !slices.is_empty() {
        moved = compact_slices(c, s, &archive_directory, &slices, &mut hook)?;
    }
    if let Selection::Age(_) = selection {
        files::retire_superseded(c, s, &archive_directory, &mut hook)?;
    }
    Ok(
        json!({"moved_rows":moved,"segments":segments,"cutoff_epoch_us":cutoff,"copy_verified":true,"restore_verified":true}),
    )
}

pub fn verify(s: &Store) -> Result<Value> {
    let _files = s.archive_files.read()?;
    let entries: Vec<(String, i64, String)> = s
        .conn
        .prepare("SELECT path,row_count,sha256 FROM cold_segments ORDER BY generation")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<duckdb::Result<_>>()?;
    for (path, count, digest) in &entries {
        ensure!(
            crate::compression::checksum(std::path::Path::new(path))? == *digest,
            "Cold segment checksum mismatch"
        );
        let actual: i64 = s.conn.query_row(
            &format!("SELECT count(*) FROM read_parquet({})", literal(path)),
            [],
            |r| r.get(0),
        )?;
        ensure!(actual == *count, "Cold segment row count mismatch");
    }
    for spec in TABLES {
        let files: Vec<(i64, String)> = s
            .conn
            .prepare(
                "SELECT generation,path FROM cold_segments WHERE table_name=? ORDER BY generation",
            )?
            .query_map([spec.name], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let keys = spec
            .keys
            .iter()
            .map(|k| ident(k))
            .collect::<Vec<_>>()
            .join(",");
        let expected = if files.is_empty() {
            format!("SELECT {keys},generation FROM {} WHERE false", index(spec))
        } else {
            let raw = raw_segments(&files);
            format!(
                "SELECT {keys},max(_cold_generation) AS generation FROM ({raw}) GROUP BY {keys}"
            )
        };
        let different:i64=s.conn.query_row(&format!("WITH expected AS ({expected}), actual AS (SELECT {keys},generation FROM {}) SELECT count(*) FROM ((SELECT * FROM expected EXCEPT ALL SELECT * FROM actual) UNION ALL (SELECT * FROM actual EXCEPT ALL SELECT * FROM expected))",index(spec)),[],|r|r.get(0))?;
        ensure!(
            different == 0,
            "Cold identity index differs from registered Parquet"
        );
    }
    Ok(json!({"verified_cold_segments":entries.len()}))
}

/// Hourly maintenance follows normal collector rounds. A failed run keeps the
/// last success and retries on the next round; it never publishes partial files.
pub fn maintain_due(c: &Config, s: &Store) -> Result<Value> {
    let previous: Value = s
        .setting("storage:maintenance")
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or(Value::Null);
    let now_ms = clock().timestamp_millis();
    if let Some(last) = previous["last_success_epoch_ms"].as_i64()
        && now_ms >= last
        && now_ms - last < 60 * 60 * 1000
    {
        return Ok(previous);
    }
    let result = compact(c, s);
    let status = match &result {
        Ok(report) => json!({"state":"synced","last_success_epoch_ms":now_ms,"report":report}),
        Err(_) => {
            json!({"state":"failed","last_success_epoch_ms":previous["last_success_epoch_ms"],"error_category":"archive_maintenance_failed"})
        }
    };
    s.set("storage:maintenance", &status.to_string())?;
    result.map(|_| status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_count_matches_raw_history_after_eviction_correction_and_purge() {
        let temp = tempfile::tempdir().unwrap();
        let mut config: Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = temp.path().join("test.duckdb").to_string_lossy().into();
        config.storage.archive_path = temp.path().join("archive").to_string_lossy().into();
        let store = Store::open(&config).unwrap();
        let at = "2020-01-02T00:00:00Z";
        let put = |source, body| {
            store
                .put(
                    "local",
                    "prompt",
                    source,
                    "project",
                    "thread",
                    "run",
                    at,
                    at,
                    "partial",
                    "test",
                    json!({"fixture":body}),
                )
                .unwrap();
        };
        let count = |expected| {
            let _read = read_snapshot(&store).unwrap();
            let raw = store
                .conn
                .query_row("SELECT count(*) FROM events", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(event_count(&store).unwrap(), raw);
            assert_eq!(raw, expected);
        };
        put("prompt", 1);
        put("another", 1);
        count(2);
        compact(&config, &store).unwrap();
        count(2);
        put("prompt", 2);
        count(3);
        compact(&config, &store).unwrap();
        count(3);
        store.purge("thread", "thread").unwrap();
        count(0);
    }
    #[test]
    fn quota_sampling_commits_while_cold_publication_is_uncommitted() {
        let temp = tempfile::tempdir().unwrap();
        let mut config: Config =
            toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        config.storage.duckdb_path = temp.path().join("test.duckdb").to_string_lossy().into();
        config.storage.archive_path = temp.path().join("archive").to_string_lossy().into();
        let writer = Store::open(&config).unwrap();
        let sample = writer.try_clone().unwrap();
        let now = clock();
        writer
            .conn
            .execute(
                "INSERT INTO quota_samples VALUES(?,?,?,?,?,?,?,?)",
                params![
                    "neutral",
                    "five_hour",
                    (now - chrono::Duration::days(40)).to_rfc3339(),
                    10.0,
                    (now - chrono::Duration::days(39)).to_rfc3339(),
                    300,
                    "neutral",
                    "synthetic"
                ],
            )
            .unwrap();
        let cache = temp.path().join("caches");
        std::fs::create_dir(&cache).unwrap();
        std::fs::write(cache.join("neutral.json"), json!({"driver":"synthetic","instanceId":"neutral","enabled":true,"usageLimits":{"checkedAt":now.to_rfc3339(),"windows":[{"id":"five_hour","usedPercent":80.0,"resetsAt":(now+chrono::Duration::hours(1)).to_rfc3339(),"windowDurationMins":300}]}}).to_string()).unwrap();
        let mut sampled = false;
        let moved = compact_with_hook(&config, &writer, |stage| {
            if stage == "before_commit" {
                let report = crate::quota_sources::collect_from(
                    &sample,
                    &temp.path().join("neutral-home"),
                    Some(&cache),
                )?;
                assert_eq!(report["samples_added"], 1);
                sampled = true;
            }
            Ok(())
        })
        .unwrap();
        assert!(sampled);
        assert_eq!(moved["moved_rows"], 1);
        assert_eq!(verify(&writer).unwrap()["verified_cold_segments"], 1);
        let result =
            crate::analytics::query(&sample, "quota/samples", &Default::default()).unwrap();
        assert_eq!(result["data"].as_array().unwrap().len(), 2);
        assert_eq!(
            sample
                .conn
                .query_row("SELECT count(*) FROM quota_samples", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
    #[test]
    fn cold_preview_keeps_native_column_types() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c: Config = toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        c.storage.duckdb_path = tmp.path().join("test.duckdb").to_string_lossy().into();
        c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
        let s = Store::open(&c).unwrap();
        let old = (clock() - chrono::Duration::days(40)).to_rfc3339();
        s.put(
            "local",
            "tool",
            "neutral-tool",
            "p",
            "t",
            "r",
            &old,
            &old,
            "partial",
            "fixture",
            json!({"tool_name":"neutral_tool","content_redacted":"Neutral output"}),
        )
        .unwrap();
        let schema = |table: &str| -> Vec<(String, String)> {
            s.conn
                .prepare(&format!("DESCRIBE SELECT * FROM {table}"))
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<duckdb::Result<_>>()
                .unwrap()
        };
        let native = schema("main.records");
        compact(&c, &s).unwrap();
        s.conn.execute_batch("BEGIN").unwrap();
        install_views(&s).unwrap();
        let logical = schema("records");
        s.conn.execute_batch("ROLLBACK").unwrap();
        assert_eq!(native, logical);
    }

    #[test]
    fn expired_preview_queries_stay_identical_after_eviction() {
        for days in [40, 120] {
            let tmp = tempfile::tempdir().unwrap();
            let mut c: Config =
                toml::from_str(include_str!("../../../config/default.toml")).unwrap();
            c.storage.duckdb_path = tmp.path().join("test.duckdb").to_string_lossy().into();
            c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
            let s = Store::open(&c).unwrap();
            let old = (clock() - chrono::Duration::days(days)).to_rfc3339();
            s.put(
                "local",
                "tool",
                "neutral-tool",
                "p",
                "t",
                "r",
                &old,
                &old,
                "partial",
                "fixture",
                json!({"tool_name":"neutral_tool","content_redacted":"Neutral expired output"}),
            )
            .unwrap();
            drop(s);
            c.storage.content_retention_days = 30;
            let s = Store::open(&c).unwrap();
            crate::storage::retain_content(&s.conn, c.storage.content_retention_days).unwrap();
            let before = crate::analytics::query(&s, "tool-calls", &Default::default()).unwrap();
            assert_eq!(before["data"].as_array().unwrap().len(), 1);
            assert!(before["data"][0]["data"].get("content_redacted").is_none());
            compact(&c, &s).unwrap();
            let after = crate::analytics::query(&s, "tool-calls", &Default::default()).unwrap();
            assert_eq!(before, after, "record age: {days} days");
        }
    }

    #[test]
    fn failed_publication_cleanup_refuses_registered_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c: Config = toml::from_str(include_str!("../../../config/default.toml")).unwrap();
        c.storage.duckdb_path = tmp.path().join("fixture.duckdb").to_string_lossy().into();
        c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
        let s = Store::open(&c).unwrap();
        let old = (clock() - chrono::Duration::days(40)).to_rfc3339();
        s.put(
            "local",
            "tool",
            "committed",
            "p",
            "t",
            "r",
            &old,
            &old,
            "partial",
            "fixture",
            json!({"content_redacted":"Neutral committed value"}),
        )
        .unwrap();
        compact(&c, &s).unwrap();
        let path: String = s
            .conn
            .query_row(
                "SELECT path FROM cold_segments ORDER BY generation LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let committed = std::path::Path::new(&path);
        let checksum = crate::compression::checksum(committed).unwrap();
        let directory = archive_directory(&c, false).unwrap().unwrap();
        let unknown = directory.join(format!("cold-records-{}.parquet.tmp", uuid::Uuid::now_v7()));
        std::fs::write(&unknown, b"Ownership is unknown").unwrap();
        let attempt = Publication::begin(
            &s.conn,
            &directory,
            format!("cold-records-{}.parquet", uuid::Uuid::now_v7()),
        )
        .unwrap();
        std::fs::write(&attempt.temporary, b"Owned partial file").unwrap();
        s.conn
            .execute("INSERT INTO archive_file_cleanup(path) VALUES (?)", [&path])
            .unwrap();
        s.conn.execute_batch("BEGIN").unwrap();
        assert!(recover_files(&c, &s, &directory).is_err());
        assert!(attempt.temporary.is_file());
        // A failed independent BEGIN leaves the caller's transaction active.
        s.conn.execute_batch("ROLLBACK").unwrap();
        recover_files(&c, &s, &directory).unwrap();
        assert!(!attempt.temporary.exists());
        assert_eq!(std::fs::read(unknown).unwrap(), b"Ownership is unknown");
        assert_eq!(crate::compression::checksum(committed).unwrap(), checksum);
        assert_eq!(verify(&s).unwrap()["verified_cold_segments"], 2);
    }

    #[test]
    fn failed_publication_removes_only_its_uncommitted_files() {
        for fail_at in [
            "after_copy",
            "after_delete",
            "after_rename",
            "before_commit",
            "commit_wal",
            "after_commit",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut c: Config =
                toml::from_str(include_str!("../../../config/default.toml")).unwrap();
            c.storage.duckdb_path = tmp.path().join("test.duckdb").to_string_lossy().into();
            c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
            c.storage.content_retention_days = 3650;
            let s = Store::open(&c).unwrap();
            let old = (clock() - chrono::Duration::days(40)).to_rfc3339();
            for id in ["committed", "pending"] {
                s.put(
                    "local",
                    "tool",
                    id,
                    "p",
                    "t",
                    "r",
                    &old,
                    &old,
                    "partial",
                    "fixture",
                    json!({"content_redacted":format!("Neutral {id} output")}),
                )
                .unwrap();
                if id == "committed" {
                    compact(&c, &s).unwrap();
                }
            }
            let directory = std::path::Path::new(&c.storage.archive_path);
            std::fs::write(directory.join("unrelated.parquet"), b"Keep unrelated bytes").unwrap();
            let files = || {
                std::fs::read_dir(directory)
                    .unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        (
                            path.file_name().unwrap().to_os_string(),
                            crate::compression::checksum(&path).unwrap(),
                        )
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let before_files = files();
            let before = crate::analytics::query(&s, "tool-calls", &Default::default()).unwrap();
            let wal = std::path::PathBuf::from(format!("{}.wal", c.storage.duckdb_path));
            let error = compact_with_hook(&c, &s, |stage| {
                if stage == fail_at {
                    anyhow::bail!("Neutral publication failure");
                }
                if fail_at == "commit_wal" {
                    if stage == "after_intent" {
                        s.conn.execute_batch("CHECKPOINT")?;
                        assert!(!wal.exists());
                    }
                    if stage == "before_commit" {
                        // Fail the engine's real WAL creation, leaving the intent durable.
                        std::fs::create_dir(&wal)?;
                    }
                }
                Ok(())
            })
            .unwrap_err();
            if fail_at == "commit_wal" {
                std::fs::remove_dir(&wal).unwrap();
                assert!(
                    format!("{error:#}").contains("Failed to commit"),
                    "{error:#}"
                );
            }
            if fail_at == "after_commit" {
                let after_files = files();
                assert_eq!(after_files.len(), before_files.len() + 1);
                for (name, digest) in &before_files {
                    assert_eq!(after_files.get(name), Some(digest));
                }
            } else {
                assert_eq!(
                    files(),
                    before_files,
                    "Uncommitted files remain after {fail_at}"
                );
            }
            assert_eq!(
                crate::analytics::query(&s, "tool-calls", &Default::default()).unwrap(),
                before
            );
            assert_eq!(
                verify(&s).unwrap()["verified_cold_segments"],
                if fail_at == "after_commit" { 3 } else { 2 }
            );
        }
    }

    #[test]
    fn interrupted_publication_keeps_hot_rows_and_recovers_after_reopen() {
        for fail_at in [
            "after_copy",
            "after_delete",
            "after_rename",
            "before_commit",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut c: Config =
                toml::from_str(include_str!("../../../config/default.toml")).unwrap();
            c.storage.duckdb_path = tmp.path().join("test.duckdb").to_string_lossy().into();
            c.storage.archive_path = tmp.path().join("archive").to_string_lossy().into();
            c.storage.content_retention_days = 3650;
            let s = Store::open(&c).unwrap();
            let old = (clock() - chrono::Duration::days(40)).to_rfc3339();
            s.put(
                "local",
                "tool",
                "a",
                "p",
                "t",
                "r",
                &old,
                &old,
                "partial",
                "fixture",
                json!({"content_redacted":"Synthetic retained output"}),
            )
            .unwrap();
            assert!(
                compact_with_hook(&c, &s, |stage| {
                    if stage == fail_at {
                        anyhow::bail!("Synthetic interruption")
                    }
                    Ok(())
                })
                .is_err()
            );
            assert_eq!(
                s.conn
                    .query_row("SELECT count(*) FROM main.records", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(
                s.conn
                    .query_row("SELECT count(*) FROM cold_segments", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            assert_eq!(
                s.conn
                    .query_row("SELECT count(*) FROM cold_record_keys", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            drop(s);
            let reopened = Store::open(&c).unwrap();
            assert_eq!(compact(&c, &reopened).unwrap()["moved_rows"], 2);
            assert_eq!(crate::analytics::query(&reopened,"tool-calls",&Default::default()).unwrap()["data"].as_array().unwrap().len(),1);
        }
    }
}
