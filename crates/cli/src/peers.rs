//! Several computers in one dashboard: the sharing listener a peer opens, the pulls a hub makes, and the
//! `runtrace sync` commands that set both up. The record format and cursor rules live in t3ui_core::sync.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use t3ui_core::{
    config::{Agent, Config, Peer},
    storage::Store,
    sync,
};

use crate::{
    hosts::HostPolicy,
    memory::{Memory, RequestUse},
};

// ---- The sharing side ----

struct Sharing {
    memory: Arc<Memory>,
    store_admission: Mutex<()>,
    token: String,
    instance: String,
    machine: String,
    display_name: String,
}

/// Serves this computer's own history to a hub, on its own listener, behind the token. Nothing else is reachable here.
pub async fn share(c: &Config, memory: Arc<Memory>) -> Result<()> {
    use axum::{Router, routing::get};
    let machine = {
        let _use = memory.request().await?;
        sync::machine_id(&memory.connect()?)?
    };
    let state = Arc::new(Sharing {
        memory,
        store_admission: Mutex::new(()),
        token: c.sync.token.clone(),
        instance: c.source.instance_id.clone(),
        machine,
        display_name: c.source.display_name.clone(),
    });
    let listener = tokio::net::TcpListener::bind(&c.sync.listen)
        .await
        .with_context(|| format!("Could not open the sharing listener on {}", c.sync.listen))?;
    let auth_state = state.clone();
    let app = Router::new()
        .route("/sync/v1/hello", get(hello))
        .route("/sync/v1/records", get(records))
        .route("/sync/v1/summary", get(summary))
        .with_state(state)
        .layer(axum::middleware::from_fn(
            move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                let state = auth_state.clone();
                async move {
                    use axum::response::IntoResponse;
                    let given = request
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or_default();
                    if !sync::same_token(given, &state.token) {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"error":{"code":"unauthorized"}})),
                        )
                            .into_response();
                    }
                    let usage = match state.memory.request().await {
                        Ok(usage) => usage,
                        Err(_) => {
                            return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                    };
                    request.extensions_mut().insert(usage.clone());
                    next.run(request).await
                }
            },
        ));
    tracing::info!(operation = "sync_share", listen = %c.sync.listen);
    axum::serve(listener, app).await?;
    Ok(())
}

type Reply = (axum::http::StatusCode, axum::Json<Value>);

fn reply(result: Result<Value>) -> Reply {
    match result {
        Ok(v) => (axum::http::StatusCode::OK, axum::Json(v)),
        Err(e) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":{"code":"sync_failed","message":e.to_string()}})),
        ),
    }
}

async fn on_store(
    state: Arc<Sharing>,
    usage: RequestUse,
    f: impl FnOnce(&Store, &Sharing) -> Result<Value> + Send + 'static,
) -> Reply {
    reply(
        tokio::task::spawn_blocking(move || {
            let _usage = usage;
            let _serial = state.store_admission.lock().unwrap();
            let store = state.memory.connect()?;
            f(&store, &state)
        })
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!(e))),
    )
}

async fn hello(axum::extract::State(state): axum::extract::State<Arc<Sharing>>) -> Reply {
    reply(Ok(json!({
        "protocol": sync::PROTOCOL,
        "machine_id": state.machine,
        "instance_id": state.instance,
        "display_name": state.display_name,
        "version": crate::update::VERSION,
    })))
}

#[derive(serde::Deserialize)]
struct PageQuery {
    #[serde(default)]
    after: String,
    limit: Option<usize>,
}

async fn records(
    axum::extract::State(state): axum::extract::State<Arc<Sharing>>,
    axum::Extension(usage): axum::Extension<RequestUse>,
    axum::extract::Query(q): axum::extract::Query<PageQuery>,
) -> Reply {
    on_store(state, usage, move |s, st| {
        let after = sync::Cursor::parse(&q.after)?;
        sync::export_page(s, &st.instance, &after, q.limit.unwrap_or(sync::MAX_PAGE))
    })
    .await
}

async fn summary(
    axum::extract::State(state): axum::extract::State<Arc<Sharing>>,
    axum::Extension(usage): axum::Extension<RequestUse>,
) -> Reply {
    on_store(state, usage, |s, st| sync::summary(s, &st.instance)).await
}

// ---- The hub side ----

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn get(agent: &ureq::Agent, peer: &Peer, path: &str, query: &[(&str, &str)]) -> Result<Value> {
    let url = format!("{}{path}", peer.url.trim_end_matches('/'));
    let mut request = agent
        .get(&url)
        .header("Authorization", &format!("Bearer {}", peer.token));
    for (k, v) in query {
        request = request.query(*k, *v);
    }
    let mut response = request
        .call()
        .with_context(|| format!("Could not reach {} at {}", peer.name, peer.url))?;
    let status = response.status().as_u16();
    if status == 401 {
        bail!(
            "{} refused the token; run `runtrace sync share` there and add it again",
            peer.name
        );
    }
    let body: Value = response
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_json()
        .with_context(|| format!("{} did not answer like a Runtrace peer", peer.name))?;
    ensure!(
        status == 200,
        "{} answered {status}: {}",
        peer.name,
        body["error"]["message"]
    );
    Ok(body)
}

/// Checks the address answers as a Runtrace peer with this token, speaking our protocol.
pub fn hello_peer(peer: &Peer) -> Result<Value> {
    let hello = get(&agent(), peer, "/sync/v1/hello", &[])?;
    ensure!(
        hello["protocol"].as_u64() == Some(sync::PROTOCOL),
        "{} speaks sync protocol {}, this Runtrace speaks {}; update the older one",
        peer.name,
        hello["protocol"],
        sync::PROTOCOL
    );
    ensure!(
        hello["machine_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "Missing peer identity"
    );
    Ok(hello)
}

/// Reconcile a moving peer with one incremental retry before a full repair.
fn pull(
    peer: &Peer,
    s: &Store,
    admission: &Mutex<()>,
    progress: &dyn Fn(usize, usize),
) -> Result<Value> {
    let started = std::time::Instant::now();
    let agent = agent();
    let hello = hello_peer(peer)?;
    let machine = hello["machine_id"].as_str().unwrap_or_default();
    let instance = hello["instance_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("Missing peer instance")?;
    let key = format!("sync_machine:{}", peer.name);
    match s.setting(&key) {
        Some(known) if known != machine => bail!(
            "{} now answers as a different computer than before; remove it and add it again under another name",
            peer.name
        ),
        Some(_) => {}
        None => s.set(&key, machine)?,
    }
    let (mut pages, mut changed, mut full) = (0usize, 0usize, false);
    let mut previous_counts: Option<Value> = None;
    loop {
        let stored = s.setting(&sync::cursor_key(&peer.name)).unwrap_or_default();
        let mut cursor = sync::Cursor::parse(&stored)?.rewound();
        loop {
            let after = cursor.to_text();
            let limit = sync::MAX_PAGE.to_string();
            let page = get(
                &agent,
                peer,
                "/sync/v1/records",
                &[("after", after.as_str()), ("limit", limit.as_str())],
            )?;
            let (next, done) = sync::page_cursor(&page, &cursor, instance)?;
            // Local collection and peer imports update the same derived tables.
            // Serialize publication only, never the network round trip.
            {
                let _permit = admission.lock().unwrap_or_else(|err| err.into_inner());
                changed += sync::import_page(s, &peer.name, &page)?;
            }
            pages += 1;
            progress(pages, changed);
            cursor = next;
            if done {
                break;
            }
        }
        let summary = get(&agent, peer, "/sync/v1/summary", &[])?;
        let theirs = sync::peer_counts(&summary)?;
        let held = sync::held(s, &peer.name)?;
        let missing = sync::missing(theirs, &held);
        let extra = sync::missing(&held, theirs);
        // The peer can commit between the terminal page and its summary.
        // Retry from the durable cursor. Only rewind the entire store if
        // the deficit persists against a stable target. If the peer is
        // still moving, report incomplete and resume on the next poll.
        let moving = previous_counts
            .as_ref()
            .is_some_and(|counts| counts != theirs);
        if missing.is_empty() || full || moving {
            return Ok(json!({
                "state": if missing.is_empty() && extra.is_empty() { "synced" } else { "incomplete" },
                "missing_kinds": missing,
                "extra_kinds": extra,
                "changed": changed,
                "pages": pages,
                "full_pass": full,
                "records": held.as_object().map(|o| o.values().filter_map(Value::as_i64).sum::<i64>()).unwrap_or(0),
                "peer_version": hello["version"],
                "duration_ms": started.elapsed().as_millis() as u64,
                "at": t3ui_core::storage::now(),
            }));
        }
        if previous_counts.is_none() {
            previous_counts = Some(theirs.clone());
            continue;
        }
        tracing::warn!(operation = "sync_pull", peer = %peer.name, missing = ?missing, "Counts still differ after catch-up; reading everything again");
        s.set(&sync::cursor_key(&peer.name), "")?;
        full = true;
    }
}

pub type Status = Arc<Mutex<Value>>;

/// Pulls every peer on the collector's schedule. A peer that cannot be reached waits longer, up to an hour, on its own.
pub fn spawn_pulls(c: &Config, memory: Arc<Memory>, admission: Arc<Mutex<()>>) -> Status {
    let status: Status = Arc::new(Mutex::new(json!({})));
    if c.sync.peers.is_empty() {
        return status;
    }
    let peers = c.sync.peers.clone();
    let poll = c.source.poll_seconds;
    let shared = status.clone();
    std::thread::spawn(move || {
        let mut wait: std::collections::HashMap<String, (u64, std::time::Instant)> = peers
            .iter()
            .map(|p| (p.name.clone(), (0, std::time::Instant::now())))
            .collect();
        loop {
            for peer in &peers {
                let (delay, due) = wait[&peer.name];
                if std::time::Instant::now() < due {
                    continue;
                }
                let last_success = {
                    let mut st = shared.lock().unwrap();
                    let last = st[&peer.name]["last_synced_at"].clone();
                    st[&peer.name] = json!({"state":"pulling","pages":0,"changed":0,"last_synced_at":last,"url":peer.url});
                    last
                };
                let report_progress = |pages: usize, changed: usize| {
                    let mut st = shared.lock().unwrap();
                    st[&peer.name]["pages"] = json!(pages);
                    st[&peer.name]["changed"] = json!(changed);
                };
                let result =
                    memory.sync_peer(|writer| pull(peer, writer, &admission, &report_progress));
                let (entry, next) = match result {
                    Ok(report) => (report, poll),
                    Err(error) => {
                        let next = (delay.max(poll) * 2).min(3600);
                        tracing::warn!(operation = "sync_pull", peer = %peer.name, error = %error);
                        (
                            json!({"state":"unreachable","error":error.to_string(),"retry_seconds":next}),
                            next,
                        )
                    }
                };
                let mut entry = entry;
                entry["last_synced_at"] = if entry["state"] == "synced" {
                    entry["at"].clone()
                } else {
                    last_success
                };
                entry["url"] = json!(peer.url);
                shared.lock().unwrap()[&peer.name] = entry;
                wait.insert(
                    peer.name.clone(),
                    (next, std::time::Instant::now() + Duration::from_secs(next)),
                );
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    status
}

// ---- `runtrace sync` ----

pub(crate) fn edit(
    config_path: &Path,
    f: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>,
) -> Result<Config> {
    let text = std::fs::read_to_string(config_path)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .context("The settings file is not valid TOML")?;
    f(&mut doc)?;
    let new = doc.to_string();
    let backup = config_path.with_extension("toml.before-sync");
    // A copy keeps the file's permissions: it holds the tokens of other computers.
    std::fs::copy(config_path, &backup)?;
    std::fs::write(config_path, &new)?;
    match Config::load_from(config_path) {
        Ok(c) => {
            let _ = std::fs::remove_file(&backup);
            Ok(c)
        }
        Err(e) => {
            std::fs::write(config_path, &text)?;
            let _ = std::fs::remove_file(&backup);
            Err(e.context("The change was undone"))
        }
    }
}

pub(crate) fn sync_table(doc: &mut toml_edit::DocumentMut) -> &mut toml_edit::Table {
    if !doc.contains_key("sync") {
        let mut t = toml_edit::Table::new();
        t.decor_mut()
            .set_prefix("\n# Several computers in one dashboard. See `runtrace sync --help`.\n");
        doc.insert("sync", toml_edit::Item::Table(t));
    }
    doc["sync"].as_table_mut().expect("[sync] is a table")
}

/// Restarts a running service so it picks up the new settings.
fn apply(old: &Config, new: &Config, config_path: &Path) -> Result<()> {
    if crate::control::running(old).is_some() {
        crate::control::stop(old)?;
        crate::control::start(new, config_path, false)?;
    }
    Ok(())
}

fn this_computer() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            t3ui_core::background_command("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this-computer".into())
        .to_ascii_lowercase()
}

pub fn share_command(c: &Config, config_path: &Path, listen: Option<String>) -> Result<()> {
    let new = edit(config_path, |doc| {
        let t = sync_table(doc);
        t["share"] = toml_edit::value(true);
        if let Some(l) = &listen {
            t["listen"] = toml_edit::value(l.as_str());
        } else if !t.contains_key("listen") {
            t["listen"] = toml_edit::value(c.sync.listen.as_str());
        }
        if t.get("token")
            .and_then(|v| v.as_str())
            .is_none_or(|v| v.len() < 32)
        {
            t["token"] = toml_edit::value(sync::new_token());
        }
        Ok(())
    })?;
    apply(c, &new, config_path)?;
    let listen: std::net::SocketAddr = new.sync.listen.parse()?;
    let port = listen.port();
    // Bound to one address, that address is how the hub reaches it; bound to all, the computer's name usually is.
    let name = if listen.ip().is_unspecified() {
        this_computer()
    } else if listen.is_ipv6() {
        format!("[{}]", listen.ip())
    } else {
        listen.ip().to_string()
    };
    let suggested: String = this_computer()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .take(32)
        .collect();
    println!(
        "This computer now shares its Runtrace history on {}.",
        new.sync.listen
    );
    println!();
    println!("On the computer whose dashboard should show it (the hub), run:");
    println!();
    println!(
        "  runtrace sync add {suggested} http://{name}:{port} {}",
        new.sync.token
    );
    println!();
    println!(
        "Use this computer's Tailscale name or LAN address if the hub cannot find it by {name}."
    );
    println!(
        "Anyone with the token can read this history, so share it only with your own computers."
    );
    if cfg!(windows) {
        println!("If Windows asks whether Runtrace may use the network, allow private networks.");
    }
    Ok(())
}

pub fn unshare_command(c: &Config, config_path: &Path) -> Result<()> {
    let new = edit(config_path, |doc| {
        sync_table(doc)["share"] = toml_edit::value(false);
        Ok(())
    })?;
    apply(c, &new, config_path)?;
    println!(
        "This computer no longer shares its history. The token is kept; `runtrace sync share` reuses it."
    );
    Ok(())
}

pub fn add_command(
    c: &Config,
    config_path: &Path,
    name: &str,
    url: &str,
    token: &str,
) -> Result<()> {
    ensure!(
        t3ui_core::config::valid_peer_name(name),
        "Use a name of 1-32 lowercase letters, digits or dashes, such as laptop"
    );
    ensure!(
        !c.sync.peers.iter().any(|p| p.name == name),
        "A computer named {name} is already added; remove it first"
    );
    let peer = Peer {
        name: name.into(),
        url: url.trim_end_matches('/').into(),
        token: token.into(),
    };
    let hello = hello_peer(&peer)?;
    let new = edit(config_path, |doc| {
        let t = sync_table(doc);
        if !t.contains_key("peers") {
            t["peers"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
        }
        let peers = t["peers"]
            .as_array_of_tables_mut()
            .context("sync.peers must be a list of [[sync.peers]] tables")?;
        let mut entry = toml_edit::Table::new();
        entry["name"] = toml_edit::value(&peer.name);
        entry["url"] = toml_edit::value(&peer.url);
        entry["token"] = toml_edit::value(&peer.token);
        peers.push(entry);
        Ok(())
    })?;
    apply(c, &new, config_path)?;
    println!(
        "Added {name} (Runtrace {}). Its history appears in the dashboard as the machine \"{name}\" after the first pull,",
        hello["version"].as_str().unwrap_or("?")
    );
    println!(
        "which reads its whole history and can take a few minutes. `runtrace sync status` shows progress."
    );
    if crate::control::running(&new).is_none() {
        println!("Runtrace is not running here; `runtrace start` begins pulling.");
    }
    Ok(())
}

pub fn remove_command(c: &Config, config_path: &Path, name: &str) -> Result<()> {
    ensure!(
        c.sync.peers.iter().any(|p| p.name == name),
        "No computer named {name} is added"
    );
    let new = edit(config_path, |doc| {
        if let Some(peers) = sync_table(doc)
            .get_mut("peers")
            .and_then(|p| p.as_array_of_tables_mut())
        {
            peers.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        }
        Ok(())
    })?;
    apply(c, &new, config_path)?;
    println!(
        "Stopped pulling from {name}. Its history stays in the dashboard; `runtrace purge` can remove it."
    );
    Ok(())
}

pub fn status_command(c: &Config) -> Result<()> {
    if c.sync.share {
        println!("Sharing this computer's history on {}.", c.sync.listen);
    } else {
        println!("Not sharing this computer's history (`runtrace sync share` to start).");
    }
    if c.sync.peers.is_empty() {
        println!("Not pulling from other computers (`runtrace sync add` to add one).");
        return Ok(());
    }
    let health = crate::control::health(c);
    let live = health.as_ref().map(|h| h["sync"]["peers"].clone());
    for peer in &c.sync.peers {
        let state = live
            .as_ref()
            .map(|l| l[&peer.name].clone())
            .unwrap_or(Value::Null);
        let line = match state["state"].as_str() {
            Some("synced") => format!(
                "synced, {} records, last pull {}",
                state["records"],
                state["last_synced_at"].as_str().unwrap_or("?")
            ),
            Some("incomplete") => format!(
                "incomplete: fewer records here for {}, more here for {}",
                state["missing_kinds"], state["extra_kinds"]
            ),
            Some("pulling") => format!(
                "pulling: {} records written so far ({} pages)",
                state["changed"], state["pages"]
            ),
            Some("unreachable") => format!(
                "unreachable ({}), retrying in {} s",
                state["error"].as_str().unwrap_or("?"),
                state["retry_seconds"]
            ),
            _ if health.is_none() => "Runtrace is not running here".into(),
            _ => "first pull in progress".into(),
        };
        println!("{} ({}): {line}", peer.name, peer.url);
    }
    Ok(())
}

/// The computers that may push here, reread when the settings file changes, so adding one needs no restart.
pub(crate) struct Agents {
    /// The port in use, whatever the file says since.
    port: u16,
    config_path: std::path::PathBuf,
    list: Mutex<(FileStamp, Vec<Agent>, Arc<HostPolicy>)>,
    seen: Mutex<std::collections::BTreeMap<String, String>>,
    since: Mutex<std::collections::HashMap<String, Option<String>>>,
}

type FileStamp = Option<(std::time::SystemTime, u64)>;

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

impl Agents {
    pub(crate) fn new(c: &Config, config_path: &Path) -> Result<Arc<Self>> {
        let hosts = Arc::new(HostPolicy::new(&c.server)?);
        Ok(Arc::new(Self {
            port: c.server.port,
            config_path: config_path.into(),
            // Read again at the first request: the file may have changed since the settings were loaded.
            list: Mutex::new((None, c.sync.agents.clone(), hosts)),
            seen: Mutex::default(),
            since: Mutex::default(),
        }))
    }

    /// The addresses this service answers to, which adding the first computer can extend.
    pub(crate) fn hosts(&self) -> Arc<HostPolicy> {
        self.reread().2.clone()
    }

    fn current(&self) -> Vec<Agent> {
        self.reread().1.clone()
    }

    fn reread(&self) -> std::sync::MutexGuard<'_, (FileStamp, Vec<Agent>, Arc<HostPolicy>)> {
        let mut list = self.list.lock().unwrap();
        let stamp = file_stamp(&self.config_path);
        if stamp.is_some() && stamp != list.0 {
            // A file that is being edited, or is wrong, changes nothing until it is right again.
            if let Ok(c) = Config::load_from(&self.config_path)
                && let Ok(hosts) = HostPolicy::new(&t3ui_core::config::Server {
                    port: self.port,
                    ..c.server
                })
            {
                *list = (stamp, c.sync.agents, Arc::new(hosts));
            }
        }
        list
    }

    fn admit(&self, headers: &axum::http::HeaderMap) -> Option<Agent> {
        let token = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))?;
        let agent = self
            .current()
            .into_iter()
            .find(|a| sync::same_token(token, &a.token))?;
        self.seen
            .lock()
            .unwrap()
            .insert(agent.name.clone(), t3ui_core::storage::now());
        Some(agent)
    }

    /// Every connected computer and when it last spoke to this hub since the service started.
    pub(crate) fn health(&self) -> Value {
        let agents = self.current();
        let seen = self.seen.lock().unwrap();
        agents
            .iter()
            .map(|a| {
                (
                    a.name.clone(),
                    json!({"last_contact_at": seen.get(&a.name), "mcp": a.mcp}),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    fn native_since(&self, memory: &Memory, name: &str) -> Result<Option<String>> {
        if let Some(known) = self.since.lock().unwrap().get(name) {
            return Ok(known.clone());
        }
        let since = memory.sync_peer(|s| t3ui_core::native_import::since(s, name))?;
        self.since
            .lock()
            .unwrap()
            .insert(name.into(), since.clone());
        Ok(since)
    }
}

/// What a computer asks before it sends anything: whether it is accepted, and what this hub can take.
pub(crate) fn hello_route(agents: Arc<Agents>, memory: Arc<Memory>) -> axum::routing::MethodRouter {
    use axum::{Json, extract::Request, http::StatusCode as Code};
    axum::routing::get(move |request: Request| {
        let (agents, memory) = (agents.clone(), memory.clone());
        async move {
            let agent = agents.admit(request.headers()).ok_or(Code::UNAUTHORIZED)?;
            let name = agent.name.clone();
            let since = tokio::task::spawn_blocking(move || agents.native_since(&memory, &name))
                .await
                .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
                .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
            Ok::<_, Code>(Json(json!({
                "protocol": 1,
                "machine": agent.name,
                "native": true,
                "native_since": since,
                "mcp": agent.mcp,
            })))
        }
    })
}

/// MCP for a connected computer that `runtrace device allow-mcp` named. It answers as `runtrace mcp` does here.
pub(crate) fn mcp_route(c: &Config, agents: Arc<Agents>) -> axum::routing::MethodRouter {
    use axum::{Json, extract::Request, http::StatusCode as Code};
    let base = format!("http://127.0.0.1:{}/api/v1", c.server.port);
    let client = ureq::Agent::new_with_defaults();
    axum::routing::post(move |request: Request| {
        let (agents, base, client) = (agents.clone(), base.clone(), client.clone());
        async move {
            let agent = agents.admit(request.headers()).ok_or(Code::UNAUTHORIZED)?;
            if !agent.mcp {
                return Err(Code::FORBIDDEN);
            }
            let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .map_err(|_| Code::PAYLOAD_TOO_LARGE)?;
            let message: Value = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_REQUEST)?;
            tokio::task::spawn_blocking(move || crate::mcp::answer(&client, &base, &message))
                .await
                .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
                .map(Json)
                .ok_or(Code::BAD_REQUEST)
        }
    })
}

/// Authenticate before reading the body or opening a parked database. The
/// credential determines the namespace. Clients cannot choose a destination.
pub(crate) fn push_route(
    agents: Arc<Agents>,
    memory: Arc<Memory>,
    admission: Arc<Mutex<()>>,
) -> axum::routing::MethodRouter {
    use axum::{Json, extract::Request, http::StatusCode as Code};
    axum::routing::post(move |request: Request| {
        let memory = memory.clone();
        let admission = admission.clone();
        let agents = agents.clone();
        async move {
            let name = agents
                .admit(request.headers())
                .ok_or(Code::UNAUTHORIZED)?
                .name;
            let bytes = axum::body::to_bytes(request.into_body(), 64 * 1024 * 1024)
                .await
                .map_err(|_| Code::PAYLOAD_TOO_LARGE)?;
            let page: AgentPage = serde_json::from_slice(&bytes).map_err(|_| Code::BAD_REQUEST)?;
            if page.instance != name
                || page.protocol != 1
                || page.rows.is_empty()
                || page.rows.len() > sync::MAX_PAGE
            {
                return Err(Code::BAD_REQUEST);
            }
            let receipt = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
            let changed = tokio::task::spawn_blocking(move || {
                memory.sync_peer(|s| {
                    let _permit = admission.lock().unwrap_or_else(|e| e.into_inner());
                    sync::import_agent(s, &name, page.rows)
                })
            })
            .await
            .map_err(|_| Code::INTERNAL_SERVER_ERROR)?
            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
            Ok::<_, Code>(Json(json!({"receipt":receipt,"changed":changed})))
        }
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentPage {
    protocol: u8,
    instance: String,
    rows: Vec<t3ui_core::storage::Incoming>,
}
