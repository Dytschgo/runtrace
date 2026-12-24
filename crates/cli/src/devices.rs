//! `runtrace device`: the computers whose background agent sends its history to this hub.
use crate::peers::{apply, edit, sync_table};
use anyhow::{Context, Result, ensure};
use std::path::Path;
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
        /// The HTTPS address other computers reach this hub at. Needed once, and remembered.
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
            known(c, name)?;
            change(config_path, |agents| {
                agents.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
            })?;
            println!(
                "{name} can no longer send its history here. What it sent stays; `runtrace purge` can remove it."
            );
            Ok(())
        }
        Action::AllowMcp { name, off } => {
            known(c, name)?;
            change(config_path, |agents| {
                for t in agents.iter_mut() {
                    if t.get("name").and_then(|v| v.as_str()) == Some(name) {
                        t["mcp"] = toml_edit::value(!off);
                    }
                }
            })?;
            println!(
                "Agents on {name} may {} query this hub over MCP.",
                if *off { "no longer" } else { "now" }
            );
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

/// The running service rereads the list by itself, so none of these need a restart.
fn change(config_path: &Path, f: impl FnOnce(&mut toml_edit::ArrayOfTables)) -> Result<Config> {
    let new = edit(config_path, |doc| {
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
    Ok(new)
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

fn add(
    c: &Config,
    config_path: &Path,
    name: &str,
    url: Option<&str>,
    allow_mcp: bool,
    renew: bool,
) -> Result<()> {
    ensure!(
        valid_peer_name(name),
        "Use a name of 1-32 lowercase letters, digits or dashes, such as mac-mini"
    );
    let exists = c.sync.agents.iter().any(|a| a.name == name);
    ensure!(
        !exists || renew,
        "{name} is already connected. Add --renew for a new code; its old code then stops working."
    );
    ensure!(
        exists || !renew,
        "No computer named {name} is connected yet. Leave out --renew."
    );
    let url = match (url, c.server.allowed_hosts.first()) {
        (Some(url), _) => url.to_string(),
        (None, Some(host)) => format!("https://{host}"),
        (None, None) => anyhow::bail!(
            "Other computers need an HTTPS address for this hub. With Tailscale, run\n\n  \
             tailscale serve --bg --https=12443 http://127.0.0.1:{}\n\n\
             and pass the address it prints: runtrace device add {name} --url https://<address>",
            c.server.port
        ),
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
    let new = change(config_path, |agents| {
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
    if new_host {
        // Which addresses are answered is decided once, when the service starts.
        apply(c, &new, config_path)?;
    }
    let code = format!("rtc1-{token}-{}", hex::encode(format!("{name}\n{url}")));
    let base = format!(
        "https://github.com/{}/releases/latest/download",
        c.update.repo
    );
    println!("Run this on {name}:\n");
    println!("  macOS or Linux");
    println!("    curl -fsSL {base}/install-agent.sh | sh -s -- {code}\n");
    println!("  Windows (PowerShell)");
    println!("    & ([scriptblock]::Create((irm {base}/install-agent.ps1))) {code}\n");
    println!("  With the agent already there");
    println!("    runtrace-agent connect {code}\n");
    println!("The code lets a computer send history here as \"{name}\". Treat it like a password.");
    if crate::control::running(&new).is_none() {
        println!("Runtrace is not running here yet; `runtrace start` starts it.");
    }
    Ok(())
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
        assert!(add(&load(), &path, "mac", None, false, false).is_err());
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
