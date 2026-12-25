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
mod capture;
#[path = "../../core/src/importer/decode.rs"]
mod decode;
mod device;
#[allow(dead_code)]
#[path = "../../core/src/integrations.rs"]
mod integrations;
#[allow(dead_code)]
#[path = "../../core/src/mcp_protocol.rs"]
mod mcp_protocol;
#[path = "../../core/src/native/mod.rs"]
mod native;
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
    /// Off leaves only T3 Code's history.
    #[serde(default = "yes")]
    native: bool,
    /// Another home folder to look for the CLIs' history in.
    history_home: Option<String>,
}
fn yes() -> bool {
    true
}
fn content_policy(pair: &Pair) -> &str {
    pair.policy.as_deref().unwrap_or("redacted_only")
}

/// What the hub says to a computer it accepts.
#[derive(serde::Deserialize)]
struct Hello {
    /// The hub can store history that did not come from T3 Code.
    #[serde(default)]
    native: bool,
    /// Usage up to here was already imported on the hub in another way.
    native_since: Option<String>,
    #[serde(default)]
    mcp: bool,
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into()
}

fn hello_http(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_resolve(Some(timeout.min(Duration::from_secs(5))))
        .timeout_connect(Some(timeout.min(Duration::from_secs(5))))
        .timeout_global(Some(timeout))
        .build()
        .into()
}

fn mcp_http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_resolve(Some(Duration::from_secs(5)))
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_send_request(Some(Duration::from_secs(5)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(35)))
        .build()
        .into()
}

fn hello(http: &ureq::Agent, pair: &Pair) -> Result<Hello> {
    let reply = http
        .get(format!("{}/sync/v1/push", pair.url.trim_end_matches('/')))
        .header("authorization", format!("Bearer {}", pair.token))
        .call();
    match reply {
        Ok(mut reply) => Ok(reply.body_mut().read_json()?),
        Err(ureq::Error::StatusCode(401)) => {
            anyhow::bail!("The hub does not accept this code. It may have been removed there.")
        }
        // A hub from before this question existed takes T3 history only.
        Err(ureq::Error::StatusCode(404 | 405)) => Ok(Hello {
            native: false,
            native_since: None,
            mcp: false,
        }),
        Err(error) => Err(error.into()),
    }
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
        let policy = content_policy(self);
        ensure!(
            matches!(policy, "metadata_only" | "redacted_only"),
            "Unsupported policy"
        );
        let path = match &self.sqlite_path {
            Some(p) => p.clone(),
            None => integrations::user_home()?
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
        let http = http();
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

    /// Whether T3 Code is used here. Once its history was sent, or when a path to it was set, a missing database is an
    /// error: without it, T3's sessions could be counted a second time from the CLIs' files.
    fn t3(&self, path: &str) -> Result<bool> {
        if Path::new(path).exists() || !self.pair.native || self.pair.sqlite_path.is_some() {
            return Ok(true);
        }
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM revisions WHERE kind='thread' AND source NOT LIKE 'native-%')",
            [],
            |r| r.get(0),
        )?)
    }

    fn scan(&self, c: &Config) -> Result<()> {
        self.drain()?;
        if !self.t3(&c.source.sqlite_path)? {
            return Ok(());
        }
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
    let mode = mode.to_string_lossy();
    match mode.as_ref() {
        #[cfg(windows)]
        "" => return device::double_click(),
        "connect" => {
            return device::connect(args.next().map(|c| c.to_string_lossy().into_owned()));
        }
        "status" => return device::status(),
        "disconnect" => return device::disconnect(),
        "mcp" => {
            let rest: Vec<String> = args.map(|arg| arg.to_string_lossy().into_owned()).collect();
            return device::mcp_command(&rest);
        }
        "--version" => {
            println!("runtrace-agent {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        "--once" | "--run" | "--repair" => {}
        _ => {
            print!("{}", device::HELP);
            return Ok(());
        }
    }
    let path = PathBuf::from(args.next().context("Expected pairing file")?).canonicalize()?;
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
    let pair = device::load(&path)?;
    let c = pair.settings()?;
    let cache = path.with_extension("cache.sqlite");
    if let Ok(source) = fs::canonicalize(&c.source.sqlite_path) {
        ensure!(
            cache.canonicalize().unwrap_or_else(|_| cache.clone()) != source,
            "Cache overlaps source"
        );
    }
    let sender = Sender::open(&cache, pair, &c)?;
    // The folder is private already; so is each file in it, including those an older version created.
    #[cfg(unix)]
    for file in [&cache, &path.with_extension("lock")] {
        fs::set_permissions(file, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    }
    if mode == "--repair" {
        sender.drain()?;
        sender.db.execute("DELETE FROM revisions", [])?;
    }
    let mut delay = 5;
    let mut last = None;
    let mut hub: Option<(std::time::Instant, Hello)> = None;
    loop {
        let started = std::time::Instant::now();
        let result = pass(&sender, &c, &mut last, &mut hub);
        let (state, detail) = match &result {
            Ok(found) => ("synced", found.clone()),
            // The queue is unaffected. The reason helps a person who runs `status`.
            Err(error) => ("retrying", privacy::redact(&format!("{error:#}")).0),
        };
        fs::write(
            path.with_extension("status"),
            format!(
                "{} {state}\n{}\n",
                chrono::Utc::now().to_rfc3339(),
                detail.replace(['\r', '\n'], " ")
            ),
        )?;
        if mode != "--run" {
            return result.map(|_| ());
        }
        if result.is_err() {
            std::thread::sleep(Duration::from_secs(delay));
            delay = (delay * 2).min(300);
            last = None;
            hub = None;
        } else {
            delay = 5;
            // A long history that changes all the time must not keep the computer busy.
            let rest = started.elapsed() * 10;
            std::thread::sleep(rest.clamp(Duration::from_secs(60), Duration::from_secs(300)));
        }
    }
}

type Stamp = Option<(std::time::SystemTime, u64)>;

/// Sends what is new since the last pass. Returns what was found, for the status file.
fn pass(
    sender: &Sender,
    c: &Config,
    last: &mut Option<(Stamp, Stamp, chrono::NaiveDate)>,
    hub: &mut Option<(std::time::Instant, Hello)>,
) -> Result<String> {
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
        sender.scan(c)?;
        *last = Some(current);
    }
    // A test run must never read the real history of whoever runs it.
    let fixtures = std::env::var("RUNTRACE_TEST_FIXTURES").as_deref() == Ok("1")
        && sender.pair.history_home.is_none();
    if !sender.pair.native || fixtures {
        return Ok(String::new());
    }
    // Asked again now and then, so a hub that was updated or changed its mind is noticed.
    if hub
        .as_ref()
        .is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(600))
    {
        *hub = Some((
            std::time::Instant::now(),
            hello(&sender.http, &sender.pair)?,
        ));
    }
    let hub = &hub.as_ref().expect("just asked").1;
    if !hub.native {
        return Ok(String::new());
    }
    let report = capture::scan(sender, src, hub.native_since.as_deref())?;
    Ok(serde_json::to_string(&report.harnesses)?)
}

fn main() {
    // A program without a console window still answers in the terminal it was typed into.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
    if let Err(error) = run() {
        eprintln!("{}", privacy::redact(&format!("{error:#}")).0);
        std::process::exit(1);
    }
}
