#![cfg_attr(windows, windows_subsystem = "windows")]
#[path = "../../core/src/background.rs"]
mod background;
use background::background_command;
#[allow(dead_code)]
#[path = "../../core/src/privacy.rs"]
mod privacy;
// An agent never opens the OS keychain, even on a configuration error.
mod content_key {
    pub fn key(_: bool) -> anyhow::Result<[u8; 32]> {
        anyhow::bail!("Encrypted capture requires a full installation")
    }
}
mod cold {
    pub const IMPORT_HOT_DOCUMENT_CHARS: usize = 4096;
}
#[allow(dead_code)]
mod storage {
    use crate::privacy::hash;
    use serde_json::Value;
    fn retention_cutoff(days: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() - chrono::Duration::days(days)
    }
    include!("../../core/src/storage/shared.rs");
}
mod config {
    pub struct Config {
        pub source: Source,
        pub capture: Capture,
        pub storage: Storage,
    }
    pub struct Source {
        pub instance_id: String,
        pub display_name: String,
        pub sqlite_path: String,
        pub justrunit_sqlite_path: Option<String>,
    }
    pub struct Capture {
        pub default_policy: String,
    }
    pub struct Storage {
        pub content_retention_days: i64,
    }
}
#[path = "../../core/src/importer/decode.rs"]
mod decode;
#[path = "../../core/src/importer/projection_reader.rs"]
mod projections;
use anyhow::{Context, Result, ensure};
use config::Config;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
    time::Duration,
};
use storage::Incoming;
include!("../../core/src/importer/shared.rs");

use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    name: String,
    display_name: String,
    url: String,
    token: String,
    sqlite_path: Option<String>,
    policy: Option<String>,
    #[serde(default)]
    exclude_projects: Vec<String>,
}

impl Pair {
    fn settings(&self) -> Result<Config> {
        let uri = self.url.parse::<ureq::http::Uri>()?;
        let scheme = uri.scheme_str();
        ensure!(
            uri.host().is_some()
                && !self.url.contains('@')
                && uri.query().is_none()
                && uri.path() == "/"
                && (scheme == Some("https")
                    || (scheme == Some("http") && uri.host() == Some("127.0.0.1"))),
            "Use an HTTPS hub origin"
        );
        ensure!(
            self.token.len() == 64 && self.token.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid credential"
        );
        let policy = self.policy.as_deref().unwrap_or("redacted_only");
        ensure!(
            matches!(policy, "metadata_only" | "redacted_only"),
            "Unsupported policy"
        );
        let path = match &self.sqlite_path {
            Some(p) => p.clone(),
            None => dirs::home_dir()
                .context("No home directory")?
                .join(".t3/userdata/statev2.sqlite")
                .to_string_lossy()
                .into_owned(),
        };
        Ok(Config {
            source: config::Source {
                instance_id: self.name.clone(),
                display_name: self.display_name.clone(),
                sqlite_path: path,
                justrunit_sqlite_path: None,
            },
            capture: config::Capture {
                default_policy: policy.into(),
            },
            storage: config::Storage {
                content_retention_days: 90,
            },
        })
    }
}

struct Sender {
    db: Connection,
    http: ureq::Agent,
    pair: Pair,
}
impl Sender {
    fn open(path: &Path, pair: Pair, c: &Config) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA secure_delete=ON;
            CREATE TABLE IF NOT EXISTS binding(id INTEGER PRIMARY KEY, fingerprint TEXT);
            CREATE TABLE IF NOT EXISTS revisions(project TEXT, kind TEXT, source TEXT, revision TEXT,
                PRIMARY KEY(project,kind,source)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS pending(id INTEGER PRIMARY KEY CHECK(id=1), body TEXT NOT NULL);")?;
        let fingerprint = privacy::hash(
            &json!([
                pair.url,
                pair.name,
                c.source.sqlite_path,
                c.capture.default_policy,
                pair.exclude_projects
            ])
            .to_string(),
        );
        db.execute("INSERT OR IGNORE INTO binding VALUES(1,?)", [&fingerprint])?;
        let bound: String =
            db.query_row("SELECT fingerprint FROM binding WHERE id=1", [], |r| {
                r.get(0)
            })?;
        ensure!(
            bound == fingerprint,
            "Cache belongs to a different pairing or policy"
        );
        let http = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        Ok(Self { db, http, pair })
    }

    fn drain(&self) -> Result<()> {
        let Some(body) = self
            .db
            .query_row("SELECT body FROM pending WHERE id=1", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        else {
            return Ok(());
        };
        let receipt = privacy::hash(&body);
        let reply: Value = self
            .http
            .post(format!(
                "{}/sync/v1/push",
                self.pair.url.trim_end_matches('/')
            ))
            .header("authorization", format!("Bearer {}", self.pair.token))
            .header("content-type", "application/json")
            .send(body.as_bytes())?
            .body_mut()
            .read_json()?;
        ensure!(reply["receipt"] == receipt, "Unexpected receipt");
        self.db.execute("DELETE FROM pending WHERE id=1", [])?;
        Ok(())
    }

    fn flush(&self, project: &str, mut batch: ImportBatch) -> Result<()> {
        // Cache changes and the exact bytes they represent become durable together.
        // A failed send aborts decoding. Recovery always drains before reading revisions.
        let tx = self.db.unchecked_transaction()?;
        if let Some(row) = batch.records.last().filter(|r| r.kind == "instance") {
            let digest = privacy::hash(&row.data.to_string());
            let updated = tx.execute(
                "INSERT INTO revisions VALUES('','instance','',?) ON CONFLICT DO UPDATE
                 SET revision=excluded.revision WHERE revision<>excluded.revision",
                [digest],
            )?;
            if updated == 0 {
                batch.records.pop();
            }
        }
        for row in &mut batch.records {
            storage::strip_expired_content(90, &row.kind, &row.date, &mut row.data);
        }
        if !batch.records.is_empty() {
            let body = serde_json::to_string(&Page {
                protocol: 1,
                instance: &self.pair.name,
                rows: &batch.records,
            })?;
            ensure!(body.len() <= 64 * 1024 * 1024, "Oversize page");
            tx.execute("INSERT INTO pending VALUES(1,?)", [body])?;
        }
        {
            let mut upsert = tx.prepare("INSERT OR REPLACE INTO revisions VALUES(?,?,?,?)")?;
            for ((kind, source), hash) in batch.revisions {
                upsert.execute(params![project, kind, source, hash])?;
            }
        }
        tx.commit()?;
        self.drain()
    }

    fn scan(&self, c: &Config) -> Result<()> {
        self.drain()?;
        let source = open_source(c, false)?;
        let projects=source.prepare(
            "SELECT project_id FROM projection_projects WHERE deleted_at IS NULL ORDER BY project_id"
        )?
            .query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let mut snapshot = ThreadSnapshot::default();
        for project in projects {
            if self.pair.exclude_projects.contains(&project) {
                continue;
            }
            let revisions = self
                .db
                .prepare("SELECT kind,source,revision FROM revisions WHERE project=?")?
                .query_map([&project], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
                .collect::<rusqlite::Result<Revisions>>()?;
            let state = ProjectState {
                checkpoint: String::new(),
                revisions,
                overrides: HashMap::new(),
                tombstones: vec![],
                capture_source: "t3_sqlite_v2",
            };
            let options = Options {
                project: Some(project.clone()),
                ..Default::default()
            };
            decode::decode_project(
                c,
                &options,
                &source,
                None,
                Some(&mut snapshot),
                &state,
                false,
                None,
                |batch, _, _| self.flush(&project, std::mem::take(batch)),
            )?;
        }
        Ok(())
    }
}
#[derive(serde::Serialize)]
struct Page<'a> {
    protocol: u8,
    instance: &'a str,
    rows: &'a [Incoming],
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().unwrap_or_default();
    #[cfg(windows)]
    if mode.is_empty() {
        return install_windows();
    }
    let path = PathBuf::from(args.next().context("Expected pairing file")?).canonicalize()?;
    ensure!(
        mode == "--once" || mode == "--run" || mode == "--repair",
        "Invalid mode"
    );
    ensure!(
        path.extension().is_some_and(|s| s == "toml"),
        "Expected TOML configuration"
    );
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()?;
    let pair: Pair = toml::from_str(&fs::read_to_string(&path)?)?;
    let c = pair.settings()?;
    let cache = path.with_extension("cache.sqlite");
    if let Ok(source) = fs::canonicalize(&c.source.sqlite_path) {
        ensure!(
            cache.canonicalize().unwrap_or_else(|_| cache.clone()) != source,
            "Cache overlaps source"
        );
    }
    let sender = Sender::open(&cache, pair, &c)?;
    if mode == "--repair" {
        sender.drain()?;
        sender.db.execute("DELETE FROM revisions", [])?;
    }
    let mut delay = 5;
    let mut last = None;
    loop {
        let stamp = |p: &str| {
            fs::metadata(p)
                .and_then(|m| Ok((m.modified()?, m.len())))
                .ok()
        };
        let src = &c.source.sqlite_path;
        let current = (
            stamp(src),
            stamp(&format!("{src}-wal")),
            chrono::Utc::now().date_naive(),
        );
        if last.as_ref() != Some(&current) {
            let result = sender.scan(&c);
            let state = if result.is_ok() { "synced" } else { "retrying" };
            fs::write(
                path.with_extension("status"),
                format!("{} {state}\n", chrono::Utc::now().to_rfc3339()),
            )?;
            if mode != "--run" {
                return result;
            }
            if result.is_err() {
                std::thread::sleep(Duration::from_secs(delay));
                delay = (delay * 2).min(300);
                last = None;
                continue;
            }
            delay = 5;
            last = Some(current);
        }
        std::thread::sleep(Duration::from_secs(60));
    }
}
fn main() {
    if run().is_err() {
        eprintln!("Runtrace agent could not sync. Check pairing, source and hub availability.");
        std::process::exit(1);
    }
}

// Double-click the GUI executable alongside agent.toml. Use versioned files
// because Windows keeps a running executable locked until sign-out.
#[cfg(windows)]
fn install_windows() -> Result<()> {
    use sha2::{Digest, Sha256};
    let exe = std::env::current_exe()?;
    let root = dirs::data_local_dir()
        .context("No local app data")?
        .join("RuntraceAgent");
    fs::create_dir_all(&root)?;
    let config = root.join("agent.toml");
    let first = !config.exists();
    if first {
        let content = fs::read_to_string(exe.with_file_name("agent.toml"))?;
        toml::from_str::<Pair>(&content)?.settings()?;
        fs::write(&config, content)?;
    }
    let bytes = fs::read(&exe)?;
    let target = root.join(format!(
        "agent-{}.exe",
        &hex::encode(Sha256::digest(&bytes))[..16]
    ));
    if !target.exists() {
        let staged = target.with_extension("tmp");
        fs::write(&staged, bytes)?;
        fs::rename(staged, &target)?;
    }
    let command = format!(r#""{}" --run "{}""#, target.display(), config.display());
    ensure!(
        command.encode_utf16().count() < 260,
        "Login command too long"
    );
    ensure!(
        background_command("reg.exe")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "RuntraceAgent",
                "/t",
                "REG_SZ",
                "/d",
                &command,
                "/f"
            ])
            .status()?
            .success(),
        "Cannot register login"
    );
    if first || !config.with_extension("status").exists() {
        background_command(target)
            .arg("--run")
            .arg(config)
            .spawn()?;
    }
    fs::write(root.join("installed.txt"), command)?;
    Ok(())
}
