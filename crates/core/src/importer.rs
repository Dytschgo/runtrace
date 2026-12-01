mod decode;
mod projections;

use crate::{
    config::Config,
    privacy,
    storage::{Incoming, Store, id, now},
};
use anyhow::{Context, Result};
use decode::decode_project;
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
    /// A scheduled idle sync uses smaller transactions and yields between batches.
    pub idle_pacing: bool,
    /// A collector's first pass can batch more incremental writes.
    pub collector_catch_up: bool,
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
    fn full(&self, initial: bool, options: &Options) -> bool {
        let (rows, bytes) = if options.idle_pacing {
            (256, 1024 * 1024)
        } else if options.collector_catch_up {
            (2048, 8 * 1024 * 1024)
        } else {
            (if initial { 4096 } else { 1000 }, 4 * 1024 * 1024)
        };
        self.records.len() >= rows
            || self.revisions.len() >= rows
            || self.content_bytes >= bytes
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

fn table_exists(c: &rusqlite::Connection, t: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?",
        [t],
        |r| r.get::<_, i64>(0),
    )? > 0)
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

pub fn pause_path(c: &Config) -> std::path::PathBuf {
    std::path::Path::new(&c.storage.duckdb_path).with_extension("capture-paused")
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
        checkpoint_offline_import(s, false)?;
    }
    Ok(report)
}

/// An empty store or an unfinished streaming load can use the first-import budget.
pub fn initial_import_budget(s: &Store) -> Result<bool> {
    Ok(InitialImport::empty(s)? || crate::read_model::import_stream_current(s))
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
    let immutable = o.immutable_source_readers.is_some();
    let signature = if !o.dry_run
        && o.archive_batches
        && o.project.is_none()
        && o.since.is_none()
        && o.thread_limit.is_none()
    {
        source_snapshot_signature(c, s, immutable)?
    } else {
        None
    };
    let progress = InitialImport::progress_key(c, o)?;
    if let Some(signature) = &signature
        && let Some(saved) = s.setting(&key)
        && let Ok(mut saved) = serde_json::from_str::<Value>(&saved)
        && saved["signature"] == signature.as_str()
        && saved["report"].is_object()
        && s.setting(&progress).is_none()
        && !crate::read_model::import_stream_current(s)
        && !s.conn.query_row(
            "SELECT EXISTS(FROM settings WHERE starts_with(key,?))",
            [pending_spill_prefix(c)],
            |row| row.get::<_, bool>(0),
        )?
        && source_snapshot_signature(c, s, immutable)?.as_ref() == Some(signature)
    {
        let mut report = saved["report"].take();
        let deferred = s.frozen_indexes_deferred();
        s.finish_frozen_indexes(c)?;
        s.enable_import_analytics(c)?;
        if deferred {
            checkpoint_offline_import(s, false)?;
        }
        report["duration_ms"] = json!(started.elapsed().as_millis());
        return Ok(report);
    }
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
        checkpoint_offline_import(s, o.parallel_checkpoint)?;
    }
    let indexes_started = Instant::now();
    s.finish_frozen_indexes(c)?;
    let indexed = indexes_started.elapsed();
    if pending {
        s.enable_import_analytics(c)
            .context("Build initial dashboard analytics")?;
    }
    if !streamed
        && (deferred || pending || report["changed"].as_u64().is_some_and(|count| count > 0))
    {
        checkpoint_offline_import(s, false)?;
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
        && source_snapshot_signature(c, s, immutable)?.as_ref() == Some(&signature)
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

fn source_snapshot_signature(c: &Config, s: &Store, immutable: bool) -> Result<Option<String>> {
    // The optional auxiliary database is opened live even when T3 is frozen.
    if c.source.justrunit_sqlite_path.is_some() {
        return Ok(None);
    }
    let path = std::path::Path::new(&c.source.sqlite_path);
    // A rollback journal can expose main-file pages before their transaction
    // commits. Only use the replay shortcut after that journal is gone.
    let rollback_clean = || {
        let mut journal = path.as_os_str().to_owned();
        journal.push("-journal");
        match std::fs::symlink_metadata(journal) {
            Ok(meta) => meta.is_file() && meta.len() == 0,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    };
    if !immutable && !rollback_clean() {
        return Ok(None);
    }
    let mut source = match std::fs::File::open(path) {
        Ok(source) => source,
        Err(_) if !immutable => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = source.metadata()?;
    let mut header = [0u8; 100];
    if let Err(error) = source.read_exact(&mut header) {
        return if immutable {
            Err(error.into())
        } else {
            Ok(None)
        };
    }
    let wal = if immutable {
        None
    } else {
        let Some(wal) = source_wal_digest(path) else {
            return Ok(None);
        };
        let current = path.metadata()?;
        if !rollback_clean()
            || current.modified()? != metadata.modified()?
            || current.len() != metadata.len()
            || current.created().ok() != metadata.created().ok()
        {
            return Ok(None);
        }
        wal
    };
    let runtime_metadata = path
        .parent()
        .and_then(|p| std::fs::read(p.join("server-runtime.json")).ok());
    let policies = s.rows(
        "SELECT json_array(key,value)::VARCHAR FROM settings WHERE starts_with(key,'privacy:') ORDER BY key",
        &[],
    )?;
    let tombstones = s.rows(
        "SELECT json_array(scope,source_id)::VARCHAR FROM tombstones ORDER BY scope,source_id",
        &[],
    )?;
    // Include the source format header and capture settings so a replaced
    // snapshot or a policy change still takes the normal importer path.
    let inputs = serde_json::to_string(&(
        2,
        immutable,
        &c.source,
        &c.capture,
        c.storage.content_retention_days,
        chrono::Utc::now().date_naive(),
        crate::storage::pinned_now(),
        metadata.len(),
        metadata.modified()?,
        metadata.created().ok(),
        header.as_slice(),
        wal,
        runtime_metadata,
        policies,
        tombstones,
    ))?;
    Ok(Some(privacy::hash(&inputs)))
}

fn source_wal_digest(path: &std::path::Path) -> Option<Option<String>> {
    use sha2::{Digest, Sha256};

    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let before = match std::fs::symlink_metadata(&wal) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
        metadata => metadata.ok()?,
    };
    // Restarts can overwrite old frames at the same size. Hash the bytes and
    // verify the latest commit has been published to the WAL index.
    const MAX_WAL_BYTES: u64 = 16 * 1024 * 1024;
    if !before.is_file() || before.len() > MAX_WAL_BYTES {
        return None;
    }
    if before.len() == 0 {
        return Some(None);
    }
    let mut file = std::fs::File::open(&wal).ok()?.take(before.len() + 1);
    let mut bytes = Vec::with_capacity(before.len() as usize);
    if file.read_to_end(&mut bytes).ok()? as u64 != before.len() {
        return None;
    }
    let after = std::fs::symlink_metadata(&wal).ok()?;
    if !after.is_file()
        || after.len() != before.len()
        || after.modified().ok()? != before.modified().ok()?
        || after.created().ok() != before.created().ok()
    {
        return None;
    }
    let index = published_wal_header(path, &bytes)?;
    Some(Some(hex::encode(
        Sha256::new()
            .chain_update(bytes)
            .chain_update(index)
            .finalize(),
    )))
}

fn published_wal_header(path: &std::path::Path, wal: &[u8]) -> Option<[u8; 48]> {
    let mut shm = path.as_os_str().to_owned();
    shm.push("-shm");
    // SQLite writes the two 48-byte WAL-index headers in sequence. These
    // copies must agree, and the indexed commit must match the WAL bytes.
    let mut headers = [0u8; 96];
    std::fs::File::open(shm)
        .ok()?
        .read_exact(&mut headers)
        .ok()?;
    let header: [u8; 48] = headers[..48].try_into().ok()?;
    let wal_header = wal.get(..32)?;
    let be = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().expect("four-byte WAL field"));
    let native =
        |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().expect("four-byte WAL-index field"));
    let page = be(&wal_header[8..12]) as usize;
    if header != headers[48..]
        || native(&header[..4]) != 3007000
        || header[12] != 1
        || !matches!(be(&wal_header[..4]), 0x377f0682 | 0x377f0683)
        || !(512..=65536).contains(&page)
        || !page.is_power_of_two()
        || header[32..40] != wal_header[16..24]
    {
        return None;
    }
    let frames = wal[32..].chunks_exact(page + 24);
    let committed = native(&header[16..20]) as usize;
    if !frames.remainder().is_empty() || committed > frames.len() {
        return None;
    }
    let is_commit = |frame: &[u8]| frame[8..16] == wal_header[16..24] && be(&frame[4..8]) != 0;
    if committed > 0 {
        let frame = frames.clone().nth(committed - 1)?;
        if !is_commit(frame)
            || be(&frame[16..20]) != native(&header[24..28])
            || be(&frame[20..24]) != native(&header[28..32])
        {
            return None;
        }
    }
    // A commit frame can reach disk before SQLite publishes it to readers.
    if frames.skip(committed).any(is_commit) {
        return None;
    }
    Some(header)
}

fn checkpoint_offline_import(s: &Store, parallel: bool) -> Result<()> {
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
    tracing::debug!(
        target: "runtrace_import_profile",
        operation = "offline_checkpoint",
        checkpoint_threads,
        attempts,
        checkpoint_ms = started.elapsed().as_millis() as u64,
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

/// A live collector can skip a full projection pass when the SQLite snapshot
/// and capture policy match its last successful pass in this process.
#[derive(Default)]
pub struct CollectorSnapshot {
    previous: Option<(String, Value)>,
    caught_up: bool,
}

impl CollectorSnapshot {
    pub fn caught_up(&self) -> bool {
        self.caught_up
    }

    pub fn collect_while(
        &mut self,
        c: &Config,
        s: &Store,
        idle: bool,
        mut ready: impl FnMut() -> bool,
    ) -> Result<Value> {
        if pause_path(c).exists() || c.capture.default_policy == "disabled" {
            return Ok(json!({"paused":true}));
        }
        if !ready() {
            return Ok(json!({"deferred":true}));
        }
        let started = Instant::now();
        let signature = source_snapshot_signature(c, s, false).ok().flatten();
        if let (Some(signature), Some((previous, report))) = (&signature, &self.previous)
            && signature == previous
        {
            let mut report = report.clone();
            report["changed"] = json!(0);
            report["unchanged_source_rows_skipped"] = json!(0);
            report["source_unchanged"] = json!(true);
            report["duration_ms"] = json!(started.elapsed().as_millis());
            let at = now();
            s.conn.execute(
                "UPDATE checkpoints SET last_successful_sync_at=? WHERE instance_id=?",
                duckdb::params![at, c.source.instance_id],
            )?;
            s.set(
                &format!("import_report:{}", c.source.instance_id),
                &report.to_string(),
            )?;
            s.set(
                &format!("collector_progress:{}", c.source.instance_id),
                &json!({"state":"synced","projects_discovered":report["projects_discovered"],
                    "projects_completed_this_pass":report["projects_synced"],"finished_at":at})
                .to_string(),
            )?;
            return Ok(report);
        }
        self.previous = None;
        // The first admission already succeeded before reading the signature.
        let mut admitted = true;
        let idle = idle && self.caught_up;
        let options = Options {
            idle_pacing: idle,
            collector_catch_up: !self.caught_up && c.storage.memory_limit_mb >= 1024,
            ..Options::default()
        };
        let report = import_with_admission(c, s, &options, true, || {
            if std::mem::take(&mut admitted) {
                return true;
            }
            if idle {
                std::thread::sleep(Duration::from_millis(25));
            }
            ready()
        })?;
        self.caught_up |= completed(&report);
        if completed(&report)
            && let Some(signature) = signature
            && source_snapshot_signature(c, s, false)
                .ok()
                .flatten()
                .as_ref()
                == Some(&signature)
        {
            self.previous = Some((signature, report.clone()));
        }
        Ok(report)
    }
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
    Ok(report)
}

pub fn error_category(error: &anyhow::Error) -> &'static str {
    let message = format!("{error:#}").to_lowercase();
    if message.contains("background job exceeded its time limit") {
        "background_job_timeout"
    } else if error.downcast_ref::<serde_json::Error>().is_some() {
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

#[cfg(test)]
mod replay_tests {
    use super::*;

    #[test]
    fn replay_waits_for_a_commit_to_be_published_in_the_wal_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source.sqlite");
        let source = rusqlite::Connection::open(&path)?;
        source.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE records(id); INSERT INTO records VALUES (1)",
        )?;
        let mut wal = std::fs::read(dir.path().join("source.sqlite-wal"))?;
        let published = published_wal_header(&path, &wal).context("Read the committed WAL")?;
        let page = u32::from_be_bytes(wal[8..12].try_into()?) as usize;
        let last = u32::from_ne_bytes(published[16..20].try_into()?) as usize;
        let frame = 32 + (last - 1) * (page + 24);
        // Model the point at which a commit has reached the WAL while the
        // reader-visible WAL index still advertises the preceding commit.
        wal.extend_from_within(frame..frame + page + 24);
        assert!(published_wal_header(&path, &wal).is_none());
        Ok(())
    }
}
