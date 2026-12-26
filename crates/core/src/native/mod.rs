//! History read directly from each coding CLI's own files, for turns T3 Code never saw.
//!
//! Every reader turns one source file (or folder) into `Session`s. This module turns sessions into the same records the
//! T3 importer writes, so analytics, MCP and the dashboard need no second code path. Both the full installation and the
//! outbound agent compile this module; it only reads, and never opens a CLI's credentials.
//!
//! T3 stays the authority for a session it started: those turns are skipped here, so nothing is counted twice.
use crate::{
    privacy,
    storage::{Incoming, content_expired, parse_time, strip_expired_content},
};
use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

mod antigravity;
mod claude;
mod codex;
mod copilot;
mod cursor;
mod google;
mod grok;
mod muse;
mod pi;
mod sqlite;
mod stores;
#[cfg(test)]
mod tests;

/// Stored with every file stamp. Raising it makes every file be read again once.
const PARSER: &str = "native1";
/// The longest text kept from one prompt, answer or tool field. Counts describe the kept text.
const MAX_TEXT: usize = 32 * 1024;
/// An unfinished last turn counts as interrupted once its file has been quiet this long.
const QUIET: Duration = Duration::from_secs(30 * 60);
pub const VERSION_PREFIX: &str = "native:";
pub const SOURCE: &str = "native_cli";

#[derive(Default, Clone)]
pub(crate) struct Text {
    pub id: String,
    pub at: String,
    pub body: String,
}

#[derive(Default, Clone)]
pub(crate) struct Tool {
    /// Unique across every session of the harness.
    pub id: String,
    pub name: String,
    pub at: String,
    pub ended: String,
    /// Empty while no result was recorded.
    pub status: &'static str,
    pub exit_code: Option<i64>,
    pub input: Value,
    pub output: Value,
}

/// Token counts as Runtrace stores them: input includes cache reads and writes, output includes reasoning.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub(crate) struct Usage {
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
    pub reasoning: i64,
}

impl Usage {
    fn valid(self) -> bool {
        let Self {
            input,
            cached,
            written,
            output,
            reasoning,
        } = self;
        [input, cached, written, output, reasoning]
            .iter()
            .all(|n| (0..=1_000_000_000_000).contains(n))
            && cached + written <= input
            && reasoning <= output
    }
}

#[derive(Default, Clone)]
pub(crate) struct Turn {
    /// Unique across every session of the harness, and the same each time the file is read.
    pub id: String,
    pub started: String,
    pub ended: String,
    /// Empty while the turn has not finished.
    pub status: &'static str,
    pub model: String,
    pub prompts: Vec<Text>,
    pub answers: Vec<Text>,
    pub tools: Vec<Tool>,
    /// By request, so a repeated log line replaces its earlier copy. None marks usage this turn cannot report.
    pub usage: BTreeMap<String, Usage>,
}

impl Turn {
    fn touch(&mut self, at: &str) {
        if at > self.ended.as_str() {
            self.ended = at.into();
        }
    }
    fn is_empty(&self) -> bool {
        self.prompts.is_empty()
            && self.answers.is_empty()
            && self.tools.is_empty()
            && self.usage.is_empty()
    }
}

#[derive(Default, Clone)]
pub(crate) struct Session {
    pub id: String,
    /// The session that started this one as a sub-agent, and the first session of that chain.
    pub parent: Option<String>,
    pub root: Option<String>,
    pub depth: usize,
    pub cwd: String,
    pub title: String,
    pub version: String,
    pub turns: Vec<Turn>,
}

impl Session {
    /// Starts a turn. A turn still open before it ended without saying so.
    fn begin(&mut self, id: String, at: &str) -> &mut Turn {
        self.close("interrupted");
        self.turns.push(Turn {
            id,
            started: at.into(),
            ended: at.into(),
            ..Default::default()
        });
        self.turns.last_mut().expect("a turn was just added")
    }
    fn close(&mut self, status: &'static str) {
        if let Some(turn) = self.turns.last_mut()
            && turn.status.is_empty()
        {
            turn.status = status;
        }
    }
}

/// Turns one file into its sessions. None when all of them belong to T3.
type Reader = fn(&Path, &Known) -> Result<Option<Vec<Session>>>;

/// One session's files. The first is what the reader opens; all of them decide whether it changed.
struct Unit {
    harness: String,
    read: Reader,
    files: Vec<PathBuf>,
}

impl Unit {
    fn key(&self) -> String {
        privacy::hash(&self.files[0].to_string_lossy())
    }
    /// Sizes and times of every file. None when the main file is gone.
    fn stamp(&self) -> Option<(String, Duration, std::time::SystemTime)> {
        let mut text = PARSER.to_string();
        let mut newest = std::time::UNIX_EPOCH;
        for (index, file) in self.files.iter().enumerate() {
            let Ok(meta) = fs::metadata(file) else {
                if index == 0 {
                    return None;
                }
                continue;
            };
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            newest = newest.max(modified);
            let nanos = modified
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            text.push_str(&format!(":{}:{nanos}", meta.len()));
        }
        // A clock set back must not make a finished file look busy forever.
        let quiet = std::time::SystemTime::now()
            .duration_since(newest)
            .unwrap_or(QUIET);
        Some((text, quiet, newest))
    }
}

/// What T3 already records on this computer.
#[derive(Default)]
pub struct Known {
    sessions: HashSet<String>,
    projects: HashMap<String, String>,
    pub present: bool,
}

impl Known {
    /// A T3 database that is missing means T3 is not used here. One that cannot be read is an error, because guessing
    /// would count its sessions a second time.
    pub fn load(path: &str) -> Result<Self> {
        if !Path::new(path).exists() {
            return Ok(Self::default());
        }
        let db =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .context("Cannot open T3 SQLite read-only")?;
        db.busy_timeout(Duration::from_secs(5))?;
        let exists = |table: &str| -> Result<bool> {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
                [table],
                |r| r.get(0),
            )?)
        };
        let mut known = Self {
            present: true,
            ..Default::default()
        };
        if exists("orchestration_v2_projection_provider_threads")? {
            let mut stmt = db.prepare("SELECT provider_thread_id,json_extract(payload_json,'$.nativeThreadRef.nativeId') FROM orchestration_v2_projection_provider_threads")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                if let Some((_, native)) = id.split_once(":native-thread:") {
                    known.sessions.insert(session_key(native));
                }
                if let Some(native) = row.get::<_, Option<String>>(1)? {
                    known.sessions.insert(session_key(&native));
                }
            }
        }
        // Sessions T3 resumed before it kept the table above.
        if exists("provider_session_runtime")? {
            let mut stmt = db.prepare("SELECT resume_cursor_json FROM provider_session_runtime WHERE resume_cursor_json IS NOT NULL")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                if let Ok(Value::Object(cursor)) = serde_json::from_str(&row.get::<_, String>(0)?) {
                    known
                        .sessions
                        .extend(cursor.values().filter_map(Value::as_str).map(session_key));
                }
            }
        }
        if exists("projection_projects")? {
            let root = db
                .prepare("SELECT 1 FROM pragma_table_info('projection_projects') WHERE name='workspace_root'")?
                .exists([])?;
            if root {
                let mut stmt = db.prepare("SELECT workspace_root,project_id FROM projection_projects WHERE deleted_at IS NULL AND workspace_root IS NOT NULL")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let (root, id): (String, String) = (row.get(0)?, row.get(1)?);
                    known.projects.insert(path_key(&root), id);
                }
            }
        }
        Ok(known)
    }
    fn session(&self, id: &str) -> bool {
        self.sessions.contains(&session_key(id))
    }
}

/// Most sessions are named by an id, Pi's by the path of its file.
fn session_key(id: &str) -> String {
    path_key(id).to_lowercase()
}

/// Windows paths differ only by case and separator; the same folder must stay one project.
fn path_key(path: &str) -> String {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let trimmed = path.trim_end_matches(['/', '\\']);
    if path.contains('\\') || path.as_bytes().get(1) == Some(&b':') {
        trimmed.replace('\\', "/").to_lowercase()
    } else {
        trimmed.into()
    }
}

/// Where and how to read, fixed for one pass.
pub struct Scope<'a> {
    pub home: PathBuf,
    pub instance: &'a str,
    pub display_name: &'a str,
    pub policy: &'a str,
    pub key: Option<[u8; 32]>,
    pub retention_days: i64,
    /// Turns that started before this instant stay out, for a store that already holds them from another import.
    pub since: Option<DateTime<Utc>>,
    pub known: Known,
}

/// Receives records in order. `stamp` and `finished` remember which files were read completely.
pub trait Sink {
    fn stamp(&self, key: &str) -> Option<String>;
    /// None leaves the project's records out.
    fn policy(&self, project: &str) -> Option<String>;
    fn accept(&mut self, rows: Vec<Incoming>) -> Result<()>;
    fn finished(&mut self, key: String, stamp: String) -> Result<()>;
    fn running(&mut self) -> bool;
}

#[derive(Default, Clone, serde::Serialize)]
pub struct Harness {
    pub files: usize,
    pub read: usize,
    pub sessions: usize,
    pub turns: usize,
    /// Files whose turns T3 records already.
    pub left_to_t3: usize,
    pub unreadable: usize,
}

#[derive(Default, serde::Serialize)]
pub struct Report {
    pub harnesses: BTreeMap<String, Harness>,
    pub complete: bool,
}

/// Reads every changed file once. A file that cannot be read is counted and does not stop the others.
pub fn collect(scope: &Scope<'_>, sink: &mut dyn Sink) -> Result<Report> {
    let units = discover(&scope.home, &|name| {
        std::env::var_os(name).map(PathBuf::from)
    });
    collect_units(scope, units, sink)
}

fn collect_units(scope: &Scope<'_>, units: Vec<Unit>, sink: &mut dyn Sink) -> Result<Report> {
    let mut report = Report::default();
    let mut folders = Folders::default();
    let mut sent = HashSet::new();
    for unit in units {
        if !sink.running() {
            return Ok(report);
        }
        let totals = report.harnesses.entry(unit.harness.clone()).or_default();
        totals.files += 1;
        let Some((stamp, quiet, newest)) = unit.stamp() else {
            continue;
        };
        let stamp = format!("{stamp}:{}", scope.policy);
        let waiting = format!("{stamp}:open");
        let key = unit.key();
        // An unfinished turn in an unchanged file has nothing new until it has been quiet long enough to count as ended.
        if sink
            .stamp(&key)
            .is_some_and(|known| known == stamp || (known == waiting && quiet < QUIET))
        {
            continue;
        }
        // Nothing was written since the instant capture starts at, so there is nothing to read.
        if scope
            .since
            .is_some_and(|since| DateTime::<Utc>::from(newest) < since)
        {
            sink.finished(key, stamp)?;
            continue;
        }
        totals.read += 1;
        let parsed = (unit.read)(&unit.files[0], &scope.known);
        let sessions = match parsed {
            Ok(Some(sessions)) => sessions,
            Ok(None) => {
                totals.left_to_t3 += 1;
                sink.finished(key, stamp)?;
                continue;
            }
            Err(error) => {
                totals.unreadable += 1;
                tracing::debug!(operation = "native_read", harness = unit.harness, error = %error);
                // A file in use may be readable on the next pass. One left alone this long will not be until it changes.
                if quiet >= QUIET {
                    sink.finished(key, stamp)?;
                }
                continue;
            }
        };
        let mut open = false;
        for mut session in sessions {
            if quiet >= QUIET {
                session.close("interrupted");
            }
            open |= session.turns.last().is_some_and(|t| t.status.is_empty());
            session.turns.retain(|t| {
                !t.status.is_empty()
                    && !t.is_empty()
                    && parse_time(&t.started)
                        .is_some_and(|at| scope.since.is_none_or(|since| at >= since))
            });
            if session.id.is_empty() || session.turns.is_empty() {
                continue;
            }
            let folder = folders.resolve(&session.cwd, &scope.known);
            let Some(policy) = sink.policy(&folder.project).filter(|p| p != "disabled") else {
                continue;
            };
            totals.sessions += 1;
            totals.turns += session.turns.len();
            let mut rows = Vec::new();
            if !scope.known.present && sent.insert(String::new()) {
                rows.push(instance_row(scope));
            }
            if !folder.known && sent.insert(folder.project.clone()) {
                rows.push(folder.row());
            }
            session_rows(
                scope,
                &unit.harness,
                &policy,
                &folder.project,
                session,
                &mut rows,
            )?;
            sink.accept(rows)?;
        }
        sink.finished(key, if open { waiting } else { stamp })?;
    }
    report.complete = true;
    Ok(report)
}

/// Finds each CLI's history. Only folders and files that hold sessions are listed, never whole settings folders.
fn discover(home: &Path, env: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |harness: &str, read: Reader, files: Vec<PathBuf>| {
        if seen.insert(files[0].clone()) {
            units.push(Unit {
                harness: harness.into(),
                read,
                files,
            });
        }
    };
    let find = |root: PathBuf, depth: usize, wanted: &dyn Fn(&str) -> bool| {
        let mut files = Vec::new();
        walk(&root, depth, wanted, &mut files);
        files.sort();
        files
    };
    let jsonl = |name: &str| name.ends_with(".jsonl");
    let homes = |variable: &str, usual: &str| {
        let mut roots = vec![home.join(usual)];
        roots.extend(env(variable).filter(|p| p.is_absolute()));
        roots
    };

    let mut claude = homes("CLAUDE_CONFIG_DIR", ".claude");
    claude.push(home.join(".config/claude"));
    for root in claude {
        for file in find(root.join("projects"), 8, &jsonl) {
            add("claudeAgent", claude::read, vec![file]);
        }
    }

    let mut codex: Vec<_> = homes("CODEX_HOME", ".codex")
        .into_iter()
        .map(|root| ("codex".to_string(), root))
        .collect();
    for folder in folders(home) {
        // Alternate homes such as .codex-ollama are named the way T3 names them.
        let name = folder.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if let Some(variant) = name.strip_prefix(".codex-")
            && !variant.is_empty()
            && variant
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            codex.push((format!("codex-{variant}"), folder.clone()));
        }
    }
    let rollout = |name: &str| {
        name.starts_with("rollout-") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
    };
    for (harness, root) in codex {
        for part in ["sessions", "archived_sessions"] {
            for file in find(root.join(part), 4, &rollout) {
                add(&harness, codex::read, vec![file]);
            }
        }
    }

    for part in ["antigravity-cli", "antigravity", "antigravity-ide"] {
        let root = home.join(".gemini").join(part);
        let logs = |id: &std::ffi::OsStr| {
            let logs = root.join("brain").join(id).join(".system_generated/logs");
            [
                logs.join("transcript_full.jsonl"),
                logs.join("transcript.jsonl"),
            ]
        };
        let mut named = HashSet::new();
        for file in find(root.join("conversations"), 0, &|n| n.ends_with(".db")) {
            let id = file.file_stem().unwrap_or_default().to_owned();
            let mut files = vec![file.clone(), sqlite::wal(&file)];
            files.extend(logs(&id));
            named.insert(id);
            add("antigravity", antigravity::read, files);
        }
        // Older conversations are encrypted and leave only this readable log.
        for folder in folders(&root.join("brain")) {
            let id = folder.file_name().unwrap_or_default();
            if !named.contains(id)
                && let Some(file) = logs(id).into_iter().find(|f| f.exists())
            {
                add("antigravity", antigravity::read, vec![file]);
            }
        }
    }

    for root in homes("GROK_HOME", ".grok") {
        for file in find(root.join("sessions"), 2, &|n| n == "updates.jsonl") {
            let summary = file.with_file_name("summary.json");
            add("grok", grok::read, vec![file, summary]);
        }
    }

    for project in folders(&home.join(".cursor/projects")) {
        for file in find(project.join("sdk-agent-store"), 1, &|n| n == "index.db") {
            let mut files = vec![file.clone(), sqlite::wal(&file)];
            files.extend(find(project.join("agent-transcripts"), 1, &jsonl));
            add("cursor", cursor::read, files);
        }
    }

    // Nested folders are a session's sub-agents.
    for file in find(home.join(".local/share/muse/sessions"), 8, &|n| {
        n == "session.jsonl"
    }) {
        add("muse", muse::read, vec![file]);
    }
    for root in homes("PI_CODING_AGENT_DIR", ".pi/agent") {
        for file in find(root.join("sessions"), 2, &jsonl) {
            add("pi", pi::read, vec![file]);
        }
    }

    let chat = |name: &str| name.ends_with(".json") || name.ends_with(".jsonl");
    for project in folders(&home.join(".gemini/tmp")) {
        for file in find(project.join("chats"), 2, &chat) {
            add("gemini", google::gemini, vec![file]);
        }
    }
    for part in ["projects", "tmp"] {
        for project in folders(&home.join(".qwen").join(part)) {
            for file in find(project.join("chats"), 0, &jsonl) {
                add("qwen", google::qwen, vec![file]);
            }
        }
    }
    for folder in folders(&home.join(".copilot/session-state")) {
        let file = folder.join("events.jsonl");
        if file.exists() {
            add("copilot", copilot::read, vec![file]);
        }
    }

    // On Windows these two also use the Unix layout, or the local app data folder.
    let mut data = vec![home.join(".local/share")];
    data.extend(env("XDG_DATA_HOME").filter(|p| p.is_absolute()));
    if cfg!(windows) {
        data.push(home.join("AppData/Local"));
    }
    for root in data {
        let file = root.join("opencode/opencode.db");
        if file.exists() {
            let log = sqlite::wal(&file);
            add("opencode", stores::opencode, vec![file, log]);
        }
        let list: Value = fs::read(root.join("crush/projects.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        for project in list["projects"].as_array().into_iter().flatten() {
            let file = Path::new(str_at(project, "data_dir")).join("crush.db");
            let blocked = cfg!(target_os = "macos") && guarded(&file, home);
            if file.is_absolute() && !blocked && file.exists() {
                let log = sqlite::wal(&file);
                add("crush", stores::crush, vec![file, log]);
            }
        }
    }
    units
}

/// Direct subfolders, in a stable order.
fn folders(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// Symbolic links are not followed, so a link cannot lead outside a CLI's own folder or loop.
fn walk(root: &Path, depth: usize, wanted: &dyn Fn(&str) -> bool, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() && depth > 0 {
            walk(&path, depth - 1, wanted, out);
        } else if kind.is_file() && entry.file_name().to_str().is_some_and(wanted) {
            out.push(path);
        }
    }
}

#[derive(Clone)]
struct Folder {
    project: String,
    known: bool,
    root: String,
    remote: Option<String>,
    branch: Option<String>,
}

#[derive(Default)]
struct Folders(HashMap<String, Folder>);

impl Folders {
    /// A session belongs to its repository, whichever subfolder or worktree it ran in.
    fn resolve(&mut self, cwd: &str, known: &Known) -> Folder {
        let key = path_key(cwd);
        if let Some(found) = self.0.get(&key) {
            return found.clone();
        }
        let git = repository(Path::new(cwd));
        let root = git
            .as_ref()
            .map(|(root, _)| root.to_string_lossy().into_owned())
            .unwrap_or_else(|| cwd.to_string());
        let config = git.as_ref().map(|(_, dir)| dir);
        let known_id = known
            .projects
            .get(&key)
            .or_else(|| known.projects.get(&path_key(&root)));
        let folder = Folder {
            project: known_id.cloned().unwrap_or_else(|| {
                format!("native-project:{}", &privacy::hash(&path_key(&root))[..24])
            }),
            known: known_id.is_some(),
            remote: config.and_then(|dir| origin(&dir.join("config"))),
            branch: config
                .and_then(|dir| fs::read_to_string(dir.join("HEAD")).ok())
                .and_then(|head| {
                    head.trim()
                        .strip_prefix("ref: refs/heads/")
                        .map(str::to_owned)
                }),
            root,
        };
        self.0.insert(key, folder.clone());
        folder
    }
}

/// The working folder and git folder of the repository around `path`. A linked worktree leads to its main repository.
fn repository(path: &Path) -> Option<(PathBuf, PathBuf)> {
    if !path.is_absolute()
        || (cfg!(target_os = "macos") && guarded(path, dirs::home_dir()?.as_path()))
    {
        return None;
    }
    for dir in path.ancestors() {
        let git = dir.join(".git");
        let Ok(meta) = fs::metadata(&git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dir.into(), git));
        }
        let text = fs::read_to_string(&git).ok()?;
        let target = dir.join(text.trim().strip_prefix("gitdir:")?.trim());
        // <main>/.git/worktrees/<name>
        let main = target.parent()?.parent()?;
        return if target.parent()?.file_name()? == "worktrees" && main.file_name()? == ".git" {
            Some((main.parent()?.into(), main.into()))
        } else {
            Some((dir.into(), target))
        };
    }
    None
}

/// Folders where macOS asks the person before a background program may look. An unanswered question blocks the read,
/// so a project there is named by its path alone.
fn guarded(path: &Path, home: &Path) -> bool {
    path.starts_with("/Volumes")
        || path.strip_prefix(home).is_ok_and(|rest| {
            [
                "Desktop",
                "Documents",
                "Downloads",
                "Pictures",
                "Movies",
                "Music",
                "Library",
            ]
            .iter()
            .any(|folder| rest.starts_with(folder))
        })
}

fn origin(config: &Path) -> Option<String> {
    let text = fs::read_to_string(config).ok()?;
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == r#"[remote "origin"]"#;
        } else if inside
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == "url"
        {
            return Some(crate::storage::canonical_remote(value.trim()));
        }
    }
    None
}

fn row(kind: &str, source: &str, project: &str, thread: &str, date: &str, data: Value) -> Incoming {
    Incoming {
        kind: kind.into(),
        source: source.into(),
        project: project.into(),
        thread: thread.into(),
        run: String::new(),
        date: date.into(),
        updated: date.into(),
        quality: "partial".into(),
        version: VERSION_PREFIX.into(),
        capture_source: SOURCE,
        data,
    }
}

impl Folder {
    /// A fixed date keeps the record unchanged whichever session is seen first.
    fn row(&self) -> Incoming {
        let name = self
            .root
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or("No folder");
        let name = privacy::redact(name).0;
        let mut data = json!({"name":name,"repository_path_hash":privacy::hash(&self.root),"repository_root_alias":name,"git_remote_hash":null,"git_remote_alias":null,"logical_project_id":null,"current_branch":self.branch.as_deref().map(|b| privacy::redact(b).0)});
        if let Some(remote) = &self.remote {
            data["git_remote_hash"] = json!(privacy::hash(remote));
            data["logical_project_id"] = data["git_remote_hash"].clone();
            data["git_remote_alias"] = json!(privacy::redact(remote).0);
        }
        row(
            "project",
            &self.project,
            &self.project,
            "",
            "1970-01-01T00:00:00Z",
            data,
        )
    }
}

fn instance_row(scope: &Scope<'_>) -> Incoming {
    row(
        "instance",
        scope.instance,
        "",
        "",
        "1970-01-01T00:00:00Z",
        json!({"display_name":scope.display_name,"connection_type":"native_cli_logs","capabilities":["projects","threads","runs","messages","tools","agents"],"quota":"unavailable"}),
    )
}

fn cut(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut end = text.floor_char_boundary(limit);
    // Splitting an opaque token can leave too little for the redactor to recognize.
    let token_byte = |b: &u8| b.is_ascii_alphanumeric() || b"_-./+=~".contains(b);
    if token_byte(&text.as_bytes()[end]) {
        while end > 0 && token_byte(&text.as_bytes()[end - 1]) {
            end -= 1;
        }
    }
    text.truncate(end);
    true
}

/// Bounds every string in a tool's input or output, so one command's output cannot fill the database.
fn cut_value(value: &mut Value, left: &mut usize) -> bool {
    match value {
        Value::String(text) => {
            let cut_here = cut(text, *left);
            *left = if cut_here { 0 } else { *left - text.len() };
            cut_here
        }
        Value::Array(items) => items.iter_mut().fold(false, |c, v| cut_value(v, left) | c),
        Value::Object(fields) => fields
            .iter_mut()
            .fold(false, |c, (_, v)| cut_value(v, left) | c),
        _ => false,
    }
}

fn millis(from: &str, to: &str) -> Value {
    match (parse_time(from), parse_time(to)) {
        (Some(a), Some(b)) if b >= a => json!((b - a).num_milliseconds()),
        _ => Value::Null,
    }
}

fn category(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "bash"
        | "shell"
        | "exec"
        | "exec_command"
        | "command_execution"
        | "run_command"
        | "run_shell_command"
        | "powershell"
        | "local_shell"
        | "terminal"
        | "execute"
        | "run_terminal_cmd"
        | "run_terminal_command" => "shell",
        "edit"
        | "write"
        | "multiedit"
        | "notebookedit"
        | "apply_patch"
        | "file_change"
        | "write_file"
        | "replace"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "search_replace"
        | "edit_file"
        | "patch" => "file_write",
        "grep" | "glob" | "websearch" | "web_search" | "grep_search" | "find_by_name"
        | "codebase_search" | "search_web" | "google_web_search" | "list_dir" | "ls" | "find"
        | "file_search" => "search",
        _ => "unknown",
    }
}

fn label(harness: &str) -> String {
    let name = match harness.split('-').next().unwrap_or(harness) {
        "claudeAgent" => "Claude Code",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "cursor" => "Cursor",
        "muse" => "Muse",
        "pi" => "Pi",
        "gemini" => "Gemini CLI",
        "qwen" => "Qwen Code",
        "copilot" => "Copilot",
        "opencode" => "OpenCode",
        "crush" => "Crush",
        other => other,
    };
    format!("{name} session")
}

pub(crate) fn thread_id(harness: &str, session: &str) -> String {
    // The dashboard and analytics read the harness of a tool or message from this form.
    format!("native-thread:provider:{harness}:native-thread:{session}")
}

fn session_rows(
    scope: &Scope<'_>,
    harness: &str,
    policy: &str,
    project: &str,
    session: Session,
    rows: &mut Vec<Incoming>,
) -> Result<()> {
    let days = scope.retention_days;
    let protect = |body: String, kind: &str, date: &str| -> Result<Value> {
        // Old text keeps its counts and is never queued or stored.
        let policy = if policy == "redacted_only" && content_expired(days, kind, date) {
            "metadata_only"
        } else {
            policy
        };
        Ok(privacy::protect_owned_text(body, policy, scope.key.as_ref())?.into_data())
    };
    let first = rows.len();
    let thread = thread_id(harness, &session.id);
    let parent = session.parent.as_deref().map(|p| thread_id(harness, p));
    let child = parent.is_some();
    let started = session.turns[0].started.clone();
    let ended = session
        .turns
        .iter()
        .map(|t| t.ended.as_str())
        .max()
        .unwrap_or_default()
        .to_string();
    let last = session.turns.last().expect("sessions here have turns");
    let mut title = privacy::redact(session.title.trim()).0;
    if title.is_empty() && matches!(policy, "redacted_only" | "full_encrypted") {
        let opening = session.turns.iter().find_map(|t| t.prompts.first());
        // Redact the whole prompt first: a cut secret no longer looks like one.
        let clean = privacy::redact(opening.map_or("", |p| p.body.as_str())).0;
        let line = clean.trim().lines().next().unwrap_or("");
        title = line.chars().take(80).collect();
    }
    if title.is_empty() {
        title = label(harness);
    }
    let mut thread_row = row(
        "thread",
        &thread,
        project,
        &thread,
        &started,
        json!({"title":title,"thread_type":if child {"child"} else {"primary"},"parent_thread_id":parent,
            "root_thread_id":session.root.as_deref().or(session.parent.as_deref()).map_or_else(|| thread.clone(), |r| thread_id(harness, r)),
            "depth":session.depth.max(usize::from(child)),"lineage_resolved":true,
            "relationship_to_parent":child.then_some("subagent"),"branch":null,"worktree_available":false,
            "model":(!last.model.is_empty()).then_some(&last.model),"archived_at":null,"tool_coverage":"partial","token_usage":null}),
    );
    thread_row.updated.clone_from(&ended);
    rows.push(thread_row);
    if let Some(parent) = &parent {
        let task = session.turns[0].prompts.first().map(|p| p.body.clone());
        let result = last.answers.last().map(|a| a.body.clone());
        let mut content = json!({"task":task,"result":result});
        cut_value(&mut content, &mut { MAX_TEXT });
        let policy = if policy == "redacted_only" && content_expired(days, "agent", &started) {
            "metadata_only"
        } else {
            policy
        };
        let mut data =
            privacy::protect_owned_json(content, policy, scope.key.as_ref())?.into_data();
        data["status"] = json!(last.status);
        data["duration_ms"] = millis(&started, &ended);
        data["model"] = json!((!last.model.is_empty()).then_some(&last.model));
        data["started_at"] = json!(started);
        data["completed_at"] = json!(ended);
        data["agent_type"] = json!("provider_native_subagent");
        data["child_thread_id"] = json!(thread);
        data["parent_agent_run_id"] = Value::Null;
        data["completion_delivery_state"] = Value::Null;
        data["result_returned_to_parent"] = Value::Null;
        rows.push(row(
            "agent",
            &format!("native-agent:{thread}"),
            project,
            parent,
            &started,
            data,
        ));
    }
    let mut asked = false;
    for turn in session.turns {
        let run = format!("native-run:{harness}:{}", turn.id);
        let model = (!turn.model.is_empty()).then_some(&turn.model);
        let prompt = turn
            .prompts
            .first()
            .map(|p| format!("native-prompt:{harness}:{}", p.id));
        let duration = millis(&turn.started, &turn.ended);
        let mut run_row = row(
            "run",
            &run,
            project,
            &thread,
            &turn.started,
            json!({"duration_ms":duration,"provider":harness,"requested_model":model,"resolved_model":null,"status":turn.status,
                "started_at":turn.started,"completed_at":turn.ended,"user_message_id":prompt,
                "attempts":{"coverage":"unsupported","observed":null,"reattempts":null,"steering_restarts":null},
                "input_tokens":null,"cached_input_tokens":null,"output_tokens":null,"reasoning_tokens":null,"total_tokens":null}),
        );
        run_row.run.clone_from(&run);
        rows.push(run_row);

        let mut total = Usage::default();
        for usage in turn.usage.values() {
            total.input += usage.input;
            total.cached += usage.cached;
            total.written += usage.written;
            total.output += usage.output;
            total.reasoning += usage.reasoning;
        }
        let measured = !turn.usage.is_empty() && turn.usage.values().all(|u| u.valid());
        let count = |n: i64| if measured { json!(n) } else { Value::Null };
        let mut turn_row = row(
            "model_turn",
            &format!("native-turn:{harness}:{}", turn.id),
            project,
            &thread,
            &turn.started,
            json!({"usage_scope":if measured {"main_agent"} else {"unavailable"},"usage_status":if measured {"complete"} else {"unavailable"},
                "input_tokens":count(total.input),"cached_input_tokens":count(total.cached),"cache_write_tokens":count(total.written),
                "output_tokens":count(total.output),"reasoning_tokens":count(total.reasoning),"total_tokens":count(total.input + total.output),
                "has_subagents":null,"provider":harness,"requested_model":model,"resolved_model":model,"model":model,"model_source":"native_log",
                "status":turn.status,"duration_ms":duration,"started_at":turn.started,"completed_at":turn.ended,"node_id":null,
                "provider_thread_id":format!("provider-thread:provider:{harness}:native-thread:{}", session.id),
                "native_turn_id":turn.id,"native_requests":turn.usage.len(),"prompt_id":prompt,
                "max_request_input":count(turn.usage.values().map(|u| u.input).max().unwrap_or(0))}),
        );
        turn_row.run.clone_from(&run);
        turn_row.updated.clone_from(&turn.ended);
        rows.push(turn_row);

        for (kind, texts) in [("prompt", turn.prompts), ("answer", turn.answers)] {
            for mut text in texts {
                let truncated = cut(&mut text.body, MAX_TEXT);
                let mut data = protect(text.body, kind, &text.at)?;
                data["source_message_id"] = json!(text.id);
                data["model"] = json!(model);
                data["status"] = json!(turn.status);
                data["prompt_id"] = json!(prompt);
                data["prompt_type"] = json!(match (kind, child, asked) {
                    ("answer", _, _) => "unknown",
                    (_, true, false) => "subagent_task",
                    (_, true, true) => "unknown",
                    (_, false, false) => "primary",
                    (_, false, true) => "follow_up",
                });
                asked |= kind == "prompt";
                if truncated {
                    data["source_truncated"] = json!(true);
                }
                let mut text_row = row(
                    kind,
                    &format!("native-{kind}:{harness}:{}", text.id),
                    project,
                    &thread,
                    &text.at,
                    data,
                );
                text_row.run.clone_from(&run);
                rows.push(text_row);
            }
        }
        for tool in turn.tools {
            let mut content =
                json!({"arguments":tool.input,"result":tool.output,"diff":null,"file":null});
            let truncated = cut_value(&mut content, &mut { MAX_TEXT });
            let policy = if policy == "redacted_only" && content_expired(days, "tool", &tool.at) {
                "metadata_only"
            } else {
                policy
            };
            let mut data =
                privacy::protect_owned_json(content, policy, scope.key.as_ref())?.into_data();
            let status = if tool.status.is_empty() {
                "interrupted"
            } else {
                tool.status
            };
            data["status"] = json!(status);
            data["duration_ms"] = millis(&tool.at, &tool.ended);
            data["model"] = json!(model);
            data["started_at"] = json!(tool.at);
            data["completed_at"] = json!((!tool.ended.is_empty()).then_some(&tool.ended));
            data["tool_name"] = json!(tool.name);
            data["tool_category"] = json!(category(&tool.name));
            data["exit_code"] = json!(tool.exit_code);
            data["parent_tool_call_id"] = Value::Null;
            data["provider_turn_id"] = json!(format!("native-turn:{harness}:{}", turn.id));
            if truncated {
                data["source_truncated"] = json!(true);
            }
            let mut tool_row = row(
                "tool",
                &format!("native-tool:{harness}:{}", tool.id),
                project,
                &thread,
                &tool.at,
                data,
            );
            tool_row.run.clone_from(&run);
            rows.push(tool_row);
        }
    }
    let version = format!("{VERSION_PREFIX}{harness}/{}", session.version);
    for row in &mut rows[first..] {
        row.version.clone_from(&version);
        strip_expired_content(days, &row.kind, &row.date, &mut row.data);
    }
    Ok(())
}

/// Log times in one format, so text order is time order.
pub(crate) fn time(value: &str) -> Option<String> {
    parse_time(value).map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}
pub(crate) fn time_ms(value: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp_millis(value)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// Calls `line` with each complete line until it returns false. A last line still being written is left for the next pass.
pub(crate) fn lines(path: &Path, mut line: impl FnMut(&[u8]) -> bool) -> Result<()> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(path)?;
    let mut reader: Box<dyn BufRead> = if path.extension().is_some_and(|e| e == "zst") {
        Box::new(BufReader::with_capacity(
            128 * 1024,
            zstd::stream::read::Decoder::new(file)?,
        ))
    } else {
        Box::new(BufReader::with_capacity(128 * 1024, file))
    };
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer)? == 0 || buffer.last() != Some(&b'\n') {
            return Ok(());
        }
        if !line(&buffer) {
            return Ok(());
        }
    }
}

pub(crate) fn has(line: &[u8], needle: &str) -> bool {
    memchr::memmem::find(line, needle.as_bytes()).is_some()
}
pub(crate) fn str_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}
