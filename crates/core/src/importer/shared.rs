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

type Revisions = HashMap<(String, String), String>;

struct ProjectState {
    checkpoint: String,
    revisions: Revisions,
    overrides: HashMap<String, String>,
    tombstones: Vec<Value>,
    capture_source: &'static str,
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
