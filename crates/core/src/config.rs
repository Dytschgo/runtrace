use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Clone, Deserialize, Serialize)]
pub struct Config {
    pub server: Server,
    pub dashboard: Dashboard,
    pub storage: Storage,
    pub capture: Capture,
    pub source: Source,
    #[serde(default)]
    pub update: Update,
    #[serde(default)]
    pub quota: Quota,
    #[serde(default)]
    pub budget: crate::budget::Policy,
    #[serde(default)]
    pub sync: Sync,
}
/// Several computers in one dashboard. A computer that shares lets one other Runtrace (the hub) read its history over the
/// network with a token; the hub lists the computers it reads from as peers. See docs/remote-machines.md.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Sync {
    /// Let a hub read this computer's history.
    pub share: bool,
    /// Where the sharing listener accepts the hub. It serves only the sync routes, never the dashboard.
    pub listen: String,
    /// The token a hub must send. `runtrace sync share` creates it.
    pub token: String,
    pub peers: Vec<Peer>,
    pub agents: Vec<Agent>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub token: String,
    /// Lets this computer's own agents query the hub over MCP, not only send to it.
    #[serde(default)]
    pub mcp: bool,
}
impl Default for Sync {
    fn default() -> Self {
        Self {
            share: false,
            listen: "0.0.0.0:4311".into(),
            token: String::new(),
            peers: vec![],
            agents: vec![],
        }
    }
}
/// A computer this hub reads from. Its name becomes the machine in the dashboard.
#[derive(Clone, Deserialize, Serialize)]
pub struct Peer {
    pub name: String,
    pub url: String,
    pub token: String,
}
/// A machine name: lowercase letters, digits and dashes, so it reads well in the dashboard and URLs.
pub fn valid_peer_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
}
/// Quota collection. With `checks` on, Runtrace asks harnesses T3 does not check (Antigravity, Muse) for their limits
/// itself, every few minutes, by running their own programs.
#[derive(Clone, Deserialize, Serialize)]
pub struct Quota {
    #[serde(default = "default_true")]
    pub checks: bool,
    /// Native Windows warnings when the forecast supports a limit crossing before reset.
    #[serde(default = "default_true")]
    pub notifications: bool,
    /// Optional notice at an observed percentage used, before the forecast warning.
    pub early_notice_used_pct: Option<u8>,
    #[serde(default)]
    pub muted_providers: Vec<String>,
}
impl Default for Quota {
    fn default() -> Self {
        Self {
            checks: true,
            notifications: true,
            early_notice_used_pct: None,
            muted_providers: vec![],
        }
    }
}
/// Where new versions come from. Checking only reads the latest release; installing always needs a person to ask for it.
#[derive(Clone, Deserialize, Serialize)]
pub struct Update {
    #[serde(default = "default_true")]
    pub check: bool,
    #[serde(default = "default_repo")]
    pub repo: String,
    #[serde(default = "default_api")]
    pub api_base: String,
    /// How long to wait for the installed program to become ready.
    #[serde(default = "default_health_startup_seconds")]
    pub health_startup_seconds: u64,
    /// How long the same process must keep reporting ready after startup.
    #[serde(default = "default_health_grace_seconds")]
    pub health_grace_seconds: u64,
}
impl Default for Update {
    fn default() -> Self {
        Self {
            check: true,
            repo: default_repo(),
            api_base: default_api(),
            health_startup_seconds: default_health_startup_seconds(),
            health_grace_seconds: default_health_grace_seconds(),
        }
    }
}
fn default_health_startup_seconds() -> u64 {
    60
}
fn default_health_grace_seconds() -> u64 {
    30
}
fn default_repo() -> String {
    "Dytschgo/runtrace".into()
}
fn default_api() -> String {
    "https://api.github.com".into()
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Server {
    pub host: String,
    pub port: u16,
    /// Quiet minutes before the service releases query memory. Zero keeps it active.
    #[serde(default = "default_idle_release_minutes")]
    pub idle_release_minutes: u32,
    /// Additional exact HTTP authorities, including a non-default port. Binding stays loopback-only.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

fn default_idle_release_minutes() -> u32 {
    5
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Dashboard {
    /// Unused by the service; the dashboard keeps its own time zone setting, defaulting to the browser's.
    #[serde(default)]
    pub timezone: String,
    #[serde(default = "default_assets")]
    pub assets_path: String,
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Storage {
    pub duckdb_path: String,
    pub archive_path: String,
    pub hot_retention_days: i64,
    pub content_retention_days: i64,
    pub zstd_level: i32,
    #[serde(default = "default_memory")]
    pub memory_limit_mb: u32,
    #[serde(default)]
    pub purge_ledger_path: Option<String>,
}

impl Storage {
    pub fn install_dir(&self) -> PathBuf {
        let data = std::path::Path::new(&self.duckdb_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        data.parent().unwrap_or(data).to_path_buf()
    }
}
fn default_memory() -> u32 {
    512
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Capture {
    pub default_policy: String,
    pub store_stream_chunks: bool,
}
#[derive(Clone, Deserialize, Serialize)]
pub struct Source {
    pub instance_id: String,
    pub display_name: String,
    pub sqlite_path: String,
    pub poll_seconds: u64,
    #[serde(default = "default_idle_poll_seconds")]
    pub idle_poll_seconds: u32,
    #[serde(default = "default_true")]
    pub collect_on_serve: bool,
    #[serde(default)]
    pub background: BackgroundSync,
    #[serde(default)]
    pub justrunit_sqlite_path: Option<String>,
    /// Also read the history each coding CLI keeps itself, for sessions T3 Code did not start.
    #[serde(default = "default_true")]
    pub native: bool,
}

fn default_idle_poll_seconds() -> u32 {
    900
}

/// Windows resource checks for scheduled thread collection.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BackgroundSync {
    pub enabled: bool,
    pub idle_seconds: u32,
    pub max_cpu_percent: u8,
    /// An explicit floor in MiB. Otherwise use 15% of installed RAM, with a 2 GiB minimum.
    pub min_available_memory_mb: Option<u32>,
}

impl Default for BackgroundSync {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_seconds: 60,
            max_cpu_percent: 35,
            min_available_memory_mb: None,
        }
    }
}
/// Empty means the dashboard built into the program. A folder is used only by a build without one, such as a development build.
fn default_assets() -> String {
    "dashboard/dist".into()
}

/// A setting from the environment under its Runtrace name, or under the older T3UI name an existing install may still set.
pub fn env(name: &str) -> Option<String> {
    std::env::var(format!("RUNTRACE_{name}"))
        .or_else(|_| std::env::var(format!("T3UI_{name}")))
        .ok()
        .filter(|v| !v.is_empty())
}

/// Fixture overrides require a separate opt-in as well as the override itself.
pub fn fixture_env(name: &str) -> Option<String> {
    env(name).filter(|_| std::env::var("RUNTRACE_TEST_FIXTURES").as_deref() == Ok("1"))
}

/// This person's Runtrace folder: RUNTRACE_HOME, else the system's per-user app data folder.
pub fn home_dir() -> Result<PathBuf> {
    if let Some(h) = env("HOME") {
        return Ok(PathBuf::from(h));
    }
    let base = dirs::data_local_dir()
        .ok_or_else(|| anyhow::anyhow!("No per-user data folder found; set RUNTRACE_HOME"))?;
    Ok(base.join(if cfg!(target_os = "linux") {
        "runtrace"
    } else {
        "Runtrace"
    }))
}

/// The settings file in use: RUNTRACE_CONFIG, else a source checkout's config/default.toml, else the one in this person's
/// Runtrace folder, which is written with sensible defaults the first time.
pub fn config_path() -> Result<PathBuf> {
    if let Some(p) = env("CONFIG") {
        return Ok(PathBuf::from(p));
    }
    let checkout = PathBuf::from("config/default.toml");
    if checkout.exists() {
        return Ok(checkout);
    }
    let home = home_dir()?;
    let path = home.join("config.toml");
    if !path.exists() {
        std::fs::create_dir_all(home.join("data"))?;
        std::fs::write(&path, default_config(&home))?;
    }
    Ok(path)
}

/// The settings a new install starts with. Paths are absolute inside the Runtrace folder, so it can be started from anywhere.
pub fn default_config(home: &std::path::Path) -> String {
    let h = home.to_string_lossy().replace('\\', "/");
    format!(
        r#"# Runtrace settings. After a change, run `runtrace stop` and `runtrace start`.
[server]
# Only this computer can reach the dashboard.
host = "127.0.0.1"
port = 4310
idle_release_minutes = 5
allowed_hosts = []

[dashboard]
assets_path = ""

[storage]
duckdb_path = "{h}/data/runtrace.duckdb"
archive_path = "{h}/data/archive"
hot_retention_days = 30
content_retention_days = 90
zstd_level = 8
memory_limit_mb = 2048

[capture]
# redacted_only keeps conversation text with secrets removed. metadata_only keeps no text at all.
default_policy = "redacted_only"
store_stream_chunks = false

[source]
instance_id = "local"
display_name = "This computer"
# Read the history that Claude Code, Codex and other coding CLIs keep in your home folder.
native = true
# T3 Code's history. Empty finds it in your home folder if you use T3 Code; "none" never looks for it.
sqlite_path = ""
poll_seconds = 60
idle_poll_seconds = 900
collect_on_serve = true

[source.background]
# Windows scheduled collection waits for inactivity and capacity.
enabled = true
idle_seconds = 60
max_cpu_percent = 35
# By default, wait for 15% of RAM to be available, with a floor of 2 GiB.
# min_available_memory_mb = 2048

[update]
# Look for a new version about once a day. Nothing installs until you choose to update.
check = true
repo = "Dytschgo/runtrace"
"#
    )
}
/// The longest retention a setting may ask for. Longer spans pass the calendar's end in date arithmetic.
pub const MAX_RETENTION_DAYS: i64 = 36_500;
fn default_true() -> bool {
    true
}
impl Config {
    pub fn storage_identity(&self) -> Result<String> {
        let path = std::fs::canonicalize(&self.storage.duckdb_path)?;
        Ok(crate::privacy::hash(&path.to_string_lossy()))
    }
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path()?)
    }
    pub fn load_from(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Cannot read settings at {}: {e}", path.display()))?;
        Self::from_toml(&text, path)
    }
    /// Settings from the text of a settings file, checked as `load_from` checks them. `path` names the file in messages.
    pub fn from_toml(text: &str, path: &std::path::Path) -> Result<Self> {
        let mut c: Self = toml::from_str(text)
            .map_err(|e| anyhow::anyhow!("Settings at {} are not valid: {e}", path.display()))?;
        c.budget.validate()?;
        ensure!(
            c.quota
                .early_notice_used_pct
                .is_none_or(|pct| (1..100).contains(&pct)),
            "quota.early_notice_used_pct must be between 1 and 99"
        );
        ensure!(
            c.quota
                .muted_providers
                .iter()
                .all(|provider| crate::quota_alerts::valid_provider(provider)),
            "quota.muted_providers must contain provider identifiers"
        );
        // A temporary restore database must still obey this installation's purges.
        if c.storage.purge_ledger_path.is_none() {
            c.storage.purge_ledger_path = std::path::Path::new(&c.storage.duckdb_path)
                .parent()
                .map(|p| p.join("purges.jsonl").to_string_lossy().into());
        }
        if let Some(p) = env("DB") {
            c.storage.duckdb_path = p;
        }
        if let Some(p) = env("SOURCE") {
            c.source.sqlite_path = p;
        }
        if env("NO_UPDATE_CHECK").is_some() {
            c.update.check = false;
        }
        if c.source.sqlite_path.is_empty() {
            let home = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("No home folder found; set source.sqlite_path"))?;
            c.source.sqlite_path = home
                .join(".t3/userdata/statev2.sqlite")
                .to_string_lossy()
                .into();
        }
        ensure!(
            c.server.host.parse::<std::net::IpAddr>()?.is_loopback(),
            "This version only supports loopback binding; remote API authentication is not implemented"
        );
        ensure!(
            [
                "redacted_only",
                "full_encrypted",
                "metadata_only",
                "disabled"
            ]
            .contains(&c.capture.default_policy.as_str()),
            "Invalid capture policy"
        );
        ensure!(
            c.source.poll_seconds >= 5,
            "poll_seconds must be at least 5"
        );
        ensure!(
            c.source.idle_poll_seconds >= 5,
            "idle_poll_seconds must be at least 5"
        );
        ensure!(
            (1..=100).contains(&c.source.background.max_cpu_percent),
            "source.background.max_cpu_percent must be between 1 and 100"
        );
        ensure!(
            c.source.background.idle_seconds <= 3600,
            "source.background.idle_seconds must be at most 3600"
        );
        ensure!(
            c.storage.content_retention_days >= 0 && c.storage.hot_retention_days > 0,
            "Retention days must be nonnegative (hot > 0)"
        );
        ensure!(
            c.storage.content_retention_days <= MAX_RETENTION_DAYS
                && c.storage.hot_retention_days <= MAX_RETENTION_DAYS,
            "Retention days must be at most {MAX_RETENTION_DAYS} (100 years)"
        );
        ensure!(
            (64..=8192).contains(&c.storage.memory_limit_mb),
            "storage.memory_limit_mb must be between 64 and 8192"
        );
        if c.sync.share {
            ensure!(
                c.sync.token.len() >= 32,
                "sync.token must be at least 32 characters; run `runtrace sync share` to create one"
            );
            c.sync.listen.parse::<std::net::SocketAddr>().map_err(|_| {
                anyhow::anyhow!("sync.listen must be an address and port, such as 0.0.0.0:4311")
            })?;
        }
        let mut names = std::collections::HashSet::new();
        for peer in &c.sync.peers {
            ensure!(
                valid_peer_name(&peer.name),
                "Peer name {:?} must be 1-32 lowercase letters, digits or dashes",
                peer.name
            );
            ensure!(
                peer.name != c.source.instance_id,
                "Peer name {:?} is this computer's own name (source.instance_id)",
                peer.name
            );
            ensure!(
                names.insert(&peer.name),
                "Peer name {:?} is used twice",
                peer.name
            );
            ensure!(
                peer.url.starts_with("http://") || peer.url.starts_with("https://"),
                "Peer {:?} needs a URL starting with http:// or https://",
                peer.name
            );
        }
        let mut tokens = std::collections::HashSet::new();
        for agent in &c.sync.agents {
            ensure!(
                valid_peer_name(&agent.name)
                    && agent.name != c.source.instance_id
                    && names.insert(&agent.name),
                "Each push agent needs its own machine name, distinct from hub and pull peers"
            );
            ensure!(
                agent.token.len() == 64
                    && agent.token.bytes().all(|b| b.is_ascii_hexdigit())
                    && tokens.insert(&agent.token)
                    && agent.token != c.sync.token
                    && !c.sync.peers.iter().any(|peer| peer.token == agent.token),
                "Each push agent needs a unique 32-byte hex token"
            );
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn idle_release_minutes_defaults_and_accepts_zero() {
        let template = super::default_config(std::path::Path::new("neutral"));
        let parse = |value: &str| {
            toml::from_str::<Config>(&template.replace("idle_release_minutes = 5\n", value))
                .unwrap()
                .server
                .idle_release_minutes
        };
        assert_eq!(parse(""), 5);
        assert_eq!(parse("idle_release_minutes = 0\n"), 0);
        assert_eq!(parse("idle_release_minutes = 17\n"), 17);
    }

    #[test]
    fn idle_poll_seconds_defaults_and_accepts_an_override() {
        let template = super::default_config(std::path::Path::new("neutral"));
        let parse = |value: &str| {
            toml::from_str::<Config>(&template.replace("idle_poll_seconds = 900\n", value))
                .unwrap()
                .source
                .idle_poll_seconds
        };
        assert_eq!(parse(""), 900);
        assert_eq!(parse("idle_poll_seconds = 450\n"), 450);
    }
}
