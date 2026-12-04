//! Transaction-scoped views over hot records and registered cold segments.
use super::{TABLES, ident, index, literal, quoted_catalog, raw_segments, table};
use crate::storage::Store;
use anyhow::Result;
use duckdb::{Connection, params};
use std::sync::RwLockReadGuard;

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
    pub cold_generations: Option<(i64, i64)>,
    pub content_cutoff: Option<i64>,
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
    let ids = scope
        .ids
        .iter()
        .map(|id| literal(id))
        .collect::<Vec<_>>()
        .join(",");
    let index_name = ident(index(spec));
    let selected_keys = (!ids.is_empty()).then(|| {
        format!("(SELECT * FROM {catalog}.main.{index_name} WHERE id IN ({ids}) OFFSET 0)")
    });
    let mut manifest = if let Some(keys) = selected_keys.as_ref().filter(|_| name == "records") {
        format!(
            "SELECT m.generation,m.path,k.first_at,k.last_at,k.null_time FROM cold_segments m
             JOIN (SELECT generation,min(occurred_at) first_at,max(occurred_at) last_at,
                        count(*)<>count(occurred_at) null_time FROM {keys} GROUP BY generation) k
             USING(generation) WHERE m.table_name=?"
        )
    } else {
        "SELECT m.generation,m.path,NULL::VARCHAR,NULL::VARCHAR,false
         FROM cold_segments m WHERE m.table_name=?"
            .to_string()
    };
    if name == "records" {
        if let Some((first, last)) = scope.cold_generations {
            manifest.push_str(&format!(" AND m.generation BETWEEN {first} AND {last}"));
        }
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
    }
    manifest.push_str(" ORDER BY m.generation");
    let mut files: Vec<(i64, String)> = Vec::new();
    let (mut first, mut last, mut nullable) = (None::<String>, None::<String>, false);
    for row in conn.prepare(&manifest)?.query_map([name], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, bool>(4)?,
        ))
    })? {
        let (generation, path, low, high, null_time) = row?;
        files.push((generation, path));
        if let Some(low) = low
            && first.as_ref().is_none_or(|first| low < *first)
        {
            first = Some(low);
        }
        last = last.max(high);
        nullable |= null_time;
    }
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
    // Using the stored strings covers mixed UTC offsets. Parquet can prune
    // row groups before reading the randomly distributed record IDs.
    let time_range = match (first, last, nullable) {
        (Some(first), Some(last), false) => format!(
            " AND c.occurred_at BETWEEN {} AND {}",
            literal(&first),
            literal(&last),
        ),
        (None, None, true) => " AND c.occurred_at IS NULL".to_string(),
        _ => String::new(),
    };
    let raw = if all_indexed {
        let paths = files
            .iter()
            .map(|(_, path)| literal(path))
            .collect::<Vec<_>>()
            .join(",");
        format!("SELECT * FROM read_parquet([{paths}],hive_partitioning=false)")
    } else {
        raw_segments(&files)
    };
    let native_index = format!("{catalog}.main.{index_name}");
    // Keep generation predicates above the selected key lookup so DuckDB
    // can use the native single-column index to resolve a bounded page.
    let native_index = selected_keys.unwrap_or(native_index);
    let mut index_filter = String::new();
    if name == "records" {
        if scope.since.is_some()
            || scope.until.is_some()
            || scope.identity.is_some()
            || !scope.kinds.is_empty()
            || scope.cold_generations.is_some()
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
        scope
            .content_cutoff
            .unwrap_or_else(|| crate::storage::retention_cutoff(content_days).timestamp_micros())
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
    let (selected_cold, selected_native) = if ids.is_empty() {
        (String::new(), native)
    } else {
        (
            format!("AND c.id IN ({ids})"),
            format!("(SELECT * FROM {native} WHERE id IN ({ids}) OFFSET 0)"),
        )
    };
    let hot = if scope.cold_generations.is_some() {
        String::new()
    } else {
        format!(" UNION ALL SELECT * FROM {selected_native}")
    };
    Ok(format!(
        "(WITH cold_raw AS NOT MATERIALIZED ({raw}) SELECT {projection} FROM cold_raw c {join}
         WHERE NOT EXISTS(SELECT 1 FROM {selected_native} h WHERE {}) {purge} {selected_cold} {time_range}
         {hot})",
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
        target: "t3ui_core::cold",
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
            crate::read_model::record_view(s, scope.content_cutoff)?;
            installed.push(spec.name);
            continue;
        }
        let unpruned = RecordScope {
            facts_only: scope.facts_only,
            content_cutoff: scope.content_cutoff,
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
        "../../../../migrations/012_cold_record_bounds.sql"
    ))?;
    let missing: Vec<(i64, String)> = conn.prepare(
        "SELECT generation,path FROM cold_segments m WHERE table_name='records'
         AND NOT EXISTS(SELECT 1 FROM cold_record_bounds b WHERE b.generation=m.generation AND b.sha256=m.sha256)"
    )?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<duckdb::Result<_>>()?;
    if !missing.is_empty() {
        let raw = raw_segments(&missing);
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
