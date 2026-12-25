//! `runtrace device`: the computers whose background agent sends its history to this hub.
use crate::{
    hosts,
    peers::{Agents, edit, sync_table},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use t3ui_core::{
    config::{Config, valid_peer_name},
    sync,
};

#[derive(clap::Subcommand)]
pub enum Action {
    /// Allow a computer to send its history here, and print the command to run on it.
    Add {
        /// Its name in the dashboard: lowercase letters, digits and dashes, such as mac-mini.
        name: String,
        /// The HTTPS address other computers reach this hub at. Found by itself with Tailscale serve, and remembered.
        #[arg(long)]
        url: Option<String>,
        /// Also let agents on that computer query this hub over MCP.
        #[arg(long)]
        allow_mcp: bool,
        /// Print a new code for a computer that is already added. Its old code stops working.
        #[arg(long)]
        renew: bool,
    },
    /// Show the connected computers and when each last spoke to this hub.
    List,
    /// Stop accepting a computer. What it already sent stays.
    Remove { name: String },
    /// Let agents on a connected computer query this hub over MCP, or stop that with --off.
    AllowMcp {
        name: String,
        #[arg(long)]
        off: bool,
    },
}

pub fn run(action: &Action, c: &Config, config_path: &Path) -> Result<()> {
    match action {
        Action::Add {
            name,
            url,
            allow_mcp,
            renew,
        } => add(c, config_path, name, url.as_deref(), *allow_mcp, *renew),
        Action::List => list(c),
        Action::Remove { name } => {
            remove(c, config_path, name)?;
            println!(
                "{name} can no longer send its history here. What it sent stays; `runtrace purge` can remove it."
            );
            Ok(())
        }
        Action::AllowMcp { name, off } => {
            allow_mcp(c, config_path, name, !off)?;
            println!(
                "Agents on {name} may {} query this hub over MCP.",
                if *off { "no longer" } else { "now" }
            );
            if !*off {
                println!(
                    "On {name}, run `runtrace-agent mcp install` (using its installed path) to register it with your coding agents."
                );
            }
            Ok(())
        }
    }
}

fn known(c: &Config, name: &str) -> Result<()> {
    ensure!(
        c.sync.agents.iter().any(|a| a.name == name),
        "No computer named {name} is connected. `runtrace device list` shows them."
    );
    Ok(())
}

fn remove(c: &Config, config_path: &Path, name: &str) -> Result<()> {
    known(c, name)?;
    change(config_path, |agents| {
        agents.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
    })
}

fn allow_mcp(c: &Config, config_path: &Path, name: &str, allowed: bool) -> Result<()> {
    known(c, name)?;
    change(config_path, |agents| {
        for t in agents.iter_mut() {
            if t.get("name").and_then(|v| v.as_str()) == Some(name) {
                t["mcp"] = toml_edit::value(allowed);
            }
        }
    })
}

/// The running service rereads the list by itself, so none of these need a restart.
fn change(config_path: &Path, f: impl FnOnce(&mut toml_edit::ArrayOfTables)) -> Result<()> {
    edit(config_path, |doc| {
        let table = sync_table(doc);
        if !table.contains_key("agents") {
            table["agents"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
        }
        f(table["agents"]
            .as_array_of_tables_mut()
            .context("sync.agents must be a list of [[sync.agents]] tables")?);
        Ok(())
    })?;
    // The file now holds credentials of other computers.
    #[cfg(unix)]
    std::fs::set_permissions(
        config_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    Ok(())
}

/// An HTTPS origin and the exact Host its requests carry.
fn origin(url: &str) -> Result<(String, String)> {
    let url = url.trim().trim_end_matches('/');
    let host = url
        .strip_prefix("https://")
        .context("Use an address starting with https://. Tailscale serve can provide one; see docs/agent.md.")?
        .to_ascii_lowercase();
    ensure!(
        !host.is_empty()
            && !host.contains(['/', '?', '#', '@', '*', '\\'])
            && !host.chars().any(char::is_whitespace)
            && host.parse::<axum::http::uri::Authority>().is_ok(),
        "Use only the address and port, such as https://hub.example.ts.net:12443"
    );
    let host = host.strip_suffix(":443").unwrap_or(&host).to_string();
    Ok((format!("https://{host}"), host))
}

/// What to run on the other computer. It carries that computer's credential.
#[derive(serde::Serialize)]
struct Connection {
    name: String,
    url: String,
    code: String,
    unix: String,
    windows: String,
}

fn register(
    c: &Config,
    config_path: &Path,
    name: &str,
    url: Option<&str>,
    allow_mcp: bool,
    renew: bool,
) -> Result<Connection> {
    ensure!(
        valid_peer_name(name),
        "Use a name of 1-32 lowercase letters, digits or dashes, such as mac-mini"
    );
    let exists = c.sync.agents.iter().any(|a| a.name == name);
    ensure!(
        !exists || renew,
        "{name} is already connected. Renew its code instead (`--renew`); its old code then stops working."
    );
    ensure!(
        exists || !renew,
        "No computer named {name} is connected yet, so there is no code to renew."
    );
    let url = match (url, c.server.allowed_hosts.first()) {
        (Some(url), _) => url.to_string(),
        (None, Some(host)) => format!("https://{host}"),
        (None, None) => match tailnet(c.server.port) {
            Tailnet::Ready { url } => url,
            other => anyhow::bail!(
                "{} Then run this again, or pass another HTTPS address with --url.",
                other.advice(c.server.port)
            ),
        },
    };
    let (url, host) = origin(&url)?;
    let token = sync::new_token();
    let new_host = !c
        .server
        .allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(&host));
    if new_host {
        edit(config_path, |doc| {
            let server = doc["server"]
                .as_table_mut()
                .context("The settings file has no [server] section")?;
            if !server.contains_key("allowed_hosts") {
                server["allowed_hosts"] = toml_edit::value(toml_edit::Array::new());
            }
            server["allowed_hosts"]
                .as_array_mut()
                .context("server.allowed_hosts must be a list")?
                .push(host.as_str());
            Ok(())
        })?;
    }
    change(config_path, |agents| {
        let found = agents
            .iter_mut()
            .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name));
        if let Some(entry) = found {
            entry["token"] = toml_edit::value(token.as_str());
            if allow_mcp {
                entry["mcp"] = toml_edit::value(true);
            }
            return;
        }
        let mut entry = toml_edit::Table::new();
        entry["name"] = toml_edit::value(name);
        entry["token"] = toml_edit::value(token.as_str());
        if allow_mcp {
            entry["mcp"] = toml_edit::value(true);
        }
        agents.push(entry);
    })?;
    let code = format!("rtc1-{token}-{}", hex::encode(format!("{name}\n{url}")));
    let base = format!(
        "https://github.com/{}/releases/latest/download",
        c.update.repo
    );
    Ok(Connection {
        name: name.into(),
        unix: format!("curl -fsSL {base}/install-agent.sh | sh -s -- {code}"),
        windows: format!("& ([scriptblock]::Create((irm {base}/install-agent.ps1))) {code}"),
        url,
        code,
    })
}

fn add(
    c: &Config,
    config_path: &Path,
    name: &str,
    url: Option<&str>,
    allow_mcp: bool,
    renew: bool,
) -> Result<()> {
    let made = register(c, config_path, name, url, allow_mcp, renew)?;
    println!("Run this on {name}:\n");
    println!("  macOS or Linux\n    {}\n", made.unix);
    println!("  Windows (PowerShell)\n    {}\n", made.windows);
    println!(
        "  With the agent already there\n    runtrace-agent connect {}\n",
        made.code
    );
    println!("The code lets a computer send history here as \"{name}\". Treat it like a password.");
    if crate::control::running(c).is_none() {
        println!("Runtrace is not running here yet; `runtrace start` starts it.");
    }
    Ok(())
}

/// Whether Tailscale gives this hub an address that other computers can use.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Tailnet {
    Missing,
    SignedOut,
    NotServing,
    /// `tailscale funnel` shows the dashboard, which has no login, to the whole internet.
    Public {
        url: String,
    },
    Ready {
        url: String,
    },
}

impl Tailnet {
    fn advice(&self, port: u16) -> String {
        match self {
            Self::Missing => "Other computers need a private HTTPS address for this hub. Install Tailscale from https://tailscale.com/download.".into(),
            Self::SignedOut => "Tailscale is installed but not connected. Sign in to it, or run `tailscale up`.".into(),
            Self::NotServing => format!("Give this hub its private address: {}", serve_command(port)),
            Self::Public { .. } => "Tailscale Funnel shows this dashboard to the whole internet. Turn it off with `tailscale funnel reset`.".into(),
            Self::Ready { url } => format!("The hub's address is {url}."),
        }
    }
}

fn serve_command(port: u16) -> String {
    let sudo = if cfg!(target_os = "linux") {
        "sudo "
    } else {
        ""
    };
    format!("{sudo}tailscale serve --bg --https=12443 http://127.0.0.1:{port}")
}

fn tailnet(port: u16) -> Tailnet {
    let ask = |args: &[&str]| {
        [
            "tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ]
        .iter()
        .find_map(|p| t3ui_core::background_command(p).args(args).output().ok())
        .map(|o| serde_json::from_slice::<Value>(&o.stdout).unwrap_or(Value::Null))
    };
    let Some(status) = ask(&["status", "--json", "--peers=false"]) else {
        return Tailnet::Missing;
    };
    if status["BackendState"] != "Running" {
        return Tailnet::SignedOut;
    }
    served(
        &ask(&["serve", "status", "--json"]).unwrap_or(Value::Null),
        port,
    )
}

/// The HTTPS address whose root Tailscale passes to this service.
fn served(serve: &Value, port: u16) -> Tailnet {
    let ours = [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    ];
    let found = serve["Web"].as_object().and_then(|web| {
        web.iter().find_map(|(host, site)| {
            let to = site["Handlers"]["/"]["Proxy"]
                .as_str()?
                .trim_end_matches('/');
            let https = host
                .rsplit_once(':')
                .is_some_and(|(_, p)| serve["TCP"][p]["HTTPS"] == true);
            (https && ours.iter().any(|o| o == to)).then_some(host)
        })
    });
    match found {
        None => Tailnet::NotServing,
        Some(host) => {
            let url = format!("https://{}", host.strip_suffix(":443").unwrap_or(host));
            if serve["AllowFunnel"][host] == true {
                Tailnet::Public { url }
            } else {
                Tailnet::Ready { url }
            }
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: String,
    name: String,
    #[serde(default)]
    allow_mcp: bool,
}

/// Settings > Connected computers. Anyone on the tailnet may look, only this computer's own dashboard may change.
pub(crate) fn routes(port: u16, config_path: PathBuf, agents: Arc<Agents>) -> axum::Router {
    use axum::{Json, http::HeaderMap, http::StatusCode as Code, routing::get};
    let editing = Arc::new(std::sync::Mutex::new(()));
    let read = move |headers: HeaderMap| {
        let agents = agents.clone();
        async move {
            let hub = tokio::task::spawn_blocking(move || tailnet(port))
                .await
                .unwrap_or(Tailnet::Missing);
            let mut out = json!({
                "can_change": hosts::from_this_computer(&headers, port, "device"),
                "devices": agents.health(),
                "advice": hub.advice(port),
                "serve_command": serve_command(port),
            });
            out["hub"] = serde_json::to_value(hub).unwrap_or(Value::Null);
            Json(out)
        }
    };
    let write = move |headers: HeaderMap, body: axum::body::Bytes| {
        let (path, editing) = (config_path.clone(), editing.clone());
        async move {
            let refuse =
                |code: Code, message: String| (code, Json(json!({"error":{"message":message}})));
            if !hosts::from_this_computer(&headers, port, "device") {
                return refuse(
                    Code::FORBIDDEN,
                    "Computers can only be added or changed from the dashboard on the hub itself."
                        .into(),
                );
            }
            let Ok(asked) = serde_json::from_slice::<Request>(&body) else {
                return refuse(Code::BAD_REQUEST, "The request was not understood.".into());
            };
            let done = tokio::task::spawn_blocking(move || {
                // One change at a time: each reads the settings file and writes it back.
                let _one = editing.lock().unwrap_or_else(|e| e.into_inner());
                act(&asked, port, &path)
            })
            .await
            .unwrap_or_else(|e| Err(e.into()));
            match done {
                Ok(value) => (Code::OK, Json(value)),
                Err(error) => refuse(Code::UNPROCESSABLE_ENTITY, format!("{error:#}")),
            }
        }
    };
    axum::Router::new().route("/api/v1/devices", get(read).post(write))
}

fn act(asked: &Request, port: u16, path: &Path) -> Result<Value> {
    let c = Config::load_from(path)?;
    let name = asked.name.as_str();
    match asked.action.as_str() {
        "add" | "renew" => {
            // The address in use wins over one remembered from an earlier network.
            let url = match tailnet(port) {
                Tailnet::Ready { url } => Some(url),
                public @ Tailnet::Public { .. } => anyhow::bail!("{}", public.advice(port)),
                _ => None,
            };
            let renew = asked.action == "renew";
            let made = register(&c, path, name, url.as_deref(), asked.allow_mcp, renew)?;
            Ok(serde_json::to_value(made)?)
        }
        "remove" => remove(&c, path, name).map(|()| json!({"name":name})),
        "mcp" => allow_mcp(&c, path, name, asked.allow_mcp).map(|()| json!({"name":name})),
        _ => anyhow::bail!("Unknown action"),
    }
}

fn list(c: &Config) -> Result<()> {
    if c.sync.agents.is_empty() {
        println!(
            "No other computer sends its history here. `runtrace device add <name>` connects one."
        );
        return Ok(());
    }
    let health = crate::control::health(c);
    for agent in &c.sync.agents {
        let line = match &health {
            None => "Runtrace is not running here".to_string(),
            Some(h) => h["sync"]["agents"][&agent.name]["last_contact_at"]
                .as_str()
                .map_or("no contact since Runtrace started here".into(), |at| {
                    format!("last contact {at}")
                }),
        };
        println!(
            "{}: {line}{}",
            agent.name,
            if agent.mcp {
                ", may query over MCP"
            } else {
                ""
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_address_is_https_and_nothing_more() {
        let ok = |u: &str| origin(u).unwrap();
        assert_eq!(
            ok("https://Hub.example:12443/").0,
            "https://hub.example:12443"
        );
        assert_eq!(
            ok("https://hub.example:443"),
            ("https://hub.example".into(), "hub.example".into())
        );
        for bad in [
            "http://hub.example",
            "hub.example",
            "https://",
            "https://a/b",
            "https://u@h",
            "https://a b",
        ] {
            assert!(origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_address_comes_from_tailscales_own_settings() {
        let serve = json!({"TCP":{"12443":{"HTTPS":true},"80":{"HTTP":true}},"Web":{
            "hub.example:80":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:4310"}}},
            "hub.example:12443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:4310"}}}}});
        let url = || "https://hub.example:12443".to_string();
        assert_eq!(served(&serve, 4310), Tailnet::Ready { url: url() });
        assert_eq!(served(&serve, 4311), Tailnet::NotServing);
        assert_eq!(served(&Value::Null, 4310), Tailnet::NotServing);
        let mut open = serve;
        open["AllowFunnel"] = json!({"hub.example:12443":true});
        assert_eq!(served(&open, 4310), Tailnet::Public { url: url() });
    }

    #[test]
    fn computers_are_added_renewed_and_removed_in_the_settings_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, t3ui_core::config::default_config(dir.path())).unwrap();
        // A port nothing listens on, so no service is asked or restarted.
        let text = std::fs::read_to_string(&path).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            &path,
            text.replace("port = 4310", &format!("port = {port}")),
        )
        .unwrap();
        let load = || Config::load_from(&path).unwrap();
        let url = Some("https://hub.example:12443");
        add(&load(), &path, "mac", url, false, false).unwrap();
        let first = load();
        assert_eq!(first.server.allowed_hosts, ["hub.example:12443"]);
        assert!(!first.sync.agents[0].mcp);
        assert!(add(&first, &path, "mac", None, false, false).is_err());
        add(&first, &path, "mac", None, true, true).unwrap();
        let second = load();
        assert_eq!(second.sync.agents.len(), 1);
        assert_ne!(second.sync.agents[0].token, first.sync.agents[0].token);
        assert!(second.sync.agents[0].mcp);
        run(
            &Action::AllowMcp {
                name: "mac".into(),
                off: true,
            },
            &second,
            &path,
        )
        .unwrap();
        assert!(!load().sync.agents[0].mcp);
        run(&Action::Remove { name: "mac".into() }, &load(), &path).unwrap();
        assert!(load().sync.agents.is_empty());
    }
}
