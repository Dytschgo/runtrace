mod projections;

use crate::{
    config::Config,
    privacy,
    storage::{Incoming, Store, id, now},
};
use anyhow::{Context, Result};
use projections::Projection;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    rc::Rc,
    time::{Duration, Instant},
};
pub fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
fn terminal(v: &Value) -> bool {
    [
        "completed",
        "failed",
        "cancelled",
        "interrupted",
        "rolled_back",
    ]
    .contains(&text(v, "status"))
}
#[derive(Default, Clone)]
pub struct Options {
    pub project: Option<String>,
    pub since: Option<String>,
    pub dry_run: bool,
    pub thread_limit: Option<usize>,
    /// Exclusive offline backfills publish each committed batch to cold storage.
    pub archive_batches: bool,
    /// The caller guarantees the SQLite file is a frozen, checkpointed copy.
    pub immutable_source_readers: Option<u16>,
    /// The default offline load can parallelize the final checkpoint.
    pub parallel_checkpoint: bool,
}
pub fn lineage(id: &str, threads: &HashMap<String, Value>) -> (String, usize, bool) {
    let mut cur = id.to_string();
    let mut seen = std::collections::HashSet::new();
    let mut depth = 0;
    while let Some(v) = threads.get(&cur) {
        if !seen.insert(cur.clone()) {
            return (cur, depth, false);
        }
        if v.pointer("/lineage/relationshipToParent")
            .and_then(Value::as_str)
            != Some("subagent")
        {
            break;
        }
        let Some(parent) = v.pointer("/lineage/parentThreadId").and_then(Value::as_str) else {
            return (cur, depth, false);
        };
        cur = parent.into();
        depth += 1;
    }
    let known = threads.contains_key(&cur);
    (cur, depth, known)
}
fn pending_spill_prefix(c: &Config) -> String {
    format!("cold:pending:{}:", privacy::hash(&c.source.instance_id))
}
/// Full offline recovery includes queues whose projects were deleted or whose
/// original import selected threads without an explicit project.
fn resume_instance_spills(c: &Config, s: &Store) -> Result<bool> {
    let keys: Vec<String> = s
        .conn
        .prepare("SELECT key FROM settings WHERE starts_with(key,?) ORDER BY key")?
        .query_map([pending_spill_prefix(c)], |r| r.get(0))?
        .collect::<duckdb::Result<_>>()?;
    for key in &keys {
        resume_pending_spill(c, s, key)?;
    }
    Ok(!keys.is_empty())
}
/// Hot commits and their pending publication intent are atomic. Publication and
/// acknowledgement are idempotent, including a restart between those two steps.
fn resume_pending_spill(c: &Config, s: &Store, key: &str) -> Result<()> {
    let pending: Option<String> = s.conn.query_row(
        "SELECT (SELECT value FROM settings WHERE key=?)",
        [key],
        |r| r.get(0),
    )?;
    let Some(pending) = pending else {
        return Ok(());
    };
    let ids: Vec<String> = serde_json::from_str(&pending)?;
    anyhow::ensure!(
        ids.len() <= 1000,
        "Pending cold batch exceeds its row bound"
    );
    crate::cold::spill_committed(c, s, &ids).context("Publish the committed import batch")?;
    s.conn.execute("DELETE FROM settings WHERE key=?", [key])?;
    Ok(())
}

#[derive(Default)]
struct ImportBatch {
    records: Vec<Incoming>,
    revisions: HashMap<(&'static str, String), String>,
    content_bytes: usize,
    hot_bytes: usize,
    changed: usize,
    writes: Duration,
    spills: Duration,
    commits: usize,
}

impl ImportBatch {
    fn full(&self, initial: bool) -> bool {
        let rows = if initial { 4096 } else { 1000 };
        self.records.len() >= rows
            || self.revisions.len() >= rows
            || self.content_bytes >= 4 * 1024 * 1024
            || (initial && self.hot_bytes >= 768 * 1024)
    }

    fn write(&mut self, s: &Store, instance: &str) -> Result<Vec<String>> {
        let records = std::mem::take(&mut self.records);
        let mut keys = HashSet::with_capacity(records.len());
        let duplicate = records
            .iter()
            .any(|r| !keys.insert((r.kind.as_str(), r.source.as_str())));
        let changed = if duplicate {
            // Legacy projections can repeat a payload ID. In this case keep
            // each distinct observation in the original source order.
            let mut changed = Vec::new();
            for r in records {
                if s.put(
                    instance, &r.kind, &r.source, &r.project, &r.thread, &r.run, &r.date,
                    &r.updated, &r.quality, &r.version, r.data,
                )? {
                    changed.push(id(instance, &r.kind, &r.source));
                }
            }
            changed
        } else {
            s.put_many_changed(instance, records)?
        };
        s.save_revisions(instance, std::mem::take(&mut self.revisions))?;
        self.changed += changed.len();
        self.content_bytes = 0;
        self.hot_bytes = 0;
        Ok(changed)
    }

    fn commit(
        &mut self,
        c: &Config,
        s: &Store,
        pending_spill_key: Option<&str>,
        progress_project: Option<&str>,
        checkpoint: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            !pause_path(c).exists(),
            "Capture paused; current import transaction rolled back"
        );
        if self.records.is_empty() && self.revisions.is_empty() && checkpoint.is_none() {
            return Ok(());
        }
        let start = Instant::now();
        s.begin_record_batch()?;
        let result = (|| {
            let changed = self.write(s, &c.source.instance_id)?;
            self.save_progress(c, s, changed.len(), progress_project, checkpoint)?;
            if let Some(key) = pending_spill_key.filter(|_| !changed.is_empty()) {
                s.set(key, &serde_json::to_string(&changed)?)?;
            }
            Ok::<_, anyhow::Error>(changed)
        })();
        let changed = match result {
            Ok(changed) => {
                s.commit_record_batch()
                    .context("Commit imported records and analytics")?;
                changed
            }
            Err(error) => {
                let _ = s.rollback_record_batch();
                return Err(error);
            }
        };
        self.writes += start.elapsed();
        self.commits += 1;
        if let Some(key) = pending_spill_key.filter(|_| !changed.is_empty()) {
            let start = Instant::now();
            resume_pending_spill(c, s, key)?;
            self.spills += start.elapsed();
        }
        tracing::trace!(
            target: "runtrace_import_profile",
            operation = "import_batch_profile",
            cumulative_write_ms = self.writes.as_millis() as u64,
            cumulative_spill_ms = self.spills.as_millis() as u64,
            batch_rows = changed.len(),
        );
        Ok(())
    }

    fn save_progress(
        &self,
        c: &Config,
        s: &Store,
        changed: usize,
        progress_project: Option<&str>,
        checkpoint: Option<&str>,
    ) -> Result<()> {
        if let Some(project) = progress_project.filter(|_| changed != 0) {
            let key = format!("collector_progress:{}", c.source.instance_id);
            let mut progress = s
                .setting(&key)
                .and_then(|v| serde_json::from_str::<Value>(&v).ok())
                .unwrap_or(json!({}));
            progress["project_id"] = json!(project);
            progress["committed_changes_in_project"] = json!(self.changed);
            progress["last_committed_at"] = json!(now());
            s.set(&key, &progress.to_string())?;
        }
        if let Some(checkpoint) = checkpoint {
            s.conn.execute("INSERT INTO checkpoints VALUES (?,?,?) ON CONFLICT(instance_id) DO UPDATE SET source_updated_at=excluded.source_updated_at,last_successful_sync_at=excluded.last_successful_sync_at",duckdb::params![c.source.instance_id,checkpoint,now()])?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ThreadSnapshot {
    version: i64,
    lineage: Rc<LineageMap>,
    projects: HashMap<String, Vec<String>>,
}

type ThreadMap = BTreeMap<String, Value>;
type LineageMap = HashMap<String, Value>;

fn load_threads(
    source: &rusqlite::Connection,
    o: &Options,
    snapshot: Option<&mut ThreadSnapshot>,
) -> Result<(Rc<LineageMap>, ThreadMap, u64)> {
    let version = if snapshot.is_some() {
        source.query_row("PRAGMA data_version", [], |r| r.get(0))?
    } else {
        0
    };
    if let Some(snapshot) = snapshot.as_deref().filter(|s| s.version == version)
        && let Some(project) = &o.project
    {
        let mut selected = ThreadMap::new();
        for raw in snapshot.projects.get(project).into_iter().flatten() {
            let thread: Value = serde_json::from_str(raw)?;
            selected.insert(text(&thread, "id").into(), thread);
        }
        return Ok((Rc::clone(&snapshot.lineage), selected, 0));
    }
    let has_project_column = source
        .prepare("PRAGMA table_info(orchestration_v2_projection_threads)")?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|n| n == "project_id");
    let project_column = if has_project_column {
        "project_id"
    } else {
        "NULL"
    };
    let mut stmt = source.prepare(&format!(
        "SELECT payload_json,{project_column} FROM orchestration_v2_projection_threads ORDER BY updated_at"
    ))?;
    let mut rows = stmt.query([])?;
    let mut all = HashMap::new();
    let mut selected = ThreadMap::new();
    let mut selected_rows = 0;
    let mut projects: HashMap<String, Vec<String>> = HashMap::new();
    let mut foreign_errors = 0;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        let project: Option<String> = row.get(1)?;
        let thread: Value = match serde_json::from_str(&raw) {
            Ok(thread) => thread,
            Err(_)
                if o.project
                    .as_ref()
                    .zip(project.as_ref())
                    .is_some_and(|(wanted, actual)| wanted != actual) =>
            {
                foreign_errors += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let id = text(&thread, "id");
        let project = text(&thread, "projectId");
        all.insert(id.into(), json!({"lineage":thread.get("lineage")}));
        if snapshot.is_some() {
            projects.entry(project.into()).or_default().push(raw);
        }
        if o.project.as_ref().is_none_or(|p| p == project)
            && selected_rows < o.thread_limit.unwrap_or(usize::MAX)
        {
            selected_rows += 1;
            selected.insert(id.into(), thread);
        }
    }
    let all = Rc::new(all);
    // A malformed payload can fail one project and be foreign to another.
    // Preserve that distinction by retrying the original read in that case.
    if let Some(snapshot) = snapshot
        && foreign_errors == 0
    {
        *snapshot = ThreadSnapshot {
            version,
            lineage: Rc::clone(&all),
            projects,
        };
    }
    Ok((all, selected, foreign_errors))
}

fn open_source(c: &Config, immutable: bool) -> Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    let location = if immutable {
        flags |= OpenFlags::SQLITE_OPEN_URI;
        let mut uri = String::from("file:");
        let path = std::path::absolute(&c.source.sqlite_path)?;
        let path = path.to_str().context("Source path is not UTF-8")?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        for byte in path.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
                uri.push(char::from(byte));
            } else {
                use std::fmt::Write as _;
                write!(uri, "%{byte:02X}")?;
            }
        }
        uri.push_str("?mode=ro&immutable=1");
        uri
    } else {
        c.source.sqlite_path.clone()
    };
    let source = rusqlite::Connection::open_with_flags(location, flags)
        .context("Cannot open T3 SQLite read-only; check source.sqlite_path")?;
    source.busy_timeout(Duration::from_secs(5))?;
    Ok(source)
}

struct SourceSnapshot {
    catalog: rusqlite::Connection,
    readers: Vec<rusqlite::Connection>,
}

impl SourceSnapshot {
    fn open(c: &Config, o: &Options) -> Result<Self> {
        let immutable = o.immutable_source_readers.is_some();
        let readers = o.immutable_source_readers.map_or_else(
            || {
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(16)
            },
            usize::from,
        );
        let observer = open_source(c, immutable)?;
        let version =
            || observer.query_row("PRAGMA main.data_version", [], |row| row.get::<_, i64>(0));

        // SQLite reports intervening commits through data_version on the same
        // observing connection. A read on each connection pins its WAL view.
        // Accept the group only if no commit crossed the pinning interval.
        // The observer stays in autocommit so it can see the latest commit.
        for _ in 0..3 {
            let before = version()?;
            let catalog = Self::pin(c, immutable)?;
            let readers = (0..readers)
                .map(|_| Self::pin(c, immutable))
                .collect::<Result<Vec<_>>>()?;
            if immutable || version()? == before {
                return Ok(Self { catalog, readers });
            }
        }
        tracing::debug!(target: "runtrace_import_profile", operation = "single_source_snapshot");
        Ok(Self {
            catalog: Self::pin(c, immutable)?,
            readers: Vec::new(),
        })
    }

    fn pin(c: &Config, immutable: bool) -> Result<rusqlite::Connection> {
        let source = open_source(c, immutable)?;
        source.execute_batch("BEGIN")?;
        source.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)",
            [],
            |_| Ok(()),
        )?;
        Ok(source)
    }
}

struct InitialImport<'a> {
    parquet: crate::cold::ImportParquet<'a>,
    seen: ImportIdentities,
    revision_keys: ImportIdentities,
    instance_digest: Option<String>,
    hot_cutoff: Option<i64>,
    progress_key: String,
    pristine: bool,
    stream_analytics: bool,
}

#[derive(Default)]
struct ImportIdentities(HashMap<String, HashSet<String>>);

impl ImportIdentities {
    fn insert(&mut self, kind: &str, source: String) -> bool {
        if let Some(sources) = self.0.get_mut(kind) {
            return sources.insert(source);
        }
        self.0.insert(kind.to_owned(), HashSet::from([source]));
        true
    }
}

impl<'a> InitialImport<'a> {
    fn empty(s: &Store) -> Result<bool> {
        Ok(s.conn.query_row(
            "SELECT NOT (EXISTS(FROM records) OR EXISTS(FROM events) OR EXISTS(FROM cold_record_keys) OR EXISTS(FROM cold_event_keys) OR EXISTS(FROM source_revisions))",
            [], |row| row.get(0),
        )?)
    }

    fn progress_key(c: &Config, o: &Options) -> Result<String> {
        Ok(format!(
            "cold:initial:{}",
            privacy::hash(&serde_json::to_string(&(
                &c.source.instance_id,
                &c.source.sqlite_path,
                &o.project,
                o.thread_limit
            ))?)
        ))
    }

    fn open(c: &Config, s: &'a Store, o: &Options, collector: bool) -> Result<Option<Self>> {
        if o.dry_run || o.since.is_some() || (!o.archive_batches && !collector) {
            return Ok(None);
        }
        let empty = Self::empty(s)?;
        let progress_key = Self::progress_key(c, o)?;
        if !empty && s.setting(&progress_key).is_none() {
            return Ok(None);
        }
        if s.frozen_load {
            s.defer_frozen_indexes()?;
        }
        let mut initial = Self {
            hot_cutoff: (!s.frozen_load).then(|| {
                (crate::storage::clock() - chrono::Duration::days(c.storage.hot_retention_days))
                    .timestamp_micros()
            }),
            progress_key,
            pristine: empty,
            stream_analytics: crate::read_model::begin_import(s, empty)?,
            seen: ImportIdentities::default(),
            revision_keys: ImportIdentities::default(),
            instance_digest: None,
            parquet: crate::cold::ImportParquet::open(&s.conn)?,
        };
        if !empty {
            for (kind, source) in s.revisions(&c.source.instance_id, None)?.into_keys() {
                initial.revision_keys.insert(&kind, source);
            }
            let index = crate::cold::record_index_source(&s.conn)?;
            let sql =
                format!("SELECT kind,source_id,payload_hash FROM {index} WHERE instance_id=?");
            for row in s
                .conn
                .prepare(&sql)?
                .query_map([&c.source.instance_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
            {
                let (kind, source, digest) = row?;
                if kind == "instance" && source == c.source.instance_id {
                    initial.instance_digest = Some(digest);
                }
                initial.seen.insert(&kind, source);
            }
        }
        if o.archive_batches {
            s.conn.execute_batch(
                "DROP INDEX IF EXISTS records_kind_time; DROP INDEX IF EXISTS records_thread",
            )?;
        }
        s.set(&initial.progress_key, "in_progress")?;
        Ok(Some(initial))
    }

    fn finish(mut self, s: &Store, report: &Value) -> Result<()> {
        self.parquet.flush(s)?;
        self.parquet.release_reservations(&s.conn)?;
        if !s.frozen_load && completed(report) {
            s.conn
                .execute("DELETE FROM settings WHERE key=?", [&self.progress_key])?;
        }
        Ok(())
    }

    fn commit(
        &mut self,
        c: &Config,
        s: &Store,
        batch: &mut ImportBatch,
        project: Option<&str>,
        checkpoint: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            !pause_path(c).exists(),
            "Capture paused; current import transaction rolled back"
        );
        let instance = batch
            .records
            .iter()
            .find(|r| r.kind == "instance")
            .map(|r| {
                crate::storage::content_digest(&r.data, &r.project, &r.thread, &r.run, &r.date)
            })
            .transpose()?;
        if instance.is_some() && instance == self.instance_digest {
            batch.records.retain(|r| r.kind != "instance");
        }
        // A repeated projection identity must retain its normal observation and update semantics.
        // A failed commit may have made rows durable. Later batches must check
        // these identities even if this attempt returns an error.
        let mut repeated = false;
        for row in &batch.records {
            repeated |= !self.seen.insert(&row.kind, row.source.clone());
        }
        if repeated {
            self.parquet.flush(s)?;
            if self.stream_analytics {
                crate::read_model::discard_import(s)?;
                self.stream_analytics = false;
            }
            for (kind, source) in batch.revisions.keys() {
                self.revision_keys.insert(kind, source.clone());
            }
            batch.commit(c, s, None, project, checkpoint)?;
        } else {
            let start = Instant::now();
            let incoming = std::mem::take(&mut batch.records);
            let changed = incoming.len();
            batch.changed += changed;
            batch.content_bytes = 0;
            batch.hot_bytes = 0;
            let revisions = std::mem::take(&mut batch.revisions);
            let (fresh, existing): (Vec<_>, Vec<_>) = revisions
                .into_iter()
                .partition(|((kind, source), _)| self.revision_keys.insert(kind, source.clone()));
            crate::cold::publish_import(
                c,
                s,
                incoming,
                self.hot_cutoff,
                &mut self.parquet,
                self.stream_analytics,
                || {
                    s.append_initial_revisions(&c.source.instance_id, fresh)
                        .context("Write initial import revisions")?;
                    for ((kind, source), revision) in existing {
                        s.save_revision(&c.source.instance_id, kind, &source, &revision)
                            .context("Refresh initial import revision")?;
                    }
                    batch.save_progress(c, s, changed, project, checkpoint)
                },
            )?;
            batch.spills += start.elapsed();
            batch.commits += 1;
        }
        if instance.is_some() && instance != self.instance_digest {
            // Later projects may omit this row only after it is durable.
            self.parquet.flush(s)?;
            self.instance_digest = instance;
        }
        Ok(())
    }
}

type Revisions = HashMap<(String, String), String>;

struct ProjectState {
    checkpoint: String,
    revisions: Revisions,
    overrides: HashMap<String, String>,
    tombstones: Vec<Value>,
    capture_source: &'static str,
}

impl ProjectState {
    fn load(c: &Config, s: &Store, project: Option<&str>, initial: bool) -> Result<Self> {
        let (checkpoint, revisions) = if initial {
            (String::new(), HashMap::new())
        } else {
            // A project must never inherit another project's freshness watermark.
            let index = crate::cold::record_index_source(&s.conn)?;
            let checkpoint = s.conn.query_row(
                &format!("SELECT source_updated_at FROM {index} WHERE instance_id=? AND (? IS NULL OR project_id=?) AND kind<>'instance' ORDER BY runtrace_time_us(source_updated_at) DESC NULLS LAST LIMIT 1"),
                duckdb::params![c.source.instance_id, project, project], |r| r.get::<_,String>(0),
            ).unwrap_or_default();
            (
                checkpoint,
                s.revisions(&c.source.instance_id, project)
                    .context("Load project source revisions")?,
            )
        };
        let overrides = s
            .conn
            .prepare("SELECT substr(key,9),value FROM settings WHERE starts_with(key,'privacy:')")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<duckdb::Result<_>>()?;
        Ok(Self {
            checkpoint,
            revisions,
            overrides,
            tombstones: s.rows(
                "SELECT json_object('scope',scope,'id',source_id)::VARCHAR FROM tombstones",
                &[],
            )?,
            capture_source: s.capture_source.get(),
        })
    }
}
fn import_project(
    c: &Config,
    s: &Store,
    o: &Options,
    source: &rusqlite::Connection,
    snapshot_readers: Option<&mut [rusqlite::Connection]>,
    thread_snapshot: Option<&mut ThreadSnapshot>,
    initial: Option<&mut InitialImport<'_>>,
) -> Result<Value> {
    if pause_path(c).exists() || c.capture.default_policy == "disabled" {
        return Ok(json!({"paused":true}));
    }
    let pending_spill_key = format!(
        "{}{}",
        pending_spill_prefix(c),
        privacy::hash(&serde_json::to_string(&o.project)?)
    );
    if o.archive_batches && !o.dry_run {
        resume_pending_spill(c, s, &pending_spill_key)?;
    }
    let pristine = initial.as_ref().is_some_and(|initial| initial.pristine);
    let state = ProjectState::load(c, s, o.project.as_deref(), pristine)?;
    let first = initial.is_some();
    let hot_cutoff = initial.as_ref().and_then(|initial| initial.hot_cutoff);
    let mut initial = initial;
    decode_project(
        c,
        o,
        source,
        snapshot_readers,
        thread_snapshot,
        &state,
        first,
        hot_cutoff,
        |batch, project, checkpoint| match initial.as_deref_mut() {
            Some(initial) => initial.commit(c, s, batch, project, checkpoint),
            None => batch.commit(
                c,
                s,
                o.archive_batches.then_some(pending_spill_key.as_str()),
                project,
                checkpoint,
            ),
        },
    )
}

// Expired text still needs the same hashes and redaction counts.
fn protection_policy<'a>(
    c: &Config,
    initial: bool,
    policy: &'a str,
    kind: &str,
    date: &str,
) -> &'a str {
    if initial
        && policy == "redacted_only"
        && crate::storage::content_expired(c.storage.content_retention_days, kind, date)
    {
        "metadata_only"
    } else {
        policy
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_project(
    c: &Config,
    o: &Options,
    source: &rusqlite::Connection,
    mut snapshot_readers: Option<&mut [rusqlite::Connection]>,
    thread_snapshot: Option<&mut ThreadSnapshot>,
    state: &ProjectState,
    initial: bool,
    hot_cutoff: Option<i64>,
    mut flush: impl FnMut(&mut ImportBatch, Option<&str>, Option<&str>) -> Result<()>,
) -> Result<Value> {
    let started = Instant::now();
    // Keep incremental projects on fresh transactions. The initial import
    // uses the read transaction already pinned with its projection readers.
    let transaction = snapshot_readers
        .is_none()
        .then(|| source.unchecked_transaction())
        .transpose()?;
    let source = transaction.as_deref().unwrap_or(source);
    let version = std::path::Path::new(&c.source.sqlite_path)
        .parent()
        .and_then(|p| std::fs::read_to_string(p.join("server-runtime.json")).ok())
        .and_then(|x| serde_json::from_str::<Value>(&x).ok())
        .map(|v| text(&v, "serverVersion").to_string())
        .unwrap_or("unknown".into());
    let (all, selected, foreign_thread_errors) = load_threads(source, o, thread_snapshot)?;
    let mut run_map = BTreeMap::new();
    Projection {
        columns: "p.payload_json",
        from: "orchestration_v2_projection_runs p",
        filter: "",
        order: " ORDER BY p.ordinal,p.rowid",
    }
    .visit(
        source,
        snapshot_readers.as_deref_mut(),
        &selected,
        |_, row| Ok(row.get::<_, String>(0)?),
        |_, raw| {
            let v: Value = serde_json::from_str(&raw)?;
            run_map.insert(text(&v, "id").to_string(), v);
            Ok(())
        },
    )?;
    // Attempts are separate projection rows. A run's ordinal is its position in
    // the conversation, and must never be mistaken for a retry count.
    let mut attempts: HashMap<String, Vec<Value>> = HashMap::new();
    let attempts_supported = table_exists(source, "orchestration_v2_projection_run_attempts")?;
    if attempts_supported {
        let mut stmt = source.prepare("SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id=? ORDER BY attempt_ordinal,attempt_id")?;
        for tid in selected.keys() {
            let rows = stmt.query_map([tid], |r| r.get::<_, String>(0))?;
            for row in rows {
                let value: Value = serde_json::from_str(&row?)?;
                attempts
                    .entry(text(&value, "runId").into())
                    .or_default()
                    .push(value);
            }
        }
    }
    let source_index_time = started.elapsed();
    let revisions = &state.revisions;
    // A catch-up pass reads payloads only after a revision cache miss.
    let inline_payload = revisions.is_empty();
    let payload_column = if inline_payload { ",payload_json" } else { "" };
    let policies: HashMap<_, _> = selected
        .values()
        .map(|t| {
            let project = text(t, "projectId");
            let policy = state
                .overrides
                .get(project)
                .map(|p| effective_policy(&c.capture.default_policy, p))
                .unwrap_or_else(|| c.capture.default_policy.clone());
            (project.to_string(), policy)
        })
        .collect();
    let all_tombstones = &state.tombstones;
    let key = if c.capture.default_policy == "full_encrypted" {
        Some(privacy::key(false)?)
    } else {
        None
    };
    let record_tombstones: std::collections::HashSet<String> = all_tombstones
        .iter()
        .filter(|t| t["scope"] == "record")
        .filter_map(|t| t["id"].as_str().map(str::to_owned))
        .collect();
    let tombstones: Vec<&Value> = all_tombstones
        .iter()
        .filter(|t| t["scope"] != "record")
        .collect();
    let mut batch = ImportBatch::default();
    let skipped = std::cell::Cell::new(0usize);
    let cached = std::cell::Cell::new(0usize);
    let mut newest = state.checkpoint.clone();
    let mut privacy_time = Duration::ZERO;
    let result = (|| {
        let mut put = |kind: &str,
                       v: &Value,
                       mut data: Value,
                       quality: &str,
                       date: &str,
                       thread: &str,
                       project: &str,
                       run: &str,
                       revision: Option<(&'static str, &str, String)>|
         -> Result<()> {
            if let Some((kind, source, hash)) = revision.filter(|_| !o.dry_run) {
                batch.revisions.insert((kind, source.into()), hash);
            }
            let disabled = policies
                .get(project)
                .is_some_and(|policy| policy == "disabled")
                || (!project.is_empty()
                    && !policies.contains_key(project)
                    && state
                        .overrides
                        .get(project)
                        .is_some_and(|p| p == "disabled"));
            if !disabled {
                let updated = text(v, "updatedAt");
                let updated = if updated.is_empty() { date } else { updated };
                if updated > newest.as_str() {
                    newest = updated.into();
                }
                let source = text(v, "id");
                if (!record_tombstones.is_empty()
                    && record_tombstones.contains(&id(&c.source.instance_id, kind, source)))
                    || tombstones.iter().any(|t| match t["scope"].as_str() {
                        Some("thread") => t["id"] == thread,
                        Some("project") => t["id"] == project,
                        Some("before") => t["id"]
                            .as_str()
                            .is_some_and(|d| crate::storage::time_before(date, d)),
                        _ => false,
                    })
                {
                    skipped.set(skipped.get() + 1);
                } else if !o.dry_run {
                    if initial {
                        crate::storage::strip_expired_content(
                            c.storage.content_retention_days,
                            kind,
                            date,
                            &mut data,
                        );
                    }
                    // Keep transactions bounded for tools with megabytes of retained text.
                    let texts = ["content_redacted", "content_ciphertext"]
                        .into_iter()
                        .filter_map(|field| data.get(field).and_then(Value::as_str));
                    let content = texts.clone().map(str::len).sum::<usize>();
                    let bytes = 2048usize.saturating_add(content);
                    batch.content_bytes = batch.content_bytes.saturating_add(bytes);
                    if hot_cutoff.is_some_and(|cutoff| {
                        crate::storage::parse_time(date)
                            .is_none_or(|at| at.timestamp_micros() >= cutoff)
                    }) && (content <= crate::cold::IMPORT_HOT_DOCUMENT_CHARS
                        || texts.map(|s| s.chars().count()).sum::<usize>()
                            <= crate::cold::IMPORT_HOT_DOCUMENT_CHARS)
                    {
                        batch.hot_bytes = batch.hot_bytes.saturating_add(bytes);
                    }
                    batch.records.push(Incoming {
                        kind: kind.into(),
                        source: source.into(),
                        project: project.into(),
                        thread: thread.into(),
                        run: run.into(),
                        date: date.into(),
                        updated: updated.into(),
                        quality: quality.into(),
                        version: version.clone(),
                        capture_source: state.capture_source,
                        data,
                    });
                }
            }
            if batch.full(initial) {
                flush(&mut batch, Some(project), None)?;
            }
            Ok(())
        };
        let has_root = source
            .prepare("PRAGMA table_info(projection_projects)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|n| n == "workspace_root");
        let root_column = if has_root { "workspace_root" } else { "''" };
        let mut stmt=source.prepare(&format!("SELECT project_id,title,created_at,updated_at,{root_column} FROM projection_projects WHERE deleted_at IS NULL"))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (id, title, created, updated, root) = row?;
            if o.project.as_ref().is_some_and(|p| p != &id) {
                continue;
            }
            let policy = policies
                .get(&id)
                .cloned()
                .or_else(|| {
                    state
                        .overrides
                        .get(&id)
                        .map(|p| effective_policy(&c.capture.default_policy, p))
                })
                .unwrap_or(c.capture.default_policy.clone());
            let revision = privacy::hash(&format!(
                "project4:{version}:{updated}:{policy}:{}",
                chrono::Utc::now().date_naive()
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("project".into(), id.clone())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let mut data = json!({"name":privacy::redact(&title).0,"t3_project_id":id,"repository_path_hash":privacy::hash(&root),"repository_root_alias":std::path::Path::new(&root).file_name().map(|s|s.to_string_lossy().to_string()),"git_remote_hash":null,"git_remote_alias":null,"logical_project_id":null,"current_branch":null});
            if !root.is_empty() && std::path::Path::new(&root).is_dir() {
                let git = |args: &[&str]| {
                    std::process::Command::new("git")
                        .arg("-C")
                        .arg(&root)
                        .args(args)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .and_then(|o| String::from_utf8(o.stdout).ok())
                        .map(|s| s.trim().to_string())
                };
                if let Some(remote) = git(&["config", "--get", "remote.origin.url"]) {
                    let canonical = canonical_remote(&remote);
                    data["git_remote_hash"] = json!(privacy::hash(&canonical));
                    data["logical_project_id"] = json!(privacy::hash(&canonical));
                    data["git_remote_alias"] = json!(privacy::redact(&canonical).0);
                }
                data["current_branch"] = git(&["symbolic-ref", "--short", "HEAD"])
                    .map(|s| json!(privacy::redact(&s).0))
                    .unwrap_or(Value::Null);
                if policy == "full_encrypted" {
                    data["repository_path_encrypted"] = json!(privacy::encrypt(
                        &root,
                        key.as_ref()
                            .ok_or_else(|| anyhow::anyhow!("Encryption key required"))?
                    )?);
                }
            }
            put(
                "project",
                &json!({"id":id,"updatedAt":updated}),
                data,
                "partial",
                &created,
                "",
                &id,
                "",
                Some(("project", &id, revision)),
            )?;
        }
        for (id, t) in &selected {
            let (root, depth, known) = lineage(id, &all);
            let policy = policies
                .get(text(t, "projectId"))
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            let revision = privacy::hash(&format!(
                "thread4:{version}:{policy}:{}:{root}:{depth}:{known}",
                t
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("thread".into(), id.clone())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let rel = t
                .pointer("/lineage/relationshipToParent")
                .and_then(Value::as_str);
            let typ = if rel == Some("subagent") {
                "child"
            } else if t.pointer("/lineage/parentThreadId").is_some() {
                "primary"
            } else {
                "unknown"
            };
            let data = json!({"title":privacy::redact(text(t,"title")).0,"thread_type":typ,"parent_thread_id":t.pointer("/lineage/parentThreadId"),"root_thread_id":root,"depth":depth,"lineage_resolved":known,"relationship_to_parent":rel,"branch":privacy::redact(text(t,"branch")).0,"worktree_available":!text(t,"worktreePath").is_empty(),"model":t.pointer("/modelSelection/model"),"archived_at":t.get("archivedAt"),"tool_coverage":"partial","token_usage":null});
            put(
                "thread",
                t,
                data,
                "partial",
                text(t, "createdAt"),
                id,
                text(t, "projectId"),
                "",
                Some(("thread", id, revision)),
            )?;
        }
        // Later phases use selected threads, not the complete lineage index.
        drop(all);
        for r in run_map.values() {
            let tid = text(r, "threadId");
            let Some(t) = selected.get(tid) else { continue };
            let policy = policies
                .get(text(t, "projectId"))
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            let attempt_summary = attempt_summary(attempts.get(text(r, "id")), attempts_supported);
            let revision = privacy::hash(&format!("run5:{version}:{policy}:{r}:{attempt_summary}"));
            if o.since.as_deref() != Some("")
                && revisions.get(&("run".into(), text(r, "id").into())) == Some(&revision)
            {
                cached.set(cached.get() + 1);
                continue;
            }
            let data = json!({"duration_ms":duration_ms(r),"provider":r.get("providerInstanceId"),"requested_model":r.pointer("/modelSelection/model"),"resolved_model":null,"status":r.get("status"),"started_at":r.get("startedAt"),"completed_at":r.get("completedAt"),"user_message_id":r.get("userMessageId"),"attempts":attempt_summary,"input_tokens":null,"cached_input_tokens":null,"output_tokens":null,"reasoning_tokens":null,"total_tokens":null});
            put(
                "run",
                r,
                data,
                "partial",
                text(r, "requestedAt"),
                tid,
                text(t, "projectId"),
                text(r, "id"),
                Some(("run", text(r, "id"), revision)),
            )?;
        }
        // Persisted run summaries own their attempt data. Release the source
        // payloads before messages and tools can trigger further cold spills.
        let attempt_ordinals: HashMap<_, _> = attempts
            .into_values()
            .flatten()
            .filter_map(|a| {
                let turn = a["providerTurnId"].as_str().filter(|id| !id.is_empty())?;
                Some((turn.to_owned(), a["attemptOrdinal"].as_u64()?))
            })
            .collect();
        let mut message_payload = source.prepare(
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?",
        )?;
        enum Message<T> {
            Ignored,
            Skipped,
            Cached,
            Decoded(T),
            Deferred(String, String, String),
        }
        let decode_message = |tid: &str,
                              mid: String,
                              updated: &str,
                              rid: String,
                              read: &mut dyn FnMut(&str) -> Result<Value>|
         -> Result<_> {
            let t = &selected[tid];
            let project = text(t, "projectId");
            let policy = policies
                .get(project)
                .map(String::as_str)
                .unwrap_or(&c.capture.default_policy);
            if policy == "disabled" {
                return Ok(Message::Ignored);
            }
            let run = run_map.get(&rid);
            if run.is_none_or(|r| !terminal(r)) {
                return Ok(Message::Skipped);
            }
            if o.since
                .as_ref()
                .is_some_and(|d| !d.is_empty() && crate::storage::time_before(updated, d))
            {
                return Ok(Message::Ignored);
            }
            let revision = privacy::hash(&format!(
                "adapter4:{version}:{updated}:{}:{}:{policy}",
                run.map(|r| text(r, "status")).unwrap_or(""),
                run.map(|r| text(r, "completedAt")).unwrap_or("")
            ));
            if o.since.as_deref() != Some("")
                && revisions.get(&("message".to_string(), mid.clone())) == Some(&revision)
            {
                return Ok(Message::Cached);
            }
            let mut m = read(&mid)?;
            if m.get("streaming") == Some(&Value::Bool(true)) {
                return Ok(Message::Skipped);
            }
            let role = text(&m, "role");
            if !["user", "assistant"].contains(&role) {
                return Ok(Message::Ignored);
            }
            let privacy_started = Instant::now();
            let kind = if role == "user" { "prompt" } else { "answer" };
            let body = match m["text"].take() {
                Value::String(body) => body,
                _ => String::new(),
            };
            let protected = privacy::protect_owned_text(
                body,
                protection_policy(c, initial, policy, kind, text(&m, "createdAt")),
                key.as_ref(),
            )?;
            let protection = privacy_started.elapsed();
            let mut data = protected.into_data();
            data["source_message_id"] = m["id"].clone();
            data["model"] = run
                .and_then(|r| r.pointer("/modelSelection/model"))
                .cloned()
                .unwrap_or(Value::Null);
            data["status"] = run.map(|r| r["status"].clone()).unwrap_or(Value::Null);
            data["prompt_id"] = run
                .map(|r| r["userMessageId"].clone())
                .unwrap_or(Value::Null);
            data["prompt_type"] = json!(if t
                .pointer("/lineage/relationshipToParent")
                .and_then(Value::as_str)
                == Some("subagent")
            {
                if run.and_then(|r| r.get("ordinal")).and_then(Value::as_i64) == Some(1) {
                    "subagent_task"
                } else {
                    "unknown"
                }
            } else if m.get("createdBy").and_then(Value::as_str) == Some("user") {
                if run.and_then(|r| r.get("ordinal")).and_then(Value::as_i64) == Some(1) {
                    "primary"
                } else {
                    "follow_up"
                }
            } else {
                "unknown"
            });
            let date = text(&m, "createdAt").to_owned();
            let metadata = json!({"id":m.get("id"),"updatedAt":m.get("updatedAt")});
            Ok(Message::Decoded((
                kind, metadata, data, date, mid, rid, revision, protection,
            )))
        };
        Projection {
            columns: &format!("p.message_id,p.updated_at,p.run_id{payload_column}"),
            from: "orchestration_v2_projection_messages p",
            filter: "",
            order: " ORDER BY p.created_at,p.message_id",
        }
        .visit(
            source,
            snapshot_readers.as_deref_mut().filter(|_| inline_payload),
            &selected,
            |tid, row| {
                let mid: String = row.get(0)?;
                let updated: String = row.get(1)?;
                let rid = row.get::<_, Option<String>>(2)?.unwrap_or_default();
                if inline_payload {
                    match row.get_ref(3)? {
                        rusqlite::types::ValueRef::Null => {}
                        rusqlite::types::ValueRef::Text(raw) => {
                            return decode_message(tid, mid, &updated, rid, &mut |_| {
                                Ok(serde_json::from_slice(raw)?)
                            });
                        }
                        _ => return Err(rusqlite::types::FromSqlError::InvalidType.into()),
                    }
                }
                Ok(Message::Deferred(mid, updated, rid))
            },
            |tid, message| {
                let message = match message {
                    Message::Deferred(mid, updated, rid) => {
                        decode_message(tid, mid, &updated, rid, &mut |mid| {
                            read_payload(None, &mut message_payload, mid)
                        })?
                    }
                    decoded => decoded,
                };
                match message {
                    Message::Deferred(..) => unreachable!("Deferred message has been decoded"),
                    Message::Ignored => {}
                    Message::Skipped => skipped.set(skipped.get() + 1),
                    Message::Cached => cached.set(cached.get() + 1),
                    Message::Decoded((
                        kind,
                        metadata,
                        data,
                        date,
                        mid,
                        rid,
                        revision,
                        protection,
                    )) => {
                        privacy_time += protection;
                        put(
                            kind,
                            &metadata,
                            data,
                            "partial",
                            &date,
                            tid,
                            text(&selected[tid], "projectId"),
                            &rid,
                            Some(("message", &mid, revision)),
                        )?;
                    }
                }
                Ok(())
            },
        )?;
        let provider_scan_started = std::time::Instant::now();
        let mut provider_put_ms = 0u128;
        let mut provider_rows = 0u64;
        if table_exists(source, "orchestration_v2_projection_provider_turns")?
            && table_exists(source, "orchestration_v2_projection_nodes")?
        {
            Projection {
                columns: "p.payload_json,n.run_id,p.provider_turn_id",
                from: "orchestration_v2_projection_provider_turns p LEFT JOIN orchestration_v2_projection_nodes n ON p.node_id=n.node_id",
                filter: "",
                order: " ORDER BY p.rowid",
            }
            .visit(
                source, snapshot_readers.as_deref_mut(), &selected,
                |_, row| Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    row.get::<_, String>(2)?,
                )),
                |tid, (raw, rid, source_id)| {
                    let t = &selected[tid];
                    let run = run_map.get(&rid);
                    let policy = policies
                        .get(text(t, "projectId"))
                        .map(String::as_str)
                        .unwrap_or(&c.capture.default_policy);
                    // Hash exact payload + linkage evidence, not timestamps alone: usage
                    // corrections and run/model relinks must invalidate unchanged turns.
                    // A turn in a provider's own sub-agent thread has no run, so it takes the model its thread names.
                    let thread_model = t
                        .pointer("/modelSelection/model")
                        .filter(|m| m.as_str().is_some_and(|s| !s.is_empty()));
                    let requested = run
                        .and_then(|r| r.pointer("/modelSelection/model"))
                        .filter(|m| m.as_str().is_some_and(|s| !s.trim().is_empty()));
                    let fallback = if run.is_none() { thread_model } else { None };
                    let attempt_ordinal = attempt_ordinals.get(&source_id);
                    // The thread's model only joins the revision when it is used, so every other turn keeps its cache.
                    let revision = privacy::hash(&format!(
                        "provider_turn4:{version}:{policy}:{rid}:{raw}:{}{}:{attempt_ordinal:?}",
                        run.map(Value::to_string).unwrap_or_default(),
                        fallback
                            .map(|m| format!(":thread-model:{m}"))
                            .unwrap_or_default()
                    ));
                    if o.since.as_deref() != Some("")
                        && revisions.get(&("model_turn".into(), source_id.clone()))
                            == Some(&revision)
                    {
                        cached.set(cached.get() + 1);
                        return Ok(());
                    }
                    let v: Value = serde_json::from_str(&raw)?;
                    if !terminal(&v) {
                        return Ok(());
                    }
                    let usage = v.get("turnTokenUsage").cloned().unwrap_or(Value::Null);
                    let mut data = token_fields(&usage);
                    data["provider"] = run
                        .map(|r| r["providerInstanceId"].clone())
                        .unwrap_or(Value::Null);
                    data["requested_model"] =
                        requested.or(fallback).cloned().unwrap_or(Value::Null);
                    let (model, model_source) = turn_model(&v, &usage);
                    data["resolved_model"] = json!(model);
                    data["status"] = v["status"].clone();
                    data["duration_ms"] = duration_ms(&v);
                    if data["resolved_model"].is_string() {
                        data["model"] = data["resolved_model"].clone();
                        data["model_source"] = json!(model_source);
                    } else {
                        data["model"] = data["requested_model"].clone();
                    }
                    if fallback.is_some() && !data["resolved_model"].is_string() {
                        data["model_source"] = json!("thread");
                    }
                    if let Some(ordinal) = attempt_ordinal {
                        data["attempt_ordinal"] = json!(ordinal);
                    }
                    data["started_at"] = v["startedAt"].clone();
                    data["completed_at"] = v["completedAt"].clone();
                    data["node_id"] = v["nodeId"].clone();
                    data["provider_thread_id"] = v["providerThreadId"].clone();
                    if text(&v["nativeTurnRef"], "strength") == "strong" {
                        data["native_turn_id"] = v["nativeTurnRef"]["nativeId"].clone();
                        if text(&v["nativeTurnRef"], "driver") == "codex" {
                            let last = &v["tokenUsage"];
                            // The Codex projection carries the latest request's usage
                            // separately from the sum across all requests in the turn.
                            data["codex_last_request"] = json!({
                                "input": last["inputTokens"].as_i64(),
                                "cached": last["cachedInputTokens"].as_i64(),
                                "output": last["outputTokens"].as_i64(),
                                "reasoning": last["reasoningOutputTokens"].as_i64(),
                                "total": last["usedTokens"].as_i64(),
                                "at": last["updatedAt"].as_str(),
                                "multiple_models": usage["models"].as_array().is_some_and(|m| m.len() > 1),
                            });
                        }
                    }
                    data["prompt_id"] = run
                        .map(|r| r["userMessageId"].clone())
                        .unwrap_or(Value::Null);
                    let mut source_v = v.clone();
                    source_v["updatedAt"] = v["completedAt"].clone();
                    provider_rows += 1;
                    let put_started = std::time::Instant::now();
                    put(
                        "model_turn",
                        &source_v,
                        data,
                        "partial",
                        text(&v, "startedAt"),
                        tid,
                        text(t, "projectId"),
                        &rid,
                        Some(("model_turn", text(&v, "id"), revision)),
                    )?;
                    provider_put_ms += put_started.elapsed().as_micros();
                    Ok(())
                },
            )?;
        }
        tracing::debug!(
            operation = "provider_turn_scan",
            project_id = o.project,
            duration_ms = provider_scan_started.elapsed().as_millis() as u64,
            put_ms = (provider_put_ms / 1000) as u64,
            rows = provider_rows
        );

        // Optional richer projections: stream rows to avoid materialising tool output in memory.
        for (table, kind) in [
            ("orchestration_v2_projection_turn_items", "tool"),
            ("orchestration_v2_projection_subagents", "agent"),
        ] {
            let exists: i64 = source.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?",
                [table],
                |r| r.get(0),
            )?;
            if exists == 0 {
                continue;
            }
            let id_column = if kind == "tool" {
                "turn_item_id"
            } else {
                "subagent_id"
            };
            let suffix = if kind == "tool" {
                " AND type IN ('command_execution','dynamic_tool','file_change','file_search','web_search') AND status IN ('completed','failed','cancelled','interrupted')"
            } else {
                ""
            };
            let turn_column = if kind == "tool" && column_exists(source, table, "provider_turn_id")?
            {
                "provider_turn_id"
            } else {
                "NULL"
            };
            let mut payload = source.prepare(&format!(
                "SELECT payload_json FROM {table} WHERE {id_column}=?"
            ))?;
            let normalize = |mut v: Value,
                             run: Option<&Value>,
                             policy: &str,
                             provider_turn_id: &Option<String>|
             -> Result<_> {
                let mut take = |name| v.get_mut(name).map(Value::take);
                let fields: &[(&str, &str)] = if kind == "tool" {
                    &[
                        ("arguments", "input"),
                        ("result", "output"),
                        ("diff", "diffStr"),
                        ("file", "fileName"),
                    ]
                } else {
                    &[("task", "prompt"), ("result", "result")]
                };
                let content = Value::Object(
                    fields
                        .iter()
                        .map(|(name, source)| {
                            ((*name).into(), take(*source).unwrap_or(Value::Null))
                        })
                        .collect(),
                );
                let privacy_started = Instant::now();
                let mut data = privacy::protect_owned_json(
                    content,
                    protection_policy(c, initial, policy, kind, text(&v, "startedAt")),
                    key.as_ref(),
                )?
                .into_data();
                let privacy_time = privacy_started.elapsed();
                data["status"] = v["status"].clone();
                data["duration_ms"] = duration_ms(&v);
                data["model"] = run
                    .and_then(|r| r.pointer("/modelSelection/model"))
                    .cloned()
                    .unwrap_or(Value::Null);
                data["started_at"] = v["startedAt"].clone();
                data["completed_at"] = v["completedAt"].clone();
                if kind == "tool" {
                    data["tool_name"] = v.get("toolName").cloned().unwrap_or(v["type"].clone());
                    data["tool_category"] = json!(match text(&v, "type") {
                        "command_execution" => "shell",
                        "file_change" => "file_write",
                        "file_search" | "web_search" => "search",
                        _ => "unknown",
                    });
                    data["exit_code"] = v["exitCode"].clone();
                    data["parent_tool_call_id"] = v["parentItemId"].clone();
                    data["provider_turn_id"] = json!(provider_turn_id);
                } else {
                    data["agent_type"] = json!(if !text(&v, "childThreadId").is_empty() {
                        "t3_child"
                    } else if text(&v, "origin") == "provider_native" {
                        "provider_native_subagent"
                    } else {
                        "unknown"
                    });
                    data["child_thread_id"] = v["childThreadId"].clone();
                    data["parent_agent_run_id"] = v["parentNodeId"].clone();
                    data["model"] = v["model"].clone();
                    let delivery = v
                        .pointer("/completionDelivery/state")
                        .and_then(Value::as_str);
                    data["completion_delivery_state"] =
                        delivery.map(|d| json!(d)).unwrap_or(Value::Null);
                    data["result_returned_to_parent"] = match delivery {
                        Some("acknowledged" | "delivered") => json!(true),
                        _ => Value::Null,
                    };
                }
                let metadata = json!({"id":v.get("id"),"updatedAt":v.get("updatedAt")});
                let started_at = text(&v, "startedAt").to_string();
                Ok((metadata, started_at, data, privacy_time))
            };
            enum Item<T> {
                Skip,
                Cached,
                Read {
                    source_id: String,
                    run_id: String,
                    provider_turn_id: Option<String>,
                    revision: String,
                    decoded: Option<T>,
                },
            }
            Projection {
                columns: &format!("{id_column},run_id,updated_at,{turn_column}{payload_column}"),
                from: &format!("{table} p"),
                filter: suffix,
                order: " ORDER BY p.rowid",
            }
            .visit(
                source,
                snapshot_readers.as_deref_mut().filter(|_| inline_payload),
                &selected,
                |tid, row| {
                    let source_id: String = row.get(0)?;
                    let rid = row.get::<_, Option<String>>(1)?.unwrap_or_default();
                    let updated: String = row.get(2)?;
                    let provider_turn_id: Option<String> = row.get(3)?;
                    let t = &selected[tid];
                    let project = text(t, "projectId");
                    let policy = policies
                        .get(project)
                        .map(String::as_str)
                        .unwrap_or(&c.capture.default_policy);
                    if policy == "disabled" {
                        return Ok(Item::Skip);
                    }
                    let run = run_map.get(&rid);
                    if kind == "tool" && run.is_none_or(|r| !terminal(r)) {
                        return Ok(Item::Skip);
                    }
                    if o.since
                        .as_ref()
                        .is_some_and(|d| !d.is_empty() && crate::storage::time_before(&updated, d))
                    {
                        return Ok(Item::Skip);
                    }
                    let revision = privacy::hash(&format!(
                        "adapter4:{version}:{updated}:{}:{}:{policy}",
                        run.map(|r| text(r, "status")).unwrap_or(""),
                        run.map(|r| text(r, "completedAt")).unwrap_or("")
                    ));
                    let revision = if kind == "agent" {
                        privacy::hash(&format!("structured5:delivery2:{revision}"))
                    } else {
                        privacy::hash(&format!("structured6:{revision}:{provider_turn_id:?}"))
                    };
                    if o.since.as_deref() != Some("")
                        && revisions.get(&(kind.to_string(), source_id.clone())) == Some(&revision)
                    {
                        return Ok(Item::Cached);
                    }
                    let decoded = if inline_payload {
                        match row.get_ref(4)? {
                            rusqlite::types::ValueRef::Null => None,
                            rusqlite::types::ValueRef::Text(raw) => Some(normalize(
                                serde_json::from_slice(raw)?,
                                run,
                                policy,
                                &provider_turn_id,
                            )?),
                            _ => return Err(rusqlite::types::FromSqlError::InvalidType.into()),
                        }
                    } else {
                        None
                    };
                    Ok(Item::Read {
                        source_id,
                        run_id: rid,
                        provider_turn_id,
                        revision,
                        decoded,
                    })
                },
                |tid, item| {
                    let Item::Read {
                        source_id,
                        run_id,
                        provider_turn_id,
                        revision,
                        decoded,
                    } = item
                    else {
                        if matches!(item, Item::Cached) {
                            cached.set(cached.get() + 1);
                        }
                        return Ok(());
                    };
                    let project = text(&selected[tid], "projectId");
                    let (metadata, started_at, data, protection) = match decoded {
                        Some(decoded) => decoded,
                        None => normalize(
                            read_payload(None, &mut payload, &source_id)?,
                            run_map.get(&run_id),
                            policies
                                .get(project)
                                .map(String::as_str)
                                .unwrap_or(&c.capture.default_policy),
                            &provider_turn_id,
                        )?,
                    };
                    privacy_time += protection;
                    put(
                        kind,
                        &metadata,
                        data,
                        "partial",
                        &started_at,
                        tid,
                        project,
                        &run_id,
                        Some((kind, &source_id, revision)),
                    )?;
                    Ok(())
                },
            )?;
        }
        if let Some(path) = &c.source.justrunit_sqlite_path {
            let external = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            external.execute_batch("BEGIN")?;
            let mut stmt=external.prepare("SELECT j.id,j.thread_id,coalesce(j.t3_thread_id,t.t3_thread_id),j.t3_run_id,j.created_at,t.created_by,j.status FROM jobs j JOIN threads t ON t.id=j.thread_id WHERE coalesce(j.t3_thread_id,t.t3_thread_id) IS NOT NULL")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let source_id: String = row.get(0)?;
                let external_thread: String = row.get(1)?;
                let tid: String = row.get(2)?;
                let Some(t) = selected.get(&tid) else {
                    continue;
                };
                let rid: String = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                let requested: i64 = row.get(4)?;
                let user: String = row.get(5)?;
                let status: String = row.get(6)?;
                let date = chrono::DateTime::from_timestamp_millis(requested)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                put(
                    "external_request",
                    &json!({"id":source_id,"updatedAt":date}),
                    json!({"external_source":"justrunit","external_request_id":source_id,"external_thread_id":external_thread,"t3_thread_id":tid,"t3_project_id":text(t,"projectId"),"requested_at":date,"submitted_at":null,"originating_user_fingerprint":privacy::hash(&user),"originating_device":null,"status":status}),
                    "partial",
                    &date,
                    &tid,
                    text(t, "projectId"),
                    &rid,
                    None,
                )?;
            }
        }
        put(
            "instance",
            &json!({"id":c.source.instance_id,"updatedAt":"1970-01-01T00:00:00Z"}),
            json!({"display_name":c.source.display_name,"connection_type":"sqlite_readonly","capabilities":["projects","threads","runs","messages","tools","agents"],"quota":"unavailable","version":version}),
            "partial",
            "1970-01-01T00:00:00Z",
            "",
            "",
            "",
            None,
        )?;
        if !o.dry_run {
            let checkpoint =
                (o.project.is_none() && o.thread_limit.is_none()).then_some(newest.as_str());
            flush(&mut batch, None, checkpoint)?;
        }
        Ok::<_, anyhow::Error>(())
    })();
    result?;
    tracing::debug!(
        target: "runtrace_import_profile",
        operation = "import_project_profile",
        duration_ms = started.elapsed().as_millis() as u64,
        source_index_ms = source_index_time.as_millis() as u64,
        privacy_ms = privacy_time.as_millis() as u64,
        write_ms = batch.writes.as_millis() as u64,
        spill_ms = batch.spills.as_millis() as u64,
        commits = batch.commits,
        changed = batch.changed
    );
    Ok(
        json!({"changed":batch.changed,"unchanged_source_rows_skipped":cached.get(),"skipped_incomplete_or_purged":skipped.get(),"foreign_thread_parse_errors":foreign_thread_errors,"threads_discovered":selected.len(),"checkpoint":newest,"dry_run":o.dry_run,"capture_quality":"partial"}),
    )
}

fn read_payload(
    raw: Option<String>,
    payload: &mut rusqlite::Statement<'_>,
    source_id: &str,
) -> Result<Value> {
    let raw: String = if let Some(raw) = raw {
        raw
    } else {
        payload.query_row([source_id], |row| row.get(0))?
    };
    Ok(serde_json::from_str(&raw)?)
}

fn attempt_summary(rows: Option<&Vec<Value>>, supported: bool) -> Value {
    if !supported {
        return json!({"coverage":"unsupported","observed":null,"reattempts":null,"steering_restarts":null});
    }
    let rows = rows.map(Vec::as_slice).unwrap_or_default();
    let ordinals: std::collections::BTreeSet<_> = rows
        .iter()
        .filter_map(|v| v["attemptOrdinal"].as_u64().filter(|n| *n > 0))
        .collect();
    let complete = !rows.is_empty()
        && ordinals.len() == rows.len()
        && ordinals.last().copied() == Some(rows.len() as u64);
    let steering: std::collections::BTreeSet<_> = rows
        .iter()
        .filter(|v| v["reason"] == "steering_restart")
        .filter_map(|v| v["attemptOrdinal"].as_u64().filter(|n| *n > 1))
        .collect();
    json!({"coverage":if complete {"complete"} else {"partial"},"observed":ordinals.len(),"reattempts":ordinals.iter().filter(|n| **n > 1).count(),"steering_restarts":steering.len()})
}

fn duration_ms(v: &Value) -> Value {
    match (
        chrono::DateTime::parse_from_rfc3339(text(v, "startedAt")),
        chrono::DateTime::parse_from_rfc3339(text(v, "completedAt")),
    ) {
        (Ok(a), Ok(b)) if b >= a => json!((b - a).num_milliseconds()),
        _ => Value::Null,
    }
}

fn table_exists(c: &rusqlite::Connection, t: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?",
        [t],
        |r| r.get::<_, i64>(0),
    )? > 0)
}
fn column_exists(c: &rusqlite::Connection, table: &str, column: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
        [table, column],
        |row| row.get(0),
    )?)
}
pub fn token_fields(usage: &Value) -> Value {
    let valid = |name: &str| {
        usage
            .get(name)
            .and_then(Value::as_u64)
            .map(|v| json!(v))
            .unwrap_or(Value::Null)
    };
    let supported = text(usage, "usageScope") == "main_agent";
    let mut out = json!({"usage_scope":if supported{"main_agent"}else{"unavailable"},"usage_status":if supported{text(usage,"usageStatus")}else{"unavailable"},"input_tokens":null,"cached_input_tokens":null,"cache_write_tokens":null,"output_tokens":null,"reasoning_tokens":null,"total_tokens":null,"has_subagents":usage.get("hasSubagents")});
    if supported && text(usage, "usageStatus") != "unavailable" {
        for (target, source) in [
            ("input_tokens", "inputTokens"),
            ("cached_input_tokens", "cachedInputTokens"),
            ("cache_write_tokens", "cacheCreationTokens"),
            ("output_tokens", "outputTokens"),
            ("reasoning_tokens", "reasoningTokens"),
        ] {
            out[target] = valid(source);
        }
        if text(usage, "usageStatus") == "complete"
            && let (Some(input), Some(output)) =
                (out["input_tokens"].as_u64(), out["output_tokens"].as_u64())
        {
            out["total_tokens"] = input
                .checked_add(output)
                .map(|v| json!(v))
                .unwrap_or(Value::Null);
        }
    }
    out
}

fn turn_model<'a>(turn: &'a Value, usage: &'a Value) -> (Option<&'a str>, &'static str) {
    fn nonempty(value: &Value) -> Option<&str> {
        value
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
    if let Some(model) = nonempty(&turn["model"]) {
        return (Some(model), "provider_turn");
    }
    // This list is per turn. A provider session's last model can describe a
    // different turn after a model switch, so it is not historical evidence.
    if let Some(models) = usage["models"].as_array()
        && let [model] = models.as_slice()
        && let Some(model) = nonempty(model)
    {
        return (Some(model), "turn_usage");
    }
    (None, "unavailable")
}
pub fn pause_path(c: &Config) -> std::path::PathBuf {
    std::path::Path::new(&c.storage.duckdb_path).with_extension("capture-paused")
}

fn canonical_remote(remote: &str) -> String {
    let trimmed = remote.trim().split(['?', '#']).next().unwrap_or("");
    let without_protocol = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let without_credentials = without_protocol
        .rsplit_once('@')
        .map(|(_, rest)| rest)
        .unwrap_or(without_protocol);
    without_credentials
        .replace(':', "/")
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .to_lowercase()
}

fn effective_policy(application: &str, project: &str) -> String {
    let rank = |p: &str| match p {
        "disabled" => 3,
        "metadata_only" => 2,
        "redacted_only" => 1,
        _ => 0,
    };
    if rank(project) > rank(application) {
        project.into()
    } else {
        application.into()
    }
}

/// Commit independently per authoritative project so initial imports are resumable
/// and readers can see completed projects before a machine-wide catch-up ends.
enum ProjectMessage {
    Batch(Box<ImportBatch>, Option<String>),
    Done(Result<Value>),
}

#[allow(clippy::too_many_arguments)]
fn start_project_decoder<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    c: &'scope Config,
    o: &'scope Options,
    projects: &[String],
    state: &'scope ProjectState,
    source: rusqlite::Connection,
    mut readers: Vec<rusqlite::Connection>,
    hot_cutoff: Option<i64>,
) -> Vec<Option<std::sync::mpsc::Receiver<ProjectMessage>>> {
    let (jobs, receivers): (Vec<_>, Vec<_>) = projects
        .iter()
        .map(|project| {
            let (send, receive) = std::sync::mpsc::sync_channel(0);
            ((project.clone(), send), Some(receive))
        })
        .unzip();
    scope.spawn(move || {
        let mut threads = ThreadSnapshot::default();
        for (project, send) in jobs {
            let mut scoped = o.clone();
            scoped.project = Some(project);
            let report = decode_project(
                c,
                &scoped,
                &source,
                Some(&mut readers),
                Some(&mut threads),
                state,
                true,
                hot_cutoff,
                |batch, progress, _| {
                    let pending = Box::new(ImportBatch {
                        records: std::mem::take(&mut batch.records),
                        revisions: std::mem::take(&mut batch.revisions),
                        ..ImportBatch::default()
                    });
                    batch.content_bytes = 0;
                    batch.hot_bytes = 0;
                    send.send(ProjectMessage::Batch(pending, progress.map(str::to_owned)))
                        .map_err(|_| anyhow::anyhow!("Import writer stopped"))
                },
            );
            let _ = send.send(ProjectMessage::Done(report));
        }
    });
    receivers
}

fn write_project(
    c: &Config,
    s: &Store,
    initial: &mut InitialImport<'_>,
    receive: std::sync::mpsc::Receiver<ProjectMessage>,
) -> Result<Value> {
    let mut written = ImportBatch::default();
    let mut wait = Duration::ZERO;
    let result = (|| loop {
        let started = Instant::now();
        let message = receive.recv().context("Import decoder stopped")?;
        wait += started.elapsed();
        match message {
            ProjectMessage::Batch(pending, project) => {
                // Publish the first nonempty batch promptly so a killed import
                // has a durable prefix before the next files appear.
                initial.parquet.group_commits = s.frozen_load && written.changed != 0;
                written.records = pending.records;
                written.revisions = pending.revisions;
                initial.commit(c, s, &mut written, project.as_deref(), None)?;
            }
            ProjectMessage::Done(report) => {
                let started = Instant::now();
                initial.parquet.flush(s)?;
                written.spills += started.elapsed();
                let mut report = report?;
                report["changed"] = json!(written.changed);
                tracing::debug!(
                    target: "runtrace_import_profile",
                    operation = "initial_project_write",
                    wait_ms = wait.as_millis() as u64,
                    write_ms = written.writes.as_millis() as u64,
                    spill_ms = written.spills.as_millis() as u64,
                    batches = written.commits,
                    changed = written.changed
                );
                return Ok(report);
            }
        }
    })();
    if result.is_err() && initial.parquet.discard_pending() {
        initial.parquet.invalidate_reservations();
        if let Err(cleanup) = crate::cold::recover_archive(c, s) {
            return result.map_err(|error: anyhow::Error| {
                error.context(format!("Publication file cleanup deferred: {cleanup:#}"))
            });
        }
    }
    result
}

pub fn import(c: &Config, s: &Store, o: &Options) -> Result<Value> {
    let report = import_while(c, s, o, || true)?;
    if o.archive_batches && !o.dry_run && report["changed"].as_u64().is_some_and(|count| count > 0)
    {
        checkpoint_offline_import(s, &report, false)?;
    }
    Ok(report)
}

/// Publish an exclusive CLI import and finalize its catalog and dashboard indexes.
pub fn import_frozen(c: &Config, s: &mut Store, o: &Options) -> Result<Value> {
    if pause_path(c).exists() || c.capture.default_policy == "disabled" {
        return Ok(json!({"paused":true}));
    }
    let started = Instant::now();
    let key = format!(
        "cold:frozen_snapshot:{}",
        privacy::hash(&c.source.instance_id)
    );
    let signature = if o.immutable_source_readers.is_some() {
        frozen_snapshot_signature(c, s)?
    } else {
        None
    };
    if let Some(signature) = &signature
        && let Some(saved) = s.setting(&key)
        && let Ok(mut saved) = serde_json::from_str::<Value>(&saved)
        && saved["signature"] == signature.as_str()
        && saved["report"].is_object()
        && !crate::read_model::import_stream_current(s)
    {
        let mut report = saved["report"].take();
        let deferred = s.frozen_indexes_deferred();
        s.finish_frozen_indexes(c)?;
        s.enable_import_analytics(c)?;
        if deferred {
            checkpoint_offline_import(s, &report, false)?;
        }
        report["duration_ms"] = json!(started.elapsed().as_millis());
        return Ok(report);
    }
    let progress = InitialImport::progress_key(c, o)?;
    let mut options = o.clone();
    // The normal catch-up path leaves new rows hot for scheduled retention.
    // Replaying an older offline batch still completes its durable publication.
    if !o.dry_run
        && o.archive_batches
        && o.project.is_none()
        && o.since.is_none()
        && o.thread_limit.is_none()
        && o.immutable_source_readers.is_none()
        && s.analytics_ready()
        && s.setting(&progress).is_none()
        && !InitialImport::empty(s)?
    {
        if resume_instance_spills(c, s)? {
            s.reopen_import_writer(c)?;
        }
        options.archive_batches = false;
    }
    let report = import_while(c, s, &options, || true)?;
    if !completed(&report) {
        return Ok(report);
    }
    let pending = s.setting(&progress).is_some();
    let deferred = s.frozen_indexes_deferred();
    let finalize_started = Instant::now();
    let streamed = pending && !s.analytics_ready() && crate::read_model::import_stream_current(s);
    if streamed {
        crate::read_model::finish_import_rollups(s)?;
        // Checkpoint the completed load before the ART builders allocate
        // their buffers. Reopening for those indexes then has no load WAL to replay.
        checkpoint_offline_import(s, &report, o.parallel_checkpoint)?;
    }
    let indexes_started = Instant::now();
    s.finish_frozen_indexes(c)?;
    let indexed = indexes_started.elapsed();
    if pending {
        s.enable_import_analytics(c)
            .context("Build initial dashboard analytics")?;
    }
    if !o.dry_run && o.immutable_source_readers.is_none() {
        collect_request_usage(c, s);
    }
    if !streamed
        && (deferred || pending || report["changed"].as_u64().is_some_and(|count| count > 0))
    {
        checkpoint_offline_import(s, &report, false)?;
    }
    if pending {
        s.conn
            .execute("DELETE FROM settings WHERE key=?", [&progress])?;
        tracing::debug!(
            target: "runtrace_import_profile",
            operation = "initial_import_finalize",
            index_ms = indexed.as_millis() as u64,
            analytics_and_checkpoint_ms = (finalize_started.elapsed() - indexed).as_millis() as u64,
        );
    }
    if let Some(signature) = signature
        && frozen_snapshot_signature(c, s)?.as_ref() == Some(&signature)
    {
        let mut replay = report.clone();
        replay["changed"] = json!(0);
        replay["duration_ms"] = json!(0);
        replay["unchanged_source_rows_skipped"] = json!(0);
        s.set(
            &key,
            &json!({"signature":signature,"report":replay}).to_string(),
        )?;
    }
    Ok(report)
}

fn completed(report: &Value) -> bool {
    ["paused", "deferred", "partial_sync"]
        .iter()
        .all(|flag| report[flag] != true)
}

fn frozen_snapshot_signature(c: &Config, s: &Store) -> Result<Option<String>> {
    // The optional auxiliary database is opened live even when T3 is frozen.
    if c.source.justrunit_sqlite_path.is_some() {
        return Ok(None);
    }
    let path = std::path::Path::new(&c.source.sqlite_path);
    let mut source = std::fs::File::open(path)?;
    let metadata = source.metadata()?;
    let mut header = [0u8; 100];
    source.read_exact(&mut header)?;
    let runtime_metadata = path
        .parent()
        .and_then(|p| std::fs::read(p.join("server-runtime.json")).ok());
    let policies = s.rows(
        "SELECT json_array(key,value)::VARCHAR FROM settings WHERE starts_with(key,'privacy:') ORDER BY key",
        &[],
    )?;
    // Include the source format header and capture settings so a replaced
    // snapshot or a policy change still takes the normal importer path.
    let inputs = serde_json::to_string(&(
        1,
        &c.source,
        &c.capture,
        c.storage.content_retention_days,
        metadata.len(),
        metadata.modified()?,
        header.as_slice(),
        runtime_metadata,
        policies,
    ))?;
    Ok(Some(privacy::hash(&inputs)))
}

fn checkpoint_offline_import(s: &Store, report: &Value, parallel: bool) -> Result<()> {
    let started = Instant::now();
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let mut workers = [4, 2, 1]
        .into_iter()
        .filter(|&workers| workers == 1 || (parallel && workers <= available));
    let mut attempts = 0;
    let checkpoint_threads = loop {
        let count = workers.next().expect("serial checkpoint fallback");
        attempts += 1;
        if count > 1 {
            // Decode and encode workers have joined. Parallel row-group
            // compression still has to fit the existing DuckDB memory limit.
            s.conn.execute_batch(&format!("SET threads={count}"))?;
        }
        let result = s.conn.execute_batch("CHECKPOINT");
        if count > 1 {
            s.conn.execute_batch("SET threads=1")?;
            if result
                .as_ref()
                .is_err_and(|e| e.to_string().contains("Out of Memory"))
            {
                continue;
            }
        }
        result.context("Offline import checkpoint failed")?;
        break count;
    };
    let checkpoint = started.elapsed();
    if report["partial_sync"] != true {
        s.conn
            .execute_batch(include_str!("../../../migrations/002_revision_cache.sql"))
            .context("Restore secondary record indexes after offline import")?;
    }
    tracing::debug!(
        target: "runtrace_import_profile",
        operation = "offline_checkpoint",
        checkpoint_threads,
        attempts,
        checkpoint_ms = checkpoint.as_millis() as u64,
        secondary_indexes_ms = (started.elapsed() - checkpoint).as_millis() as u64,
    );
    Ok(())
}

/// Ask for admission before opening the source and at each project boundary.
/// A deferred pass keeps every committed batch and skips the global checkpoint.
pub fn import_while(
    c: &Config,
    s: &Store,
    o: &Options,
    ready: impl FnMut() -> bool,
) -> Result<Value> {
    import_with_admission(c, s, o, false, ready)
}

pub fn collect_while(c: &Config, s: &Store, ready: impl FnMut() -> bool) -> Result<Value> {
    import_with_admission(c, s, &Options::default(), true, ready)
}

fn import_with_admission(
    c: &Config,
    s: &Store,
    o: &Options,
    collector: bool,
    mut ready: impl FnMut() -> bool,
) -> Result<Value> {
    if pause_path(c).exists() || c.capture.default_policy == "disabled" {
        return Ok(json!({"paused":true}));
    }
    if !ready() {
        return Ok(json!({"deferred":true}));
    }
    if o.project.is_some() || o.thread_limit.is_some() {
        let mut initial = InitialImport::open(c, s, o, collector)?;
        let source = open_source(c, false)?;
        let report = import_project(c, s, o, &source, None, None, initial.as_mut())?;
        if let Some(initial) = initial {
            initial.finish(s, &report)?;
        }
        if !o.dry_run
            && !s.frozen_load
            && o.immutable_source_readers.is_none()
            && report["paused"] != true
        {
            collect_request_usage(c, s);
        }
        return Ok(report);
    }
    if o.archive_batches && !o.dry_run {
        resume_instance_spills(c, s)?;
    }
    let mut initial = InitialImport::open(c, s, o, collector)?;
    let state = initial
        .as_ref()
        .filter(|initial| initial.pristine)
        .map(|_| ProjectState::load(c, s, None, true))
        .transpose()?;
    let (source, mut readers) = if initial.is_some() {
        let snapshot = SourceSnapshot::open(c, o)?;
        (snapshot.catalog, Some(snapshot.readers))
    } else {
        (open_source(c, o.immutable_source_readers.is_some())?, None)
    };
    let projects=source.prepare("SELECT project_id FROM projection_projects WHERE deleted_at IS NULL ORDER BY project_id")?.query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut source = Some(source);
    let report = std::thread::scope(|scope| -> Result<Value> {
        let mut decoders = state.as_ref().map(|state| {
            start_project_decoder(
                scope,
                c,
                o,
                &projects,
                state,
                source.take().expect("initial source"),
                readers.take().expect("initial readers"),
                initial.as_ref().and_then(|initial| initial.hot_cutoff),
            )
        });
        let mut thread_snapshot = ThreadSnapshot::default();
        let start = std::time::Instant::now();
        let mut changed = 0u64;
        let mut threads = 0u64;
        let mut skipped = 0u64;
        let mut cached = 0u64;
        let mut checkpoint = String::new();
        let mut project_errors = vec![];
        let mut synced = 0usize;
        for (project_index, project) in projects.iter().enumerate() {
            let decoder = decoders
                .as_mut()
                .and_then(|jobs| jobs[project_index].take());
            if pause_path(c).exists() {
                return Ok(
                    json!({"paused":true,"changed":changed,"checkpoint_not_advanced":true,"capture_quality":"partial"}),
                );
            }
            if !ready() {
                if !o.dry_run {
                    s.set(
                    &format!("collector_progress:{}", c.source.instance_id),
                    &json!({"state":"deferred","projects_discovered":projects.len(),"projects_completed_this_pass":synced}).to_string(),
                )?;
                }
                return Ok(json!({"deferred":true,"changed":changed,"projects_synced":synced}));
            }
            let retry_key = format!("source_retry:{}:{project}", c.source.instance_id);
            let retry = s
                .setting(&retry_key)
                .and_then(|v| serde_json::from_str::<Value>(&v).ok());
            if o.since.as_deref() != Some("")
                && retry
                    .as_ref()
                    .and_then(|v| v["retry_at"].as_i64())
                    .is_some_and(|t| t > chrono::Utc::now().timestamp())
            {
                project_errors.push(json!({"project_id":project,"error_category":"retry_backoff","retry_at":retry.as_ref().and_then(|v|v.get("retry_at"))}));
                continue;
            }
            let mut scoped = o.clone();
            scoped.project = Some(project.clone());
            let project_started = std::time::Instant::now();
            if !o.dry_run {
                s.set(&format!("collector_progress:{}",c.source.instance_id),&json!({"state":"importing","project_id":project,"project_position":project_index+1,"projects_discovered":projects.len(),"projects_completed_this_pass":synced,"committed_changes_in_project":0,"started_at":now()}).to_string())?;
            }
            let result = match (&mut initial, decoder) {
                (Some(initial), Some(decoder)) => write_project(c, s, initial, decoder),
                (initial, _) => import_project(
                    c,
                    s,
                    &scoped,
                    source.as_ref().context("Missing source connection")?,
                    readers.as_deref_mut(),
                    Some(&mut thread_snapshot),
                    initial.as_mut(),
                ),
            };
            let report = match result {
                Ok(report) => report,
                Err(error) => {
                    if pause_path(c).exists() {
                        return Ok(
                            json!({"paused":true,"changed":changed,"checkpoint_not_advanced":true,"capture_quality":"partial"}),
                        );
                    }
                    let category = error_category(&error);
                    if category == "database_memory_limit" {
                        tracing::debug!(
                            target: "runtrace_import_profile",
                            operation = "import_memory_failure",
                            statement = %format!("{error:#}"),
                        );
                    }
                    let failures = retry
                        .as_ref()
                        .and_then(|v| v["failures"].as_u64())
                        .unwrap_or(0)
                        + 1;
                    let delay = 30i64 * (1i64 << failures.min(6));
                    let retry_at = chrono::Utc::now().timestamp() + delay;
                    if !o.dry_run {
                        s.set(
                        &retry_key,
                        &json!({"failures":failures,"retry_at":retry_at,"error_category":category})
                            .to_string(),
                    )?;
                    }
                    tracing::warn!(
                        operation = "project_sync",
                        project_id = project,
                        error_category = category,
                        retry_seconds = delay
                    );
                    tracing::debug!(operation="project_sync",project_id=project,error_details=%privacy::redact(&format!("{error:#}")).0);
                    project_errors.push(
                        json!({"project_id":project,"error_category":category,"retry_at":retry_at}),
                    );
                    continue;
                }
            };
            synced += 1;
            if !o.dry_run {
                s.conn
                    .execute("DELETE FROM settings WHERE key=?", [&retry_key])?;
            }
            if report["paused"] == true {
                return Ok(
                    json!({"paused":true,"changed":changed,"checkpoint_not_advanced":true,"capture_quality":"partial"}),
                );
            }
            tracing::info!(
                operation = "project_sync",
                instance_id = c.source.instance_id,
                project_id = project,
                duration_ms = project_started.elapsed().as_millis() as u64,
                row_count = report["changed"].as_u64().unwrap_or(0),
                capture_quality = "partial"
            );
            changed += report["changed"].as_u64().unwrap_or(0);
            cached += report["unchanged_source_rows_skipped"]
                .as_u64()
                .unwrap_or(0);
            threads += report["threads_discovered"].as_u64().unwrap_or(0);
            skipped += report["skipped_incomplete_or_purged"].as_u64().unwrap_or(0);
            if let Some(value) = report["checkpoint"].as_str()
                && value > checkpoint.as_str()
            {
                checkpoint = value.into();
            }
            if !o.dry_run {
                s.conn.execute("INSERT INTO project_sync_checkpoints VALUES (?,?,?,?) ON CONFLICT(instance_id,project_id) DO UPDATE SET source_updated_at=excluded.source_updated_at,last_successful_sync_at=excluded.last_successful_sync_at",duckdb::params![c.source.instance_id,project,report["checkpoint"].as_str().unwrap_or(""),now()])?;
            }
        }
        if !o.dry_run && o.since.is_none() && project_errors.is_empty() {
            s.conn.execute("INSERT INTO checkpoints VALUES (?,?,?) ON CONFLICT(instance_id) DO UPDATE SET source_updated_at=excluded.source_updated_at,last_successful_sync_at=excluded.last_successful_sync_at",duckdb::params![c.source.instance_id,checkpoint,now()])?;
        }
        let report = json!({"changed":changed,"changed_scope":"successful_projects_only","failed_project_committed_batches_not_in_total":!project_errors.is_empty(),"threads_discovered":threads,"projects_synced":synced,"projects_discovered":projects.len(),"partial_sync":!project_errors.is_empty(),"project_errors":project_errors,"unchanged_source_rows_skipped":cached,"skipped_incomplete_or_purged":skipped,"checkpoint":checkpoint,"duration_ms":start.elapsed().as_millis(),"dry_run":o.dry_run,"capture_quality":"partial"});
        if !o.dry_run {
            s.set(&format!("collector_progress:{}",c.source.instance_id),&json!({"state":if project_errors.is_empty(){"synced"}else{"partial"},"projects_discovered":projects.len(),"projects_completed_this_pass":synced,"finished_at":now()}).to_string())?;
            s.set(
                &format!("import_report:{}", c.source.instance_id),
                &report.to_string(),
            )?;
        }
        Ok(report)
    })?;
    if let Some(initial) = initial {
        if collector && completed(&report) {
            s.enable_analytics()?;
        }
        initial.finish(s, &report)?;
    }
    if !o.dry_run && o.immutable_source_readers.is_none() && !s.frozen_load {
        collect_request_usage(c, s);
    }
    Ok(report)
}

fn collect_request_usage(c: &Config, s: &Store) {
    if let Err(error) = crate::session_logs::collect_request_usage(c, s) {
        tracing::warn!(
            operation = "request_usage",
            error_category = error_category(&error)
        );
    }
}
pub fn error_category(error: &anyhow::Error) -> &'static str {
    let message = format!("{error:#}").to_lowercase();
    if error.downcast_ref::<serde_json::Error>().is_some() {
        "source_json_invalid"
    } else if message.contains("out of memory") || message.contains("memory limit") {
        "database_memory_limit"
    } else if message.contains("database is locked") {
        "source_busy"
    } else if message.contains("no such table") || message.contains("no such column") {
        "source_schema_mismatch"
    } else if message.contains("invalid column type") {
        "source_field_type"
    } else {
        "source_sync_failed"
    }
}

/// Read-only parser diagnostic: reports positions/errors, never source content.
pub fn validate_source(c: &Config, project: Option<&str>) -> Result<Value> {
    let source = rusqlite::Connection::open_with_flags(
        &c.source.sqlite_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut checked = 0u64;
    let mut errors = vec![];
    let started = std::time::Instant::now();
    for table in [
        "orchestration_v2_projection_threads",
        "orchestration_v2_projection_runs",
        "orchestration_v2_projection_messages",
        "orchestration_v2_projection_turn_items",
        "orchestration_v2_projection_subagents",
        "orchestration_v2_projection_provider_turns",
    ] {
        if !table_exists(&source, table)? {
            continue;
        }
        let filter = if project.is_some() {
            " WHERE thread_id IN (SELECT thread_id FROM orchestration_v2_projection_threads WHERE project_id=?)"
        } else {
            ""
        };
        let mut stmt =
            source.prepare(&format!("SELECT rowid,payload_json FROM {table}{filter}"))?;
        let mut rows = if let Some(project) = project {
            stmt.query([project])?
        } else {
            stmt.query([])?
        };
        while let Some(row) = rows.next()? {
            let raw: String = row.get(1)?;
            checked += 1;
            if let Err(error) = serde_json::from_str::<Value>(&raw) {
                errors.push(json!({"table":table,"rowid":row.get::<_,i64>(0)?,"bytes":raw.len(),"error":error.to_string()}));
                if errors.len() >= 10 {
                    break;
                }
            }
        }
        if errors.len() >= 10 {
            break;
        }
    }
    Ok(
        json!({"checked":checked,"errors":errors,"duration_ms":started.elapsed().as_millis(),"source_modified":false}),
    )
}
