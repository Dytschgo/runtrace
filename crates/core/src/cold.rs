//! Registered Parquet segments and transaction-consistent logical reads.
//! Files are immutable. Only a committed manifest makes a file queryable.
use crate::{
    config::Config,
    storage::{Store, clock, now},
};
use anyhow::{Context, Result, ensure};
use duckdb::{Connection, params};
use serde_json::{Value, json};
use std::sync::RwLockReadGuard;

#[path = "cold_files.rs"]
mod files;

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
fn raw_segments(files: &[(i64, String)]) -> Result<String> {
    let mut paths = Vec::with_capacity(files.len());
    let mut generations = Vec::with_capacity(files.len());
    for (generation, path) in files {
        // Store::open anchors old manifests; new publications use this format.
        let path = literal(path);
        paths.push(path.clone());
        generations.push(format!("({generation},{path})"));
    }
    Ok(format!(
        "SELECT p.* EXCLUDE(filename),m.generation AS _cold_generation FROM read_parquet([{}],filename=true,hive_partitioning=false) p JOIN (VALUES {}) m(generation,path) ON p.filename=m.path",
        paths.join(","),
        generations.join(",")
    ))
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

/// Detach a stopped database backup from the installation's immutable files.
/// Only the copied database is rewritten; callers preserve older backups until
/// this succeeds. A failed copy leaves the original installation untouched.
pub fn make_backup_self_contained(
    database: &std::path::Path,
    directory: &std::path::Path,
) -> Result<Vec<(std::path::PathBuf, String)>> {
    let directory = std::fs::canonicalize(directory)?;
    let database = std::fs::canonicalize(database)?;
    ensure!(
        database.parent() == Some(directory.join("database").as_path()),
        "Backup database must be inside its dedicated database directory"
    );
    let conn = Connection::open_with_flags(
        &database,
        duckdb::Config::default()
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?,
    )?;
    let has_manifest: bool = conn.query_row(
        "SELECT count(*)>0 FROM information_schema.tables WHERE table_catalog=current_database() AND table_schema='main' AND table_name='cold_segments'",
        [], |row| row.get(0),
    )?;
    if !has_manifest {
        conn.execute_batch("DROP TABLE IF EXISTS archive_file_cleanup; CHECKPOINT")?;
        drop(conn);
        finish_backup_database(&database, &directory)?;
        return Ok(Vec::new());
    }
    let files: Vec<(i64, String, String)> = conn
        .prepare("SELECT generation,path,sha256 FROM cold_segments ORDER BY generation")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<duckdb::Result<_>>()?;
    let mut replacements = Vec::with_capacity(files.len());
    let mut source_paths = Vec::with_capacity(files.len());
    for (generation, source, digest) in &files {
        ensure!(
            std::path::Path::new(source).is_absolute(),
            "Registered cold paths must be anchored before backing up"
        );
        let segments = directory.join("cold");
        std::fs::create_dir_all(&segments)?;
        let destination = segments.join(format!("segment-{generation}.parquet"));
        std::fs::copy(source, &destination)?;
        ensure!(
            crate::compression::checksum(&destination)? == *digest,
            "Copied backup segment checksum mismatch"
        );
        sync_backup_file(&destination)?;
        source_paths.push((std::fs::canonicalize(source)?, digest.clone()));
        replacements.push((*generation, absolute_segment_path(&destination)?));
    }
    #[cfg(unix)]
    if !files.is_empty() {
        std::fs::File::open(directory.join("cold"))?.sync_all()?;
    }
    conn.execute_batch("BEGIN")?;
    for (generation, path) in replacements {
        conn.execute(
            "UPDATE cold_segments SET path=? WHERE generation=?",
            params![path, generation],
        )?;
    }
    // A database copy has no ownership of the installation's pending files.
    conn.execute_batch("DROP TABLE IF EXISTS archive_file_cleanup; COMMIT; CHECKPOINT")?;
    drop(conn);
    finish_backup_database(&database, &directory)?;
    Ok(source_paths)
}

fn finish_backup_database(database: &std::path::Path, directory: &std::path::Path) -> Result<()> {
    sync_backup_file(database)?;
    #[cfg(not(unix))]
    let _ = directory;
    #[cfg(unix)]
    {
        std::fs::File::open(directory.join("database"))?.sync_all()?;
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

fn sync_backup_file(path: &std::path::Path) -> Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

pub(crate) fn record_index_source(conn: &Connection) -> Result<String> {
    let catalog = quoted_catalog(conn)?;
    let columns = "id,instance_id,kind,source_id,project_id,thread_id,occurred_at,payload_hash,source_updated_at,source_version";
    let masks = identity_masks(&format!("{catalog}.main.tombstones"), "c.id");
    Ok(format!(
        "(SELECT {columns} FROM {catalog}.main.records
          UNION ALL SELECT {columns} FROM {catalog}.main.cold_record_keys c
          WHERE NOT EXISTS(SELECT 1 FROM {catalog}.main.records h WHERE h.id=c.id)
          {masks}
          AND CASE WHEN (SELECT EXISTS(SELECT 1 FROM {catalog}.main.tombstones WHERE scope='before'))
              THEN (runtrace_time_us(c.occurred_at)<(
                    SELECT max(runtrace_time_us(source_id)) FROM {catalog}.main.tombstones WHERE scope='before'
              )) IS NOT TRUE ELSE true END)"
    ))
}

fn identity_masks(tombstones: &str, record: &str) -> String {
    format!("AND NOT EXISTS(SELECT 1 FROM {tombstones} t WHERE t.scope='thread' AND t.source_id=c.thread_id)
            AND NOT EXISTS(SELECT 1 FROM {tombstones} t WHERE t.scope='project' AND t.source_id=c.project_id)
            AND NOT EXISTS(SELECT 1 FROM {tombstones} t WHERE t.scope='record' AND t.source_id={record})")
}

/// Logical source for writer-side membership checks. Caller controls its transaction.
pub(crate) fn source(conn: &Connection, name: &str, content_days: i64) -> Result<String> {
    source_for(conn, name, content_days, &RecordScope::default())
}

#[derive(Default)]
pub(crate) struct RecordScope<'a> {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub kinds: &'a [&'a str],
    pub identity: Option<&'a str>,
    pub ids: &'a [String],
    pub facts_only: bool,
    pub needs_cost_evidence: bool,
    pub materialized: bool,
}

pub(crate) fn source_for(
    conn: &Connection,
    name: &str,
    content_days: i64,
    scope: &RecordScope<'_>,
) -> Result<String> {
    let spec = table(name)?;
    let catalog = quoted_catalog(conn)?;
    let native = format!("{catalog}.main.{}", ident(name));
    let tombstones = format!("{catalog}.main.tombstones");
    let mut manifest =
        "SELECT m.generation,m.path FROM cold_segments m WHERE m.table_name=?".to_string();
    let ids = scope
        .ids
        .iter()
        .map(|id| literal(id))
        .collect::<Vec<_>>()
        .join(",");
    if name == "records" {
        if scope.since.is_some() || scope.until.is_some() || !scope.kinds.is_empty() {
            let identity = "b.generation=m.generation AND b.sha256=m.sha256";
            let mut overlap = identity.to_string();
            if let Some(since) = scope.since {
                overlap.push_str(&format!(" AND b.last_us>={since}"));
            }
            if let Some(until) = scope.until {
                overlap.push_str(&format!(" AND b.first_us<={until}"));
            }
            if !scope.kinds.is_empty() {
                let kinds = scope
                    .kinds
                    .iter()
                    .map(|kind| literal(kind))
                    .collect::<Vec<_>>()
                    .join(",");
                overlap.push_str(&format!(" AND b.kind IN ({kinds})"));
            }
            manifest.push_str(&format!(
                " AND (NOT EXISTS(SELECT 1 FROM cold_record_bounds b WHERE {identity}) OR EXISTS(SELECT 1 FROM cold_record_bounds b WHERE {overlap}))"
            ));
        }
        if let Some(id) = scope.identity {
            let id = literal(id);
            manifest.push_str(&format!(
                " AND m.generation IN (SELECT generation FROM cold_record_keys WHERE source_id={id} OR thread_id={id})"
            ));
        }
        if !ids.is_empty() {
            manifest.push_str(&format!(
                " AND m.generation IN (SELECT generation FROM cold_record_keys WHERE id IN ({ids}))"
            ));
        }
    }
    manifest.push_str(" ORDER BY m.generation");
    let files: Vec<(i64, String)> = conn
        .prepare(&manifest)?
        .query_map([name], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<duckdb::Result<_>>()?;
    if files.is_empty() {
        return Ok(native);
    }
    let columns: Vec<String> = conn
        .prepare(
            "SELECT column_name FROM duckdb_columns() WHERE database_name=current_database()
            AND schema_name='main' AND table_name=? ORDER BY column_index",
        )?
        .query_map([name], |r| r.get(0))?
        .collect::<duckdb::Result<_>>()?;
    // A current key exists for every physical record when the counts match:
    // publication adds a key for each row and updates it on replacement.
    // Fact queries can then skip the generation and metadata join. Hot
    // replacements and durable tombstones still mask their cold rows.
    let all_indexed = scope.facts_only
        && name == "records"
        && conn.query_row(
            "SELECT (SELECT count(*) FROM cold_record_keys)=
                    (SELECT coalesce(sum(row_count),0) FROM cold_segments WHERE table_name='records')",
            [],
            |row| row.get(0),
        )?;
    let raw = if all_indexed {
        let paths = files
            .iter()
            .map(|(_, path)| literal(path))
            .collect::<Vec<_>>()
            .join(",");
        format!("SELECT * FROM read_parquet([{paths}],hive_partitioning=false)")
    } else {
        raw_segments(&files)?
    };
    let native_index = format!("{catalog}.main.{}", ident(index(spec)));
    let mut index_filter = String::new();
    if name == "records" {
        if scope.since.is_some()
            || scope.until.is_some()
            || scope.identity.is_some()
            || !scope.kinds.is_empty()
        {
            let generations = files
                .iter()
                .map(|(generation, _)| generation.to_string())
                .collect::<Vec<_>>()
                .join(",");
            index_filter = format!(" AND l.generation IN ({generations})");
        }
        if let Some(id) = scope.identity {
            let id = literal(id);
            index_filter.push_str(&format!(" AND (l.source_id={id} OR l.thread_id={id})"));
        }
        if !ids.is_empty() {
            index_filter.push_str(&format!(" AND l.id IN ({ids})"));
        }
    }
    let same = |left: &str, right: &str| {
        spec.keys
            .iter()
            .map(|k| format!("{left}.{}={right}.{}", ident(k), ident(k)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let expired = format!(
        "c.kind IN ('prompt','answer','tool','agent') AND runtrace_time_us(c.occurred_at)<{}",
        (clock() - chrono::Duration::days(content_days)).timestamp_micros()
    );
    let cleared =
        "json_merge_patch(c.data,'{\"content_redacted\":null,\"content_ciphertext\":null}')";
    let projection = columns.iter().map(|column| {
        let value = if name=="records" { match column.as_str() {
            "data" => Some(cleared.to_string()),
            "preview_doc" => Some("json_merge_patch(c.preview_doc,'{\"content_redacted\":null,\"content_truncated\":null}')".to_string()),
            "search_text"|"redacted_characters" => Some("NULL".to_string()),
            "json_characters" => Some(format!("length(CAST({cleared} AS VARCHAR))")),
            _ => None,
        }} else { None };
        match value { Some(value) if column=="data"=>format!("CAST(CASE WHEN {expired} THEN {value} ELSE c.data END AS JSON) AS data"), Some(value) if column=="preview_doc"=>format!("CAST(CASE WHEN {expired} THEN {value} ELSE c.preview_doc END AS VARCHAR) AS preview_doc"), Some(value)=>format!("CASE WHEN {expired} THEN {value} ELSE c.{} END AS {}",ident(column),ident(column)), None if name=="records" && !all_indexed && matches!(column.as_str(),"source_updated_at"|"source_version")=>format!("l.{}",ident(column)), None=>format!("c.{}",ident(column)) }
    }).collect::<Vec<_>>().join(",");
    let has_tombstones = matches!(name, "records" | "events")
        && conn.query_row("SELECT EXISTS(SELECT 1 FROM main.tombstones)", [], |row| {
            row.get(0)
        })?;
    let purge = if has_tombstones {
        let record_mask = if name == "records" {
            "c.id"
        } else {
            "c.entity_id"
        };
        let cutoff: Option<i64> = conn.query_row(
            "SELECT max(runtrace_time_us(source_id)) FROM main.tombstones WHERE scope='before'",
            [],
            |row| row.get(0),
        )?;
        let before = cutoff.map_or_else(String::new, |cutoff| {
            format!(" AND (runtrace_time_us(c.occurred_at)<{cutoff}) IS NOT TRUE")
        });
        format!("{}{before}", identity_masks(&tombstones, record_mask))
    } else {
        String::new()
    };
    let join = if all_indexed {
        String::new()
    } else {
        format!(
            "JOIN {native_index} l ON {} AND c._cold_generation=l.generation{index_filter}",
            same("c", "l")
        )
    };
    let (selected_cold, selected_hot, selected_replacements) = if ids.is_empty() {
        (String::new(), String::new(), String::new())
    } else {
        (
            format!("AND c.id IN ({ids})"),
            format!("WHERE id IN ({ids})"),
            format!("AND h.id IN ({ids})"),
        )
    };
    Ok(format!(
        "(WITH cold_raw AS NOT MATERIALIZED ({raw}) SELECT {projection} FROM cold_raw c {join}
         WHERE NOT EXISTS(SELECT 1 FROM {native} h WHERE {} {selected_replacements}) {purge} {selected_cold}
         UNION ALL SELECT * FROM {native} {selected_hot})",
        same("c", "h")
    ))
}

pub struct ReadSnapshot<'a> {
    conn: &'a Connection,
    _files: RwLockReadGuard<'a, ()>,
}
impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch("ROLLBACK");
    }
}
/// Begin before reading the manifest so hot deletion and cold publication are
/// observed in the same MVCC snapshot. Temporary views roll back on guard drop.
pub fn read_snapshot(s: &Store) -> Result<ReadSnapshot<'_>> {
    read_selected(s, &TABLES.map(|table| table.name), &RecordScope::default())
}

pub(crate) fn read_snapshot_for<'a>(s: &'a Store, table: &str) -> Result<ReadSnapshot<'a>> {
    read_selected(s, &[table], &RecordScope::default())
}

pub(crate) fn read_selected<'a>(
    s: &'a Store,
    tables: &[&str],
    scope: &RecordScope<'_>,
) -> Result<ReadSnapshot<'a>> {
    let started = std::time::Instant::now();
    let files = s.archive_files.read()?;
    let locked = std::time::Instant::now();
    s.conn.execute_batch("BEGIN")?;
    let guard = ReadSnapshot {
        conn: &s.conn,
        _files: files,
    };
    install_selected(s, tables, scope)?;
    tracing::trace!(
        archive_wait_us = (locked - started).as_micros() as u64,
        snapshot_setup_us = locked.elapsed().as_micros() as u64,
        "analytics snapshot"
    );
    Ok(guard)
}
pub(crate) fn install_views(s: &Store) -> Result<Vec<&'static str>> {
    install_selected(s, &TABLES.map(|table| table.name), &RecordScope::default())
}

fn install_selected(
    s: &Store,
    tables: &[&str],
    scope: &RecordScope<'_>,
) -> Result<Vec<&'static str>> {
    let mut installed = vec![];
    for name in tables {
        let spec = table(name)?;
        if spec.name == "records" && scope.materialized {
            crate::read_model::record_view(s)?;
            installed.push(spec.name);
            continue;
        }
        let unpruned = RecordScope {
            facts_only: scope.facts_only,
            ..RecordScope::default()
        };
        let scope = if spec.name == "records" && scope.needs_cost_evidence
            && s.conn.query_row("SELECT EXISTS(SELECT 1 FROM request_cost_evidence WHERE reconciled AND write_5m+write_1h>0)", [], |row| row.get(0))? {
            &unpruned
        } else {
            scope
        };
        let sql = source_for(&s.conn, spec.name, s.content_retention_days, scope)?;
        if sql.starts_with('(') {
            s.conn.execute_batch(&format!(
                "CREATE OR REPLACE TEMP VIEW {} AS SELECT * FROM {sql}",
                ident(spec.name)
            ))?;
            installed.push(spec.name);
        }
    }
    Ok(installed)
}

pub(crate) fn backfill_record_bounds(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!(
        "../../../migrations/012_cold_record_bounds.sql"
    ))?;
    let missing: Vec<(i64, String)> = conn.prepare(
        "SELECT generation,path FROM cold_segments m WHERE table_name='records'
         AND NOT EXISTS(SELECT 1 FROM cold_record_bounds b WHERE b.generation=m.generation AND b.sha256=m.sha256)"
    )?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<_>>()?;
    if !missing.is_empty() {
        let raw = raw_segments(&missing)?;
        conn.execute_batch(&format!(
            "INSERT INTO cold_record_bounds
             SELECT _cold_generation,m.sha256,kind,min(us),max(us)
             FROM (SELECT _cold_generation,kind,runtrace_time_us(occurred_at) us FROM ({raw}))
             JOIN cold_segments m ON m.generation=_cold_generation
             GROUP BY _cold_generation,m.sha256,kind"
        ))?;
    }
    Ok(())
}

pub(crate) fn event_count(s: &Store) -> Result<i64> {
    let conn = &s.conn;
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM main.tombstones)", [], |row| {
        row.get(0)
    })? {
        let sql = source(conn, "events", s.content_retention_days)?;
        return Ok(conn.query_row(&format!("SELECT count(*) FROM {sql}"), [], |row| row.get(0))?);
    }
    // Publication moves each event and its key atomically. Both event writers
    // reject keys already in cold storage, and restore requires an empty store.
    let catalog = quoted_catalog(conn)?;
    Ok(conn.query_row(
        &format!("SELECT (SELECT count(*) FROM {catalog}.main.events)+(SELECT count(*) FROM {catalog}.main.cold_event_keys)"),
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn latest_cold_record(s: &Store, kind: &str) -> Result<Option<i64>> {
    Ok(s.conn.query_row(
        "SELECT CASE WHEN NOT EXISTS (
           SELECT 1 FROM cold_segments m WHERE m.table_name='records' AND NOT EXISTS (
             SELECT 1 FROM cold_record_bounds b WHERE b.generation=m.generation AND b.sha256=m.sha256
           )
         ) THEN (SELECT max(b.last_us) FROM cold_record_bounds b JOIN cold_segments m
              ON m.generation=b.generation AND m.sha256=b.sha256
              WHERE m.table_name='records' AND (?='' OR b.kind=?)) END",
        params![kind, kind],
        |row| row.get(0),
    )?)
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
            (clock() - chrono::Duration::days(c.storage.hot_retention_days)).timestamp_micros(),
        ),
        hook,
    )
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Age(i64),
    Batch(&'a [String]),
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
    let mut moved = 0i64;
    let mut segments = 0;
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
            let publication = Publication::begin(
                &s.conn,
                &archive_directory,
                format!("cold-{}-{}.parquet", spec.name, uuid::Uuid::now_v7()),
            )?;
            let file = manifest_path(&publication.temporary);
            let result = (|| {
                hook("after_intent")?;
                s.conn
                    .execute_batch("BEGIN; SET preserve_insertion_order=true")?;
                // Membership filters can change scan order. Sort this bounded
                // slice to match the exact verifier's physical-row sequence.
                s.conn.execute_batch(&format!("COPY (SELECT * FROM main.{} WHERE {predicate} ORDER BY rowid) TO {} (FORMAT PARQUET, COMPRESSION ZSTD, COMPRESSION_LEVEL {}, ROW_GROUP_SIZE 2048)",ident(spec.name),literal(&file),c.storage.zstd_level))?;
                ensure!(
                    crate::archive::verify_selected_table(
                        &s.conn,
                        spec.name,
                        &file.replace('\'', "''"),
                        &predicate,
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
                let path = publication.path.clone();
                let digest = crate::compression::checksum(&publication.final_path)?;
                s.conn.execute("INSERT INTO cold_segments SELECT coalesce(max(generation),0)+1,?,?,?,?,? FROM cold_segments",params![spec.name,path,count,digest,now()])?;
                hook("after_manifest_insert")?;
                let generation: i64 =
                    s.conn
                        .query_row("SELECT max(generation) FROM cold_segments", [], |r| {
                            r.get(0)
                        })?;
                if spec.name == "records" {
                    s.conn.execute_batch(&format!("INSERT INTO cold_record_keys SELECT id,{generation},instance_id,kind,source_id,project_id,thread_id,occurred_at,payload_hash,source_updated_at,source_version FROM read_parquet({}) ON CONFLICT(id) DO UPDATE SET generation=excluded.generation,instance_id=excluded.instance_id,kind=excluded.kind,source_id=excluded.source_id,project_id=excluded.project_id,thread_id=excluded.thread_id,occurred_at=excluded.occurred_at,payload_hash=excluded.payload_hash,source_updated_at=excluded.source_updated_at,source_version=excluded.source_version",literal(&path)))?;
                    s.conn.execute_batch(&format!(
                        "INSERT INTO cold_record_bounds SELECT {generation},{},kind,min(us),max(us)
                         FROM (SELECT kind,runtrace_time_us(occurred_at) us FROM read_parquet({})) GROUP BY kind",
                        literal(&digest),
                        literal(&path)
                    ))?;
                } else {
                    let keys = spec
                        .keys
                        .iter()
                        .map(|k| ident(k))
                        .collect::<Vec<_>>()
                        .join(",");
                    s.conn.execute_batch(&format!("INSERT INTO {} SELECT {keys},{generation} FROM read_parquet({}) ON CONFLICT({keys}) DO UPDATE SET generation=excluded.generation",index(spec),literal(&path)))?;
                }
                publication.complete(&s.conn)?;
                hook("before_commit")?;
                Ok::<_, anyhow::Error>(count)
            })();
            let result = result.and_then(|count| {
                s.conn.execute_batch("COMMIT")?;
                hook("after_commit")?;
                Ok(count)
            });
            match result {
                Ok(count) => {
                    moved += count;
                    segments += 1;
                }
                Err(error) => return Err(publication.rollback(c, s, &archive_directory, error)),
            }
        }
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
            let raw = raw_segments(&files)?;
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
