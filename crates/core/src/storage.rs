pub use crate::analytics_revision::AnalyticsRevision;
use crate::{config::Config, privacy::hash};
use anyhow::{Context, Result};
use duckdb::{Connection, params};
use serde_json::{Value, json};
use sha2::Digest;
use std::{borrow::Cow, collections::BTreeMap};
mod frozen_indexes;

pub struct Store {
    pub conn: Connection,
    pub(crate) content_retention_days: i64,
    // DuckDB locks the database against other writer processes. Its cloned
    // connections share these guards for publication and file reclamation.
    pub(crate) archive_files: std::sync::Arc<crate::cold::ArchiveFiles>,
    purge_ledger: Option<std::path::PathBuf>,
    pub(crate) frozen_load: bool,
    // Keep Runtrace writers out during the native reopens used for index builds.
    writer_lock: Option<std::sync::Arc<std::fs::File>>,
    /// Where records being written came from. Only a one-time import of an older source changes this.
    pub capture_source: std::cell::Cell<&'static str>,
    revision: AnalyticsRevision,
    analytics_ready: std::cell::Cell<bool>,
    record_batch: std::cell::RefCell<Option<Vec<String>>>,
}
/// An optional fixed clock for explicitly enabled test fixtures.
pub fn pinned_now() -> Option<chrono::DateTime<chrono::Utc>> {
    crate::config::fixture_env("NOW")
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
        .map(|d| d.with_timezone(&chrono::Utc))
}
/// The service's clock: the pinned instant if there is one, otherwise the system clock.
pub fn clock() -> chrono::DateTime<chrono::Utc> {
    pinned_now().unwrap_or_else(chrono::Utc::now)
}
/// The instant before which a retention of `days` days drops data. A retention longer than the calendar can hold
/// keeps everything, and a negative one drops everything, instead of overflowing.
pub fn retention_cutoff(days: i64) -> chrono::DateTime<chrono::Utc> {
    retention_cutoff_at(clock(), days)
}

pub(crate) fn retention_cutoff_at(
    at: chrono::DateTime<chrono::Utc>,
    days: i64,
) -> chrono::DateTime<chrono::Utc> {
    chrono::TimeDelta::try_days(days)
        .and_then(|span| at.checked_sub_signed(span))
        .unwrap_or(if days >= 0 {
            chrono::DateTime::<chrono::Utc>::MIN_UTC
        } else {
            chrono::DateTime::<chrono::Utc>::MAX_UTC
        })
}
pub fn now() -> String {
    clock().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
/// One integer instant per query, evaluated by Rust (or the pinned test clock).
pub fn now_sql() -> String {
    clock().timestamp_micros().to_string()
}
fn mark_migration(conn: &Connection, version: i32) -> Result<()> {
    conn.execute(
        "INSERT INTO schema_migrations(version,applied_at) VALUES(?,?) ON CONFLICT DO NOTHING",
        params![version, now()],
    )?;
    Ok(())
}
pub fn id(instance: &str, kind: &str, source: &str) -> String {
    hash(&format!("{instance}\0{kind}\0{source}"))
}

pub(crate) fn decode_rows<T>(
    rows: impl Iterator<Item = duckdb::Result<T>>,
    started: std::time::Instant,
    mut decode: impl FnMut(T) -> Result<Value>,
) -> Result<Vec<Value>> {
    if !tracing::enabled!(tracing::Level::TRACE) {
        return rows.map(|row| decode(row?)).collect();
    }
    let mut json = std::time::Duration::ZERO;
    let mut values = Vec::new();
    for row in rows {
        let row = row?;
        let decoding = std::time::Instant::now();
        values.push(decode(row)?);
        json += decoding.elapsed();
    }
    tracing::trace!(
        sql_and_fetch_us = (started.elapsed() - json).as_micros() as u64,
        json_decode_us = json.as_micros() as u64,
        rows = values.len(),
        "analytics statement"
    );
    Ok(values)
}

impl Store {
    pub fn open(c: &Config) -> Result<Self> {
        Self::open_inner(c, false, false)
    }

    /// Keep the writer lease even while the service releases its native database.
    pub fn open_exclusive(c: &Config) -> Result<Self> {
        Self::open_inner(c, false, true)
    }

    /// Open an exclusive offline destination for a frozen-source backfill.
    pub fn open_frozen_import(c: &Config) -> Result<Self> {
        anyhow::ensure!(
            c.storage.duckdb_path != ":memory:",
            "Frozen import requires a file-backed destination"
        );
        Self::open_inner(c, true, true)
    }

    fn open_inner(c: &Config, frozen_load: bool, exclusive: bool) -> Result<Self> {
        if let Some(p) = std::path::Path::new(&c.storage.duckdb_path).parent() {
            std::fs::create_dir_all(p)?;
        }
        let writer_lock = if c.storage.duckdb_path == ":memory:" {
            None
        } else {
            let mut lock_path = std::ffi::OsString::from(&c.storage.duckdb_path);
            lock_path.push(".writer-lock");
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(lock_path)?;
            if exclusive {
                lock.try_lock().context("Destination is already open")?;
            } else {
                lock.try_lock_shared()
                    .context("Destination has an exclusive writer")?;
            }
            Some(std::sync::Arc::new(lock))
        };
        // JSON and Parquet are built into the program. DuckDB would otherwise fetch missing extensions from
        // the internet the first time a query needs them, which fails offline and runs code nobody shipped.
        let options = duckdb::Config::default()
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?;
        let options = if frozen_load {
            options.with("memory_limit", format!("{}MB", c.storage.memory_limit_mb))?
        } else {
            options
        };
        let conn = Connection::open_with_flags(&c.storage.duckdb_path, options)?;
        // Do this before any other catalog write can trigger an automatic
        // checkpoint of the legacy indexes carried in the WAL.
        conn.execute_batch(include_str!(
            "../../../migrations/014_retire_record_indexes.sql"
        ))
        .context("Retire legacy secondary record indexes")?;
        conn.execute_batch(include_str!(
            "../../../migrations/015_retire_thread_cost_indexes.sql"
        ))
        .context("Retire thread cost indexes before checkpoint")?;
        crate::time_sql::register(&conn)?;
        crate::search_index::register(&conn)?;
        conn.execute_batch(include_str!("../../../migrations/001_initial.sql"))?;
        conn.execute_batch("ALTER TABLE schema_migrations ALTER COLUMN applied_at DROP DEFAULT")?;
        mark_migration(&conn, 1)?;
        conn.execute_batch(include_str!("../../../migrations/002_revision_cache.sql"))?;
        mark_migration(&conn, 2)?;
        conn.execute_batch(&format!(
            "SET threads=4; SET memory_limit='{}MB'",
            c.storage.memory_limit_mb
        ))?;
        // Migrate the pre-service pause setting to the cross-process pause file.
        let legacy_paused = conn
            .query_row("SELECT value FROM settings WHERE key='paused'", [], |r| {
                r.get::<_, String>(0)
            })
            .ok();
        if legacy_paused.as_deref() == Some("true") {
            std::fs::write(
                std::path::Path::new(&c.storage.duckdb_path).with_extension("capture-paused"),
                b"paused",
            )?;
        }
        if legacy_paused.is_some() {
            conn.execute("DELETE FROM settings WHERE key='paused'", [])?;
        }
        let purge_ledger = c
            .storage
            .purge_ledger_path
            .as_ref()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::path::Path::new(&c.storage.duckdb_path)
                    .parent()
                    .map(|p| p.join("purges.jsonl"))
            });
        conn.execute_batch(include_str!("../../../migrations/008_cold_segments.sql"))?;
        conn.execute_batch(include_str!(
            "../../../migrations/009_archive_file_cleanup.sql"
        ))?;
        conn.execute_batch(include_str!("../../../migrations/010_request_cost.sql"))?;
        conn.execute_batch(include_str!(
            "../../../migrations/011_cache_write_evidence.sql"
        ))?;
        mark_migration(&conn, 10)?;
        let mut store = Self {
            conn,
            content_retention_days: c.storage.content_retention_days,
            archive_files: Default::default(),
            purge_ledger,
            frozen_load,
            writer_lock,
            capture_source: std::cell::Cell::new("t3_sqlite_v2"),
            revision: AnalyticsRevision::default(),
            analytics_ready: std::cell::Cell::new(false),
            record_batch: Default::default(),
        };
        crate::search_index::import::open(&store.conn)?;
        crate::cold::anchor_relative_segments(c, &store)?;
        crate::cold::recover_archive(c, &store)?;
        crate::cold::backfill_record_bounds(&store.conn)?;
        let conn = &store.conn;
        // Added before the first analytic pass, which fills these too.
        conn.execute_batch(include_str!("../../../migrations/003_analytic_columns.sql"))?;
        conn.execute_batch(include_str!("../../../migrations/006_more_facts.sql"))?;
        conn.execute_batch(include_str!("../../../migrations/007_preview_doc.sql"))?;
        let analytic_version: i64 = conn.query_row(
            "SELECT count(*) FROM schema_migrations WHERE version=3",
            [],
            |r| r.get(0),
        )?;
        if analytic_version == 0 {
            hydrate_facts(conn)?;
            mark_migration(conn, 3)?;
        }
        conn.execute_batch(include_str!("../../../migrations/004_search_cache.sql"))?;
        conn.execute_batch(include_str!("../../../migrations/005_quota.sql"))?;
        hydrate_more_facts(conn)?;
        hydrate_search(conn)?;
        conn.execute_batch(include_str!(
            "../../../migrations/013_spend_reservations.sql"
        ))?;
        for version in [4, 5, 6, 7, 8, 9, 14] {
            mark_migration(conn, version)?;
        }
        if !frozen_load && store.frozen_indexes_deferred() {
            let lock = store
                .writer_lock
                .clone()
                .context("Deferred indexes require a file-backed destination")?;
            if !exclusive {
                lock.unlock()?;
                lock.try_lock().context("Destination is already open")?;
            }
            store.finish_frozen_indexes(c)?;
            if !exclusive {
                lock.unlock()?;
                lock.try_lock_shared()?;
            }
        }
        store
            .analytics_ready
            .set(crate::read_model::current(&store));
        let tx = store.conn.unchecked_transaction()?;
        store.apply_purge_ledger()?;
        tx.commit()?;
        Ok(store)
    }
    pub fn setting(&self, k: &str) -> Option<String> {
        self.conn
            .prepare_cached("SELECT value FROM settings WHERE key=?")
            .ok()?
            .query_row([k], |r| r.get(0))
            .ok()
    }
    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            conn: self.conn.try_clone()?,
            content_retention_days: self.content_retention_days,
            archive_files: self.archive_files.clone(),
            purge_ledger: self.purge_ledger.clone(),
            frozen_load: self.frozen_load,
            writer_lock: self.writer_lock.clone(),
            capture_source: std::cell::Cell::new(self.capture_source.get()),
            revision: self.revision.clone(),
            analytics_ready: self.analytics_ready.clone(),
            record_batch: Default::default(),
        })
    }

    /// Checkpoint before releasing the database so wake does not have to replay
    /// the collector's WAL. The caller releases all clones first and keeps this
    /// Store's writer lease and analytics state across the idle interval.
    pub fn disconnect_idle(&mut self) -> Result<()> {
        self.conn.execute_batch("CHECKPOINT")?;
        let placeholder =
            Connection::open_in_memory_with_flags(duckdb::Config::default().with("threads", "1")?)?;
        self.conn = placeholder;
        Ok(())
    }

    /// Restore only the native connection. Startup migrations and archive
    /// recovery already ran under the same uninterrupted writer lease.
    pub fn reconnect_idle(&mut self, c: &Config, mb: u32, threads: u32) -> Result<()> {
        anyhow::ensure!(
            std::path::Path::new(&c.storage.duckdb_path).is_file(),
            "Parked database is missing"
        );
        let conn = Connection::open_with_flags(
            &c.storage.duckdb_path,
            duckdb::Config::default()
                .with("autoinstall_known_extensions", "false")?
                .with("autoload_known_extensions", "false")?
                .with("memory_limit", format!("{mb}MB"))?
                .with("threads", threads.to_string())?,
        )?;
        crate::time_sql::register(&conn)?;
        crate::search_index::register(&conn)?;
        // Keep the placeholder until the reopened database can actually serve reads.
        conn.query_row("SELECT EXISTS(SELECT 1 FROM records LIMIT 1)", [], |r| {
            r.get::<_, bool>(0)
        })?;
        self.conn = conn;
        Ok(())
    }
    pub fn analytics_revision(&self) -> AnalyticsRevision {
        self.revision.clone()
    }
    pub(crate) fn commit_analytics(&self) -> duckdb::Result<()> {
        self.revision
            .commit(None, || self.conn.execute_batch("COMMIT"))
    }
    pub(crate) fn commit_read_model(&self, tx: duckdb::Transaction<'_>) -> duckdb::Result<()> {
        self.revision.commit(None, || tx.commit())
    }
    /// Build the dashboard read model before opening the service's reader pool.
    pub fn enable_analytics(&self) -> Result<()> {
        if self.analytics_ready() {
            crate::quota::refresh_windows(self)?;
        } else {
            crate::read_model::initialize(self)?;
            self.analytics_ready.set(true);
        }
        Ok(())
    }
    pub(crate) fn enable_import_analytics(&mut self, c: &Config) -> Result<()> {
        if !self.analytics_ready() {
            crate::read_model::initialize_import(self, c)?;
            self.analytics_ready.set(true);
        }
        Ok(())
    }
    pub(crate) fn analytics_ready(&self) -> bool {
        self.analytics_ready.get()
    }
    pub(crate) fn begin_record_batch(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        self.record_batch.replace(Some(Vec::new()));
        Ok(())
    }
    pub(crate) fn commit_record_batch(&self) -> Result<()> {
        let ids = self.record_batch.take().expect("record batch was started");
        let commit = (|| {
            let changes = if self.analytics_ready() {
                crate::read_model::refresh_records(self, &ids)?
            } else if ids.is_empty() {
                Some(Vec::new())
            } else {
                None
            };
            self.revision
                .commit(changes, || self.conn.execute_batch("COMMIT"))?;
            Ok(())
        })();
        if commit.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        commit
    }
    pub(crate) fn rollback_record_batch(&self) -> duckdb::Result<()> {
        self.record_batch.take();
        self.conn.execute_batch("ROLLBACK")
    }
    pub fn revisions(
        &self,
        instance: &str,
        project: Option<&str>,
    ) -> Result<std::collections::HashMap<(String, String), String>> {
        let map = |r: &duckdb::Row<'_>| Ok(((r.get(0)?, r.get(1)?), r.get(2)?));
        if let Some(project) = project {
            let index = crate::cold::record_index_source(&self.conn)?;
            let mut stmt = self.conn.prepare(&format!(
                "WITH member AS MATERIALIZED (
                   SELECT kind,source_id FROM {index} WHERE instance_id=? AND project_id=?
                 ), keys AS (
                   SELECT kind,source_id FROM member
                   UNION ALL SELECT 'message',source_id FROM member WHERE kind IN ('prompt','answer')
                 )
                 SELECT s.kind,s.source_id,s.revision FROM source_revisions s
                 SEMI JOIN keys USING(kind,source_id) WHERE s.instance_id=?"
            ))?;
            return Ok(stmt
                .query_map(params![instance, project, instance], map)?
                .collect::<duckdb::Result<_>>()?);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT kind,source_id,revision FROM source_revisions WHERE instance_id=?")?;
        Ok(stmt
            .query_map([instance], map)?
            .collect::<duckdb::Result<_>>()?)
    }
    pub fn save_revision(
        &self,
        instance: &str,
        kind: &str,
        source: &str,
        revision: &str,
    ) -> Result<()> {
        let sql = if self.frozen_load {
            "MERGE INTO source_revisions r USING (VALUES (?,?,?,?)) v(instance_id,kind,source_id,revision)
             ON r.instance_id=v.instance_id AND r.kind=v.kind AND r.source_id=v.source_id
             WHEN MATCHED THEN UPDATE SET revision=v.revision WHEN NOT MATCHED THEN INSERT VALUES (v.instance_id,v.kind,v.source_id,v.revision)"
        } else {
            "INSERT INTO source_revisions VALUES (?,?,?,?) ON CONFLICT(instance_id,kind,source_id) DO UPDATE SET revision=excluded.revision"
        };
        self.conn
            .prepare_cached(sql)?
            .execute(params![instance, kind, source, revision])?;
        Ok(())
    }
    pub fn set(&self, k: &str, v: &str) -> Result<()> {
        self.conn
            .prepare_cached("INSERT INTO settings VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")?
            .execute(params![k, v])?;
        Ok(())
    }
    pub fn blocked(&self, thread: &str, project: &str, date: &str) -> Result<bool> {
        let n:i64=self.conn.query_row("SELECT count(*) FROM tombstones WHERE (scope='thread' AND source_id=?) OR (scope='project' AND source_id=?) OR (scope='before' AND source_id>?)",params![thread,project,date],|r|r.get(0))?;
        Ok(n > 0)
    }
    // Source identity and provenance are explicit at this persistence boundary.
    #[allow(clippy::too_many_arguments)]
    pub fn put(
        &self,
        instance: &str,
        kind: &str,
        source: &str,
        project: &str,
        thread: &str,
        run: &str,
        date: &str,
        updated: &str,
        quality: &str,
        version: &str,
        data: Value,
    ) -> Result<bool> {
        let write = || {
            self.put_record(
                instance, kind, source, project, thread, run, date, updated, quality, version, data,
            )
        };
        if !self.analytics_ready() || self.record_batch.borrow().is_some() {
            return write();
        }
        self.begin_record_batch()?;
        match write() {
            Ok(changed) => {
                self.commit_record_batch()?;
                Ok(changed)
            }
            Err(error) => {
                let _ = self.rollback_record_batch();
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn put_record(
        &self,
        instance: &str,
        kind: &str,
        source: &str,
        project: &str,
        thread: &str,
        run: &str,
        date: &str,
        updated: &str,
        quality: &str,
        version: &str,
        mut data: Value,
    ) -> Result<bool> {
        self.strip_expired(kind, date, &mut data);
        let key = id(instance, kind, source);
        let digest = content_digest(&data, project, thread, run, date)?;
        let old: Option<(String, String)> = self
            .conn
            .prepare_cached("SELECT payload_hash,source_updated_at FROM records WHERE id=? UNION ALL SELECT payload_hash,source_updated_at FROM cold_record_keys WHERE id=? AND NOT EXISTS(SELECT 1 FROM records WHERE id=?)")?
            .query_row(params![key,key,key], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok();
        if let Some((old_hash, old_updated)) = old.as_ref()
            && old_hash == &digest
        {
            // Fresh source metadata must not regress just because content is equal.
            if parse_time(old_updated)
                .zip(parse_time(updated))
                .is_some_and(|(old, new)| new > old)
            {
                self.conn
                    .prepare_cached(
                        "UPDATE records SET source_updated_at=?,source_version=? WHERE id=?",
                    )?
                    .execute(params![updated, version, key])?;
                self.conn.prepare_cached("UPDATE cold_record_keys SET source_updated_at=?,source_version=? WHERE id=? AND payload_hash=?")?.execute(params![updated,version,key,digest])?;
                self.update_analytics_metadata(&key, &digest, updated, version)?;
            }
            return Ok(false);
        }
        // Hashing no longer overlaps the payload string or native write buffers.
        let payload = data.to_string();
        let captured = now();
        self.conn.prepare_cached(&format!("INSERT INTO records (id,kind,instance_id,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,payload_hash,data,model,status,tool_name,tool_category,duration_ms,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,total_tokens,usage_status,redacted_characters,json_characters,facts_version,search_text,search_version,cache_write_tokens,exit_code,agent_provider,resolved_model,usage_scope,usage_source,has_subagents,elapsed_ms,preview_doc) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,lower(json_extract_string(?,'$.content_redacted')),?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET {RECORD_UPDATE}"))?.execute(params![key,kind,instance,source,project,thread,run,date,updated,quality,self.capture_source.get(),version,captured,digest,payload,data.get("model").and_then(Value::as_str).or_else(||data.get("requested_model").and_then(Value::as_str)),data.get("status").and_then(Value::as_str),data.get("tool_name").and_then(Value::as_str),data.get("tool_category").and_then(Value::as_str),data.get("duration_ms").and_then(Value::as_i64),data.get("input_tokens").and_then(Value::as_i64),data.get("cached_input_tokens").and_then(Value::as_i64),data.get("output_tokens").and_then(Value::as_i64),data.get("reasoning_tokens").and_then(Value::as_i64),data.get("total_tokens").and_then(Value::as_i64),data.get("usage_status").and_then(Value::as_str),data.get("content_redacted").and_then(Value::as_str).map(|s|s.chars().count() as i64),payload.chars().count() as i64,FACTS_CURRENT,payload,SEARCH_CURRENT,data.get("cache_write_tokens").and_then(Value::as_i64),data.get("exit_code").and_then(Value::as_i64),data.get("provider").and_then(Value::as_str).filter(|s|!s.is_empty()).or_else(||data.get("provider_thread_id").and_then(Value::as_str).and_then(provider_in_id)),data.get("resolved_model").and_then(Value::as_str).filter(|s|!s.is_empty()),data.get("usage_scope").and_then(Value::as_str),data.get("usage_source").and_then(Value::as_str),data.get("has_subagents").and_then(Value::as_bool),elapsed_ms(&data),preview_doc(&data)])?;
        let event_id = hash(&format!("{key}:{digest}"));
        self.conn
            .prepare_cached(
                "INSERT INTO events SELECT ?,?,?,?,?,?,?,?,?,?,?,?,? WHERE NOT EXISTS(SELECT 1 FROM cold_event_keys WHERE event_id=?) ON CONFLICT DO NOTHING",
            )?
            .execute(params![
                event_id,
                key,
                format!("{kind}.observed"),
                date,
                captured,
                digest,
                instance,
                project,
                thread,
                quality,
                self.capture_source.get(),
                version,
                updated,
                event_id
            ])?;
        if let Some(batch) = self.record_batch.borrow_mut().as_mut() {
            batch.push(key);
        }
        Ok(true)
    }

    fn update_analytics_metadata(
        &self,
        id: &str,
        digest: &str,
        updated: &str,
        version: &str,
    ) -> Result<()> {
        if self.analytics_ready() {
            self.conn.prepare_cached("UPDATE analytics_records SET source_updated_at=?,source_version=? WHERE id=? AND payload_hash=?")?.execute(params![updated,version,id,digest])?;
        }
        Ok(())
    }

    /// Content older than the retention window is not kept, whichever path writes it.
    pub(crate) fn strip_expired(&self, kind: &str, date: &str, data: &mut Value) {
        strip_expired_content(self.content_retention_days, kind, date, data);
    }

    /// Writes many records at once with the same rules as `put`: unchanged records are skipped (only fresher source
    /// metadata is kept), changed ones are upserted with an observation event. Rows go through one staging table and
    /// set-based statements instead of a round trip each, which is what makes reading another computer fast.
    /// The caller owns the transaction. Returns how many records changed, counted as one `put` per row would count.
    pub fn put_many(&self, instance: &str, incoming: Vec<Incoming>) -> Result<usize> {
        Ok(self.put_many_changed(instance, incoming)?.len())
    }

    pub(crate) fn put_many_changed(
        &self,
        instance: &str,
        incoming: Vec<Incoming>,
    ) -> Result<Vec<String>> {
        // Copies of one record in a batch are written in order, as with one `put` each: every version leaves its
        // event and a fresher source time is never lost to a later, older copy. A batch is split before a repeat.
        let mut changed = Vec::new();
        let mut part = Vec::with_capacity(incoming.len());
        let mut keys = std::collections::HashSet::new();
        for row in incoming {
            let key = id(instance, &row.kind, &row.source);
            if !keys.insert(key.clone()) {
                changed.extend(self.put_distinct(instance, std::mem::take(&mut part))?);
                keys.clear();
                keys.insert(key);
            }
            part.push(row);
        }
        changed.extend(self.put_distinct(instance, part)?);
        Ok(changed)
    }

    /// `put_many` for rows that are all different records.
    fn put_distinct(&self, instance: &str, incoming: Vec<Incoming>) -> Result<Vec<String>> {
        let stage = self.stage_records(instance, incoming)?;
        self.write_staged_records(&stage)?;
        if let Some(ids) = self.record_batch.borrow_mut().as_mut() {
            ids.extend(stage.ids.iter().cloned());
        } else if self.analytics_ready() {
            let _ = crate::read_model::refresh_records(self, &stage.ids)?;
        }
        Ok(stage.ids)
    }

    fn stage_records(&self, instance: &str, incoming: Vec<Incoming>) -> Result<StagedRecords> {
        struct Ready {
            key: String,
            digest: String,
            row: Incoming,
        }
        let mut ready: Vec<Ready> = Vec::with_capacity(incoming.len());
        for mut row in incoming {
            self.strip_expired(&row.kind, &row.date, &mut row.data);
            let key = id(instance, &row.kind, &row.source);
            let digest = content_digest(&row.data, &row.project, &row.thread, &row.run, &row.date)?;
            ready.push(Ready { key, digest, row });
        }
        if ready.is_empty() {
            return Ok(StagedRecords::default());
        }
        let mut old = std::collections::HashMap::new();
        self.conn
            .execute_batch("CREATE OR REPLACE TEMP TABLE put_many_keys(id VARCHAR)")?;
        {
            let mut keys = self.conn.appender("put_many_keys")?;
            for row in &ready {
                keys.append_row(params![row.key])?;
            }
            keys.flush()?;
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT r.id,r.payload_hash,r.source_updated_at FROM records r JOIN put_many_keys USING(id)
                 UNION ALL SELECT c.id,c.payload_hash,c.source_updated_at FROM cold_record_keys c JOIN put_many_keys USING(id)
                 WHERE NOT EXISTS(SELECT 1 FROM records h WHERE h.id=c.id)"
            )?;
            for row in stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                ))
            })? {
                let (k, v) = row?;
                old.insert(k, v);
            }
        }
        self.conn.execute_batch("DROP TABLE put_many_keys")?;
        let mut changed = Vec::new();
        for r in ready {
            match old.get(&r.key) {
                Some((old_hash, old_updated)) if old_hash == &r.digest => {
                    // Fresh source metadata must not regress just because content is equal.
                    if parse_time(old_updated)
                        .zip(parse_time(&r.row.updated))
                        .is_some_and(|(old, new)| new > old)
                    {
                        self.conn
                            .prepare_cached("UPDATE records SET source_updated_at=?,source_version=? WHERE id=?")?
                            .execute(params![r.row.updated, r.row.version, r.key])?;
                        self.conn.prepare_cached("UPDATE cold_record_keys SET source_updated_at=?,source_version=? WHERE id=? AND payload_hash=?")?.execute(params![r.row.updated, r.row.version, r.key, r.digest])?;
                        self.update_analytics_metadata(
                            &r.key,
                            &r.digest,
                            &r.row.updated,
                            &r.row.version,
                        )?;
                    }
                }
                _ => changed.push(r),
            }
        }
        if changed.is_empty() {
            return Ok(StagedRecords::default());
        }
        self.conn.execute_batch("CREATE OR REPLACE TEMP TABLE put_many_stage AS SELECT id,kind,instance_id,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,payload_hash,CAST(data AS VARCHAR) AS data,model,status,tool_name,tool_category,duration_ms,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,total_tokens,usage_status,redacted_characters,json_characters,facts_version,search_text,search_version,cache_write_tokens,exit_code,agent_provider,resolved_model,usage_scope,usage_source,has_subagents,elapsed_ms,preview_doc FROM records LIMIT 0")?;
        let captured = now();
        {
            let mut appender = self.conn.appender("put_many_stage")?;
            for r in &changed {
                let payload = r.row.data.to_string();
                RecordValues {
                    row: &r.row,
                    key: &r.key,
                    digest: &r.digest,
                    instance,
                    captured: &captured,
                    payload: &payload,
                    search_text: None,
                }
                .with_params(|params| Ok(appender.append_row(params)?))?;
            }
            appender.flush()?;
        }
        Ok(StagedRecords {
            ids: changed.into_iter().map(|r| r.key).collect(),
            has_existing: !old.is_empty(),
        })
    }

    fn write_staged_records(&self, stage: &StagedRecords) -> Result<()> {
        if stage.ids.is_empty() {
            return Ok(());
        }
        let conflict = if stage.has_existing {
            format!(" ON CONFLICT(id) DO UPDATE SET {RECORD_UPDATE}")
        } else {
            String::new()
        };
        let insert = |filter: Option<&str>| -> Result<()> {
            let records = staged_records(filter);
            self.conn
                .execute_batch(&format!(
                    "INSERT INTO records ({RECORD_COLUMNS}) {records}{conflict}"
                ))
                .context("Insert staged hot records")?;
            Ok(())
        };
        // CAST and lower(json_extract_string(...)) allocate separate strings.
        // Bound both the row count and the projected text per SQL statement.
        let widths = self
            .conn
            .prepare("SELECT rowid,strlen(data) FROM put_many_stage ORDER BY rowid")?
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, usize>(1)?))
            })?
            .collect::<duckdb::Result<Vec<_>>>()?;
        let mut end = 0;
        while end < widths.len() {
            let start = end;
            let mut bytes = 0usize;
            while let Some(&(_, width)) = widths.get(end) {
                let projected = width.saturating_mul(2).saturating_add(1024);
                if end > start
                    && (end - start == 256 || bytes.saturating_add(projected) > 1024 * 1024)
                {
                    break;
                }
                bytes = bytes.saturating_add(projected);
                end += 1;
            }
            if start == 0 && end == widths.len() {
                insert(None)?;
            } else {
                let first = widths[start].0;
                let last = widths[end - 1].0;
                let filter = format!("rowid BETWEEN {first} AND {last}");
                insert(Some(&filter))?;
            }
        }
        // Re-observations may already have an event in cold storage.
        let event_conflict = "WHERE NOT EXISTS(SELECT 1 FROM cold_event_keys c WHERE c.event_id=s.event_id) ON CONFLICT DO NOTHING";
        // Releasing the table also releases its overflow strings and dead row groups.
        // A DELETE keeps both around across successive large batches.
        let events = "SELECT sha256(id||':'||payload_hash) AS event_id,id AS entity_id,kind||'.observed' AS event_type,occurred_at,captured_at AS received_at,payload_hash,instance_id,project_id,thread_id,capture_quality,capture_source,source_version,source_updated_at FROM put_many_stage";
        self.conn
            .execute_batch(&format!(
                "INSERT INTO events SELECT * FROM ({events}) s {event_conflict}"
            ))
            .context("Insert staged hot events")?;
        self.conn.execute_batch("DROP TABLE put_many_stage")?;
        Ok(())
    }

    pub(crate) fn save_revisions(
        &self,
        instance: &str,
        revisions: std::collections::HashMap<(&'static str, String), String>,
    ) -> Result<()> {
        if revisions.is_empty() {
            return Ok(());
        }
        if self.frozen_load {
            for ((kind, source), revision) in revisions {
                self.save_revision(instance, kind, &source, &revision)?;
            }
            return Ok(());
        }
        self.conn.execute_batch(
            "CREATE OR REPLACE TEMP TABLE import_revisions(kind VARCHAR, source_id VARCHAR, revision VARCHAR)",
        )?;
        let mut appender = self.conn.appender("import_revisions")?;
        for ((kind, source), revision) in &revisions {
            appender.append_row(params![kind, source, revision])?;
        }
        appender.flush()?;
        drop(appender);
        self.conn.execute(
            "INSERT INTO source_revisions SELECT ?,kind,source_id,revision FROM import_revisions
             ON CONFLICT(instance_id,kind,source_id) DO UPDATE SET revision=excluded.revision",
            [instance],
        )?;
        self.conn.execute_batch("DROP TABLE import_revisions")?;
        Ok(())
    }

    /// The initial writer checks these keys before opening the appender.
    pub(crate) fn append_initial_revisions(
        &self,
        instance: &str,
        revisions: Vec<((&'static str, String), String)>,
    ) -> Result<()> {
        if revisions.is_empty() {
            return Ok(());
        }
        let mut rows = self.conn.appender("source_revisions")?;
        for ((kind, source), revision) in revisions {
            rows.append_row(params![instance, kind, source, revision])?;
        }
        rows.flush()?;
        Ok(())
    }
    pub fn rows(&self, sql: &str, args: &[&dyn duckdb::ToSql]) -> Result<Vec<Value>> {
        let started = std::time::Instant::now();
        let mut stmt = self.conn.prepare(sql)?;
        let mapped = stmt.query_map(args, |r| r.get::<_, String>(0))?;
        decode_rows(mapped, started, |row| Ok(serde_json::from_str(&row)?))
    }
    pub fn stats(&self) -> Result<Value> {
        let read = self.try_clone()?;
        let _snapshot = crate::cold::read_selected(
            &read,
            &["records"],
            &crate::cold::RecordScope {
                materialized: read.analytics_ready(),
                ..Default::default()
            },
        )?;
        read.logical_stats()
    }
    pub(crate) fn logical_stats(&self) -> Result<Value> {
        if self.analytics_ready() {
            self.summary_stats(None)
        } else {
            self.scoped_stats("true", &[])
        }
    }

    pub(crate) fn retain_record_content(&self, days: i64) -> Result<()> {
        if !self.analytics_ready() {
            return retain_content(&self.conn, days);
        }
        let tx = self.conn.unchecked_transaction()?;
        retain_content(&self.conn, days)?;
        crate::read_model::retain_content(self, days)?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn scoped_stats(&self, filter: &str, args: &[&dyn duckdb::ToSql]) -> Result<Value> {
        self.storage_stats(
            &format!("SELECT kind,count(*) n,sum(redacted_characters) chars,
                sum(json_characters) json_chars,min(occurred_at) oldest_at,max(occurred_at) newest_at
                FROM records WHERE {filter} GROUP BY kind"),
            args,
        )
    }
    pub(crate) fn summary_stats(&self, instance: Option<&str>) -> Result<Value> {
        let cutoff =
            (clock() - chrono::Duration::days(self.content_retention_days)).timestamp_micros();
        let input = crate::rollups::storage_input(cutoff, instance);
        if let Some(instance) = instance {
            self.storage_stats(&input, &[&instance, &instance])
        } else {
            self.storage_stats(&input, &[])
        }
    }
    fn storage_stats(&self, input: &str, args: &[&dyn duckdb::ToSql]) -> Result<Value> {
        let mut metrics = self.rows(
            &format!(
                "SELECT CASE WHEN grouping(kind)=0 THEN json_object('table',kind,'rows',sum(n))
                    ELSE json_object('redacted_content_characters',coalesce(sum(chars),0),
                         'normalized_json_characters',coalesce(sum(json_chars),0),
                         'oldest_at',min(oldest_at) FILTER(WHERE kind<>'instance'),
                         'newest_at',max(newest_at) FILTER(WHERE kind<>'instance')) END::VARCHAR
             FROM ({input}) grouped_records GROUP BY GROUPING SETS ((kind),())
             ORDER BY grouping(kind),kind"
            ),
            args,
        )?;
        let mut report = metrics.pop().expect("grand total is always returned");
        let db_bytes = self
            .conn
            .path()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        let segments: Vec<(String, String)> = self
            .conn
            .prepare("SELECT path,sha256 FROM cold_segments ORDER BY generation")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        let archive_bytes = self.archive_files.registered_bytes(&segments)?;
        report["rows"] = json!(metrics);
        report["events"] = json!(crate::cold::event_count(self)?);
        report["duckdb_bytes"] = json!(db_bytes);
        report["archive_bytes"] = json!(archive_bytes);
        report["cold_segments"] = json!(segments.len());
        report["maintenance"] = self
            .setting("storage:maintenance")
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or(Value::Null);
        report["capture_source"] = json!("t3_sqlite_v2");
        Ok(report)
    }

    pub fn purge(&self, scope: &str, source: &str) -> Result<()> {
        anyhow::ensure!(
            ["thread", "project", "before"].contains(&scope),
            "Invalid purge scope"
        );
        let cutoff = if scope == "before" {
            Some(
                parse_time(source)
                    .ok_or_else(|| anyhow::anyhow!("Purge cutoff must be YYYY-MM-DD or RFC3339"))?
                    .to_rfc3339(),
            )
        } else {
            None
        };
        let source = cutoff.as_deref().unwrap_or(source);
        self.conn.execute_batch("BEGIN")?;
        let result = (|| {
            let condition = Self::purge_condition(scope, source)?;
            let index = crate::cold::record_index_source(&self.conn)?;
            let record_ids: Vec<String> = self
                .conn
                .prepare(&format!("SELECT id FROM {index} WHERE {condition}"))?
                .query_map([source], |row| row.get(0))?
                .collect::<duckdb::Result<_>>()?;
            let purged_at = now();
            if let Some(path) = self.purge_ledger_path() {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?;
                // Persist the identities before committing deletion, so older
                // snapshots with obsolete attribution cannot reintroduce them.
                writeln!(
                    file,
                    "{}",
                    json!({"scope":scope,"source_id":source,"purged_at":purged_at,"record_ids":record_ids})
                )?;
                file.sync_all()?;
            }
            self.apply_purge_entry(scope, source, &purged_at, &record_ids)
        })();
        if result.is_ok() {
            self.commit_analytics()?;
            self.conn.execute_batch("CHECKPOINT")?;
        } else {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        result
    }
    fn purge_condition(scope: &str, source: &str) -> Result<&'static str> {
        Ok(match scope {
            "thread" => "thread_id=?",
            "project" => "project_id=?",
            "before" => {
                anyhow::ensure!(parse_time(source).is_some(), "Invalid purge date in ledger");
                "runtrace_time_us(occurred_at)<runtrace_time_us(?)"
            }
            _ => anyhow::bail!("Invalid purge scope in ledger"),
        })
    }
    fn apply_purge_entry(
        &self,
        scope: &str,
        source: &str,
        purged_at: &str,
        record_ids: &[String],
    ) -> Result<()> {
        let condition = Self::purge_condition(scope, source)?;
        let selected_ids: Vec<String>;
        let record_ids = if record_ids.is_empty() {
            // A legacy scope-only ledger can still protect matching identities
            // present now, even when their cold revision had different attribution.
            let index = crate::cold::record_index_source(&self.conn)?;
            selected_ids = self
                .conn
                .prepare(&format!("SELECT id FROM {index} WHERE {condition}"))?
                .query_map([source], |r| r.get(0))?
                .collect::<duckdb::Result<_>>()?;
            selected_ids.as_slice()
        } else {
            record_ids
        };
        self.conn.execute(
            "INSERT INTO tombstones VALUES (?,?,?) ON CONFLICT DO NOTHING",
            params![scope, source, purged_at],
        )?;
        if self.analytics_ready() {
            crate::read_model::purge(self, condition, source, record_ids)?;
        } else {
            crate::read_model::discard_import(self)?;
        }
        // Cold indexes describe immutable physical files, including purged
        // identities. Keep them verifiable; durable tombstones control visibility.
        for record_id in record_ids {
            self.conn
                .prepare_cached(
                    "INSERT INTO tombstones VALUES ('record',?,?) ON CONFLICT DO NOTHING",
                )?
                .execute(params![record_id, purged_at])?;
            self.conn
                .prepare_cached("DELETE FROM records WHERE id=?")?
                .execute([record_id])?;
            self.conn
                .prepare_cached("DELETE FROM request_cost_evidence WHERE turn_id=?")?
                .execute([record_id])?;
            self.conn
                .prepare_cached("DELETE FROM events WHERE entity_id=?")?
                .execute([record_id])?;
        }
        self.conn
            .execute(&format!("DELETE FROM records WHERE {condition}"), [source])?;
        self.conn
            .execute(&format!("DELETE FROM events WHERE {condition}"), [source])?;
        Ok(())
    }
    fn purge_ledger_path(&self) -> Option<std::path::PathBuf> {
        self.purge_ledger.clone()
    }
    /// The current installation's purge ledger also protects restoration of older snapshots.
    pub fn apply_purge_ledger(&self) -> Result<()> {
        use std::io::BufRead;
        let Some(path) = self.purge_ledger_path().filter(|p| p.exists()) else {
            return Ok(());
        };
        for line in std::io::BufReader::new(std::fs::File::open(path)?).lines() {
            let entry: Value = serde_json::from_str(&line?)?;
            let scope = entry["scope"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid purge ledger"))?;
            let source = entry["source_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid purge ledger"))?;
            let record_ids: Vec<String> = match entry.get("record_ids") {
                None => Vec::new(), // Older ledgers retain their original scope semantics.
                Some(Value::Array(ids)) => ids
                    .iter()
                    .map(|id| {
                        id.as_str().map(str::to_owned).ok_or_else(|| {
                            anyhow::anyhow!("Invalid record identity in purge ledger")
                        })
                    })
                    .collect::<Result<_>>()?,
                _ => anyhow::bail!("Invalid record identities in purge ledger"),
            };
            self.apply_purge_entry(
                scope,
                source,
                entry["purged_at"].as_str().unwrap_or(""),
                &record_ids,
            )?;
        }
        Ok(())
    }
}
pub fn parse_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
        .or_else(|| {
            ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"]
                .into_iter()
                .find_map(|format| chrono::NaiveDateTime::parse_from_str(value, format).ok())
                .map(|d| d.and_utc())
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        })
}
pub fn time_before(a: &str, b: &str) -> bool {
    parse_time(a).zip(parse_time(b)).is_some_and(|(a, b)| a < b)
}

/// How far each record's derived columns are filled, stored in `facts_version`. A record only moves forward, one step
/// per pass, except that retention clears content and sends it back to the start:
///
/// ```text
/// FACTS_NONE (0 or NULL) --hydrate_facts--> FACTS_BASE (1) --hydrate_more_facts--> FACTS_CURRENT (3)
///                                           (2 = an older build's second step; it also moves to FACTS_CURRENT)
/// any --retain_content--> FACTS_NONE
/// ```
/// `put` writes new records at FACTS_CURRENT directly. Opening the database runs every pass, so serving always reads
/// FACTS_CURRENT rows. `search_version` is the same idea for the search cache, with one current stage.
pub const FACTS_NONE: i32 = 0;
pub const FACTS_BASE: i32 = 1;
/// The second step of builds before the list view existed. Kept so their databases still move forward.
pub const FACTS_OLD_SECOND: i32 = 2;
/// What an upsert of a record replaces when the record already exists. Shared by `put` and `put_many`.
const RECORD_UPDATE: &str = "data=excluded.data,payload_hash=excluded.payload_hash,source_updated_at=excluded.source_updated_at,captured_at=excluded.captured_at,capture_quality=excluded.capture_quality,source_version=excluded.source_version,project_id=excluded.project_id,thread_id=excluded.thread_id,run_id=excluded.run_id,occurred_at=excluded.occurred_at,model=excluded.model,status=excluded.status,tool_name=excluded.tool_name,tool_category=excluded.tool_category,duration_ms=excluded.duration_ms,input_tokens=excluded.input_tokens,cached_input_tokens=excluded.cached_input_tokens,output_tokens=excluded.output_tokens,reasoning_tokens=excluded.reasoning_tokens,total_tokens=excluded.total_tokens,usage_status=excluded.usage_status,redacted_characters=excluded.redacted_characters,json_characters=excluded.json_characters,facts_version=excluded.facts_version,search_text=excluded.search_text,search_version=excluded.search_version,cache_write_tokens=excluded.cache_write_tokens,exit_code=excluded.exit_code,agent_provider=excluded.agent_provider,resolved_model=excluded.resolved_model,usage_scope=excluded.usage_scope,usage_source=excluded.usage_source,has_subagents=excluded.has_subagents,elapsed_ms=excluded.elapsed_ms,preview_doc=excluded.preview_doc";

pub(crate) fn content_expired(days: i64, kind: &str, date: &str) -> bool {
    ["prompt", "answer", "tool", "agent"].contains(&kind)
        && parse_time(date).is_some_and(|t| t < retention_cutoff(days))
}

pub(crate) fn strip_expired_content(days: i64, kind: &str, date: &str, data: &mut Value) {
    if content_expired(days, kind, date)
        && let Some(object) = data.as_object_mut()
    {
        object.remove("content_redacted");
        object.remove("content_ciphertext");
    }
}

pub(crate) const RECORD_COLUMNS: &str = "id,kind,instance_id,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,payload_hash,data,model,status,tool_name,tool_category,duration_ms,input_tokens,cached_input_tokens,output_tokens,reasoning_tokens,total_tokens,usage_status,redacted_characters,json_characters,facts_version,search_text,search_version,cache_write_tokens,exit_code,agent_provider,resolved_model,usage_scope,usage_source,has_subagents,elapsed_ms,preview_doc";

#[derive(Default)]
struct StagedRecords {
    ids: Vec<String>,
    has_existing: bool,
}

fn staged_records(filter: Option<&str>) -> String {
    let columns = RECORD_COLUMNS
        .replace(",data,", ",CAST(data AS JSON) AS data,")
        .replace(
            ",search_text,",
            ",lower(json_extract_string(data,'$.content_redacted')) AS search_text,",
        );
    let filter = filter.map_or(String::new(), |predicate| format!(" WHERE {predicate}"));
    format!("SELECT {columns} FROM put_many_stage{filter}")
}

/// One record for `Store::put_many`, with the provenance `put` takes as arguments.
pub struct Incoming {
    pub kind: String,
    pub source: String,
    pub project: String,
    pub thread: String,
    pub run: String,
    pub date: String,
    pub updated: String,
    pub quality: String,
    pub version: String,
    pub capture_source: &'static str,
    pub data: Value,
}

pub(crate) struct RecordValues<'a> {
    pub row: &'a Incoming,
    pub key: &'a str,
    pub digest: &'a str,
    pub instance: &'a str,
    pub captured: &'a str,
    pub payload: &'a str,
    pub search_text: Option<&'a str>,
}

impl RecordValues<'_> {
    pub fn with_params<T>(
        self,
        write: impl FnOnce(&[&dyn duckdb::ToSql]) -> Result<T>,
    ) -> Result<T> {
        let record = self;
        let data = &record.row.data;
        write(params![
            record.key,
            record.row.kind,
            record.instance,
            record.row.source,
            record.row.project,
            record.row.thread,
            record.row.run,
            record.row.date,
            record.row.updated,
            record.row.quality,
            record.row.capture_source,
            record.row.version,
            record.captured,
            record.digest,
            record.payload,
            data.get("model")
                .and_then(Value::as_str)
                .or_else(|| data.get("requested_model").and_then(Value::as_str)),
            data.get("status").and_then(Value::as_str),
            data.get("tool_name").and_then(Value::as_str),
            data.get("tool_category").and_then(Value::as_str),
            data.get("duration_ms").and_then(Value::as_i64),
            data.get("input_tokens").and_then(Value::as_i64),
            data.get("cached_input_tokens").and_then(Value::as_i64),
            data.get("output_tokens").and_then(Value::as_i64),
            data.get("reasoning_tokens").and_then(Value::as_i64),
            data.get("total_tokens").and_then(Value::as_i64),
            data.get("usage_status").and_then(Value::as_str),
            data.get("content_redacted")
                .and_then(Value::as_str)
                .map(|s| s.chars().count() as i64),
            record.payload.chars().count() as i64,
            FACTS_CURRENT,
            record.search_text,
            SEARCH_CURRENT,
            data.get("cache_write_tokens").and_then(Value::as_i64),
            data.get("exit_code").and_then(Value::as_i64),
            data.get("provider")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| data
                    .get("provider_thread_id")
                    .and_then(Value::as_str)
                    .and_then(provider_in_id)),
            data.get("resolved_model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            data.get("usage_scope").and_then(Value::as_str),
            data.get("usage_source").and_then(Value::as_str),
            data.get("has_subagents").and_then(Value::as_bool),
            elapsed_ms(data),
            preview_doc(data),
        ])
    }
}

/// The fingerprint that decides whether a record changed: its data with its attribution, without encrypted bytes
/// (only whether they are present), so re-encryption alone is not a change.
pub(crate) fn content_digest(
    data: &Value,
    project: &str,
    thread: &str,
    run: &str,
    date: &str,
) -> Result<String> {
    let mut digest = sha2::Sha256::new();
    if let Some(object) = data.as_object() {
        // Preserve the original sorted JSON without cloning wide document
        // strings just to add or remove a few top-level fields.
        let mut canonical: BTreeMap<_, _> = object
            .iter()
            .map(|(key, value)| (key.as_str(), value))
            .collect();
        let attribution =
            json!({"project_id":project,"thread_id":thread,"run_id":run,"occurred_at":date});
        let content_encrypted = json!(
            canonical
                .remove("content_ciphertext")
                .is_some_and(|v| !v.is_null())
        );
        let path_encrypted = json!(
            canonical
                .remove("repository_path_encrypted")
                .is_some_and(|v| !v.is_null())
        );
        canonical.insert("_source_attribution", &attribution);
        canonical.insert("_encrypted_content_present", &content_encrypted);
        canonical.insert("_encrypted_repository_path_present", &path_encrypted);
        serde_json::to_writer(&mut digest, &canonical)?;
    } else {
        serde_json::to_writer(&mut digest, data)?;
    }
    Ok(hex::encode(digest.finalize()))
}

pub const FACTS_CURRENT: i32 = 3;
pub const SEARCH_CURRENT: i32 = 2;

/// Writes the stage names above into a statement, so the SQL says which stage it means instead of a bare number.
fn stages(sql: &str) -> String {
    sql.replace("{FACTS_NONE}", &FACTS_NONE.to_string())
        .replace("{FACTS_BASE}", &FACTS_BASE.to_string())
        .replace("{FACTS_OLD_SECOND}", &FACTS_OLD_SECOND.to_string())
        .replace("{FACTS_CURRENT}", &FACTS_CURRENT.to_string())
        .replace("{SEARCH_CURRENT}", &SEARCH_CURRENT.to_string())
}

/// Populate metadata in small chunks. This never changes original captured JSON.
pub fn hydrate_facts(conn: &Connection) -> Result<()> {
    loop {
        let ids: Vec<String> = conn
            .prepare(&stages(
                "SELECT id FROM records WHERE facts_version={FACTS_NONE} OR facts_version IS NULL LIMIT 128",
            ))?
            .query_map([], |r| r.get(0))?
            .collect::<duckdb::Result<_>>()?;
        if ids.is_empty() {
            break;
        }
        let placeholders = std::iter::repeat_n("?", ids.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "WITH extracted AS (SELECT id,json_extract_string(data,['$.model','$.requested_model','$.status','$.tool_name','$.tool_category','$.duration_ms','$.input_tokens','$.cached_input_tokens','$.output_tokens','$.reasoning_tokens','$.total_tokens','$.usage_status','$.content_redacted']) f,length(data::VARCHAR) json_len FROM records WHERE id IN ({placeholders})) UPDATE records r SET model=coalesce(e.f[1],e.f[2]),status=e.f[3],tool_name=e.f[4],tool_category=e.f[5],duration_ms=try_cast(e.f[6] AS BIGINT),input_tokens=try_cast(e.f[7] AS BIGINT),cached_input_tokens=try_cast(e.f[8] AS BIGINT),output_tokens=try_cast(e.f[9] AS BIGINT),reasoning_tokens=try_cast(e.f[10] AS BIGINT),total_tokens=CASE WHEN e.f[12]='complete' THEN try_cast(e.f[11] AS BIGINT) ELSE NULL END,usage_status=e.f[12],redacted_characters=length(e.f[13]),json_characters=e.json_len,facts_version={FACTS_BASE} FROM extracted e WHERE r.id=e.id"
        );
        let sql = stages(&sql);
        conn.execute(&sql, duckdb::params_from_iter(ids))?;
    }
    hydrate_more_facts(conn)
}

/// The later analytic columns and the list view (version 3), filled in one pass for rows written before they existed or restored from an older snapshot.
pub fn hydrate_more_facts(conn: &Connection) -> Result<()> {
    let pending: i64 = conn.query_row(
        &stages(
            "SELECT count(*) FROM records WHERE facts_version IN ({FACTS_BASE},{FACTS_OLD_SECOND})",
        ),
        [],
        |r| r.get(0),
    )?;
    if pending == 0 {
        return Ok(());
    }
    // In slices of rows, because one pass over every document can exceed the service's query memory.
    let sql = "UPDATE records SET  cache_write_tokens=try_cast(json_extract_string(data,'$.cache_write_tokens') AS BIGINT),  exit_code=try_cast(json_extract_string(data,'$.exit_code') AS BIGINT),  agent_provider=coalesce(nullif(json_extract_string(data,'$.provider'),''),nullif(regexp_extract(coalesce(json_extract_string(data,'$.provider_thread_id'),''),'(?:^|:)provider:([^:]+)',1),'')),  resolved_model=nullif(json_extract_string(data,'$.resolved_model'),''),  usage_scope=json_extract_string(data,'$.usage_scope'),  usage_source=json_extract_string(data,'$.usage_source'),  has_subagents=try_cast(json_extract_string(data,'$.has_subagents') AS BOOLEAN),  elapsed_ms=CASE WHEN duration_ms>=0 THEN duration_ms WHEN (runtrace_epoch_ms(json_extract_string(data,'$.completed_at'))-runtrace_epoch_ms(json_extract_string(data,'$.started_at')))>=0 THEN (runtrace_epoch_ms(json_extract_string(data,'$.completed_at'))-runtrace_epoch_ms(json_extract_string(data,'$.started_at'))) END,  preview_doc=json_merge_patch(json_merge_patch(data,'{\"content_ciphertext\":null,\"repository_path_encrypted\":null,\"content_redacted\":null}'),json_object('content_redacted',left(json_extract_string(data,'$.content_redacted'),512),'content_truncated',length(json_extract_string(data,'$.content_redacted'))>512))::VARCHAR,  facts_version={FACTS_CURRENT} WHERE facts_version IN ({FACTS_BASE},{FACTS_OLD_SECOND})";
    let sql = stages(sql);
    // The bounds are written into the statement: as parameters they are not used to narrow the scan, and every slice reads the whole table.
    tracing::info!(
        operation = "hydrate_more_facts",
        pending_rows = pending,
        "Filling analytic columns"
    );
    let mut done = 0;
    loop {
        // Restored rows can have transaction-local rowids near 2^62. Advance
        // between actual pending rows instead of walking the empty numeric gap.
        let start: Option<i64> = conn.query_row(
            &stages("SELECT min(rowid) FROM records WHERE facts_version IN ({FACTS_BASE},{FACTS_OLD_SECOND})"),
            [],
            |r| r.get(0),
        )?;
        let Some(start) = start else { break };
        done += conn.execute(
            &format!("{sql} AND rowid>={start} AND rowid<{}", start + 10_000),
            [],
        )?;
        if done % 50_000 < 10_000 {
            tracing::info!(
                operation = "hydrate_more_facts",
                done_rows = done,
                total_rows = pending
            );
        }
    }
    Ok(())
}

/// The agent named in a provider id such as provider-thread:provider:codex:native-thread:abc.
fn provider_in_id(id: &str) -> Option<&str> {
    let at = if let Some(rest) = id.strip_prefix("provider:") {
        rest
    } else {
        &id[id.find(":provider:")? + ":provider:".len()..]
    };
    at.split(':').next().filter(|s| !s.is_empty())
}

/// The list view of a record, as the version 3 backfill writes it: no full text or encrypted fields, and the first 512 characters of the text.
pub fn preview_doc(data: &Value) -> String {
    let Some(object) = data.as_object() else {
        return data.to_string();
    };
    let mut doc: BTreeMap<_, _> = object
        .iter()
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    let text = match doc.remove("content_redacted") {
        Some(Value::String(text)) => Some(Cow::Borrowed(text.as_str())),
        Some(Value::Null) | None => None,
        Some(other) => Some(Cow::Owned(other.to_string())),
    };
    doc.remove("content_ciphertext");
    doc.remove("repository_path_encrypted");
    let preview;
    let truncated;
    if let Some(text) = text {
        let mut chars = text.chars();
        preview = Value::String(chars.by_ref().take(512).collect());
        truncated = Value::Bool(chars.next().is_some());
        doc.insert("content_truncated", &truncated);
        doc.insert("content_redacted", &preview);
    }
    serde_json::to_string(&doc).expect("JSON values serialize")
}

#[cfg(test)]
#[test]
fn wide_document_keeps_canonical_digest_and_preview() -> Result<()> {
    let text = "é".repeat(513);
    let data = json!({
        "content_ciphertext":"encrypted", "repository_path_encrypted":null,
        "content_redacted":text, "_source_attribution":"input value",
        "_encrypted_content_present":false, "other":{"array":[null,2]}
    });
    let canonical = json!({
        "_encrypted_content_present":true, "_encrypted_repository_path_present":false,
        "_source_attribution":{"project_id":"p","thread_id":"t","run_id":"r","occurred_at":"d"},
        "content_redacted":text, "other":{"array":[null,2]}
    });
    assert_eq!(
        content_digest(&data, "p", "t", "r", "d")?,
        hash(&canonical.to_string())
    );
    assert_eq!(
        preview_doc(&data),
        json!({
            "_encrypted_content_present":false, "_source_attribution":"input value",
            "content_redacted":"é".repeat(512), "content_truncated":true,
            "other":{"array":[null,2]}
        })
        .to_string()
    );
    Ok(())
}

/// How long a record ran: its own duration, else the time between its start and end.
fn elapsed_ms(data: &Value) -> Option<i64> {
    if let Some(d) = data
        .get("duration_ms")
        .and_then(Value::as_i64)
        .filter(|d| *d >= 0)
    {
        return Some(d);
    }
    let at = |k: &str| {
        data.get(k)
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    };
    let ms = (at("completed_at")? - at("started_at")?).num_milliseconds();
    (ms >= 0).then_some(ms)
}

/// Exact comparison without building a hash table containing all conversation content.
/// The relation is an internal SQL identifier, never supplied by an API/MCP client.
pub fn verify_original_records(conn: &Connection, prior: &str) -> Result<i64> {
    anyhow::ensure!(prior == "prior.records", "Unexpected comparison relation");
    let mut different = 0;
    let end: i64 = conn.query_row("SELECT greatest(coalesce((SELECT max(rowid) FROM records),-1),coalesce((SELECT max(rowid) FROM prior.records),-1))+1", [], |r| r.get(0))?;
    let cols = "id,kind,instance_id,source_id,project_id,thread_id,run_id,occurred_at,source_updated_at,capture_quality,capture_source,source_version,captured_at,payload_hash,data";
    // Additive migrations preserve physical order. Sequential ranges avoid
    // decompressing random large string blocks repeatedly through ID indexes.
    // An equal backup with a different physical order conservatively fails.
    for start in (0..end).step_by(128) {
        let read = |table: &str| -> Result<Vec<Vec<Option<String>>>> {
            let sql =
                format!("SELECT {cols} FROM {table} WHERE rowid>=? AND rowid<? ORDER BY rowid");
            let mut stmt = conn.prepare(&sql)?;
            Ok(stmt
                .query_map(params![start, start + 128], |row| {
                    (0..15).map(|i| row.get::<_, Option<String>>(i)).collect()
                })?
                .collect::<duckdb::Result<_>>()?)
        };
        let current = read("records")?;
        let old = read(prior)?;
        different += current.iter().zip(&old).filter(|(a, b)| a != b).count() as i64
            + current.len().abs_diff(old.len()) as i64;
        if start % 8192 == 0 {
            tracing::info!(
                operation = "verify_original_records",
                row_count = (start + 128).min(end),
                total_rows = end
            );
        }
    }
    Ok(different)
}

/// Version 2 caches DuckDB lowercase of stored redacted JSON. Each update is atomic; an
/// interrupted migration resumes from search_version without exposing partial reads.
pub fn hydrate_search(conn: &Connection) -> Result<()> {
    loop {
        let start: Option<i64> = conn.query_row(
            &stages("SELECT min(rowid) FROM records WHERE search_version IS DISTINCT FROM {SEARCH_CURRENT}"),
            [],
            |r| r.get(0),
        )?;
        let Some(start) = start else { break };
        conn.execute(
            &stages("UPDATE records SET search_text=lower(json_extract_string(data,'$.content_redacted')),search_version={SEARCH_CURRENT} WHERE rowid>=? AND rowid<? AND (search_version IS DISTINCT FROM {SEARCH_CURRENT})"),
            params![start, start + 512])?;
    }
    Ok(())
}

/// Clear every copy of expired content in one statement, including derived caches.
pub fn retain_content(conn: &Connection, days: i64) -> Result<()> {
    // The cutoff is worked out here: date arithmetic on time-zone-aware values needs DuckDB's ICU extension, which is not built in.
    let cutoff = retention_cutoff(days).to_rfc3339();
    conn.execute(&stages("UPDATE records SET data=json_merge_patch(data,'{\"content_redacted\":null,\"content_ciphertext\":null}'),search_text=NULL,search_version={SEARCH_CURRENT},facts_version={FACTS_NONE} WHERE kind IN ('prompt','answer','tool','agent') AND runtrace_time_us(occurred_at) < runtrace_time_us(?) AND (json_extract_string(data,'$.content_redacted') IS NOT NULL OR json_extract_string(data,'$.content_ciphertext') IS NOT NULL OR search_text IS NOT NULL OR json_extract_string(preview_doc,'$.content_redacted') IS NOT NULL)"), [cutoff])?;
    hydrate_facts(conn)
}
