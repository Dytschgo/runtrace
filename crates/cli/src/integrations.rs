//! Opt-in MCP registration for other local clients.
use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use toml_edit::{Array, DocumentMut, Item, Table, value};

#[derive(Subcommand)]
pub enum Action {
    /// Preview an MCP registration. Use --apply to write the proposed change.
    Install {
        #[arg(long, value_enum)]
        agent: Agent,
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Agent {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
    Gemini,
    Antigravity,
    Grok,
    Muse,
}

impl Agent {
    fn target(self, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
        let alternate = |key: &str, default: &str| {
            env(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(default))
        };
        match self {
            Self::Claude => home.join(".claude.json"),
            Self::Codex => alternate("CODEX_HOME", ".codex").join("config.toml"),
            Self::Gemini => home.join(".gemini/settings.json"),
            Self::Antigravity => home.join(".gemini/config/mcp_config.json"),
            Self::Grok => alternate("GROK_HOME", ".grok").join("config.toml"),
            Self::Muse => home.join(".config/muse/settings.json"),
        }
    }

    fn is_toml(self) -> bool {
        matches!(self, Self::Codex | Self::Grok)
    }
}

pub fn run(action: Action, config: Option<&Path>) -> Result<()> {
    let Action::Install { agent, apply, .. } = action;
    let home = dirs::home_dir().context("Could not locate the user home")?;
    let target = agent.target(&home, |key| std::env::var_os(key));
    let executable = std::env::current_exe()?;
    let command = executable
        .to_str()
        .context("Runtrace executable path is not UTF-8")?;
    let config = config.map(std::path::absolute).transpose()?;
    let mut args = Vec::new();
    if let Some(path) = &config {
        args.extend([
            "--config",
            path.to_str().context("Runtrace config path is not UTF-8")?,
        ]);
    }
    args.extend(["mcp", "serve"]);
    install(
        agent,
        &target,
        command,
        &args,
        apply,
        &mut io::stdout().lock(),
    )
}

fn install(
    agent: Agent,
    target: &Path,
    command: &str,
    args: &[&str],
    apply: bool,
    out: &mut impl Write,
) -> Result<()> {
    let old = read(target)?;
    let Some((new, snippet)) = merge(agent, old.as_deref(), command, args)? else {
        writeln!(
            out,
            "Runtrace is already registered in {}",
            target.display()
        )?;
        return Ok(());
    };
    // Show only the added server stanza. Existing settings can contain secrets.
    writeln!(
        out,
        "--- {}",
        if old.is_some() {
            target.display().to_string()
        } else {
            "/dev/null".into()
        }
    )?;
    writeln!(out, "+++ {} (MCP registration)", target.display())?;
    for line in snippet.lines() {
        writeln!(out, "+{line}")?;
    }
    out.flush()?;
    if !apply {
        writeln!(
            out,
            "Preview only. Run again with --apply to write this registration."
        )?;
        return Ok(());
    }
    let parent = target
        .parent()
        .context("Config must have a parent folder")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(new.as_bytes())?;
    temp.as_file().sync_all()?;
    ensure!(
        read(target)? == old,
        "Config changed during preview. Rerun the installer."
    );
    if old.is_some() {
        replace_config(temp, target)?;
    } else {
        temp.persist_noclobber(target)?;
    }
    writeln!(out, "Registered Runtrace in {}", target.display())?;
    Ok(())
}

fn read(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_file() && !meta.file_type().is_symlink(),
                "The config must be a regular file. Apply the registration manually."
            );
            Ok(Some(fs::read_to_string(path)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(windows))]
fn replace_config(temp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    temp.as_file()
        .set_permissions(fs::metadata(target)?.permissions())?;
    temp.persist(target)?;
    Ok(())
}

#[cfg(windows)]
fn replace_config(temp: tempfile::NamedTempFile, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    // ReplaceFile preserves the destination ACL. Close the staging handle first.
    let staging = temp.into_temp_path();
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = wide(staging.as_ref());
    let to = wide(target);
    let ok = unsafe {
        ReplaceFileW(
            to.as_ptr(),
            from.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn merge(
    agent: Agent,
    old: Option<&str>,
    command: &str,
    args: &[&str],
) -> Result<Option<(String, String)>> {
    let conflict =
        "A runtrace server is already registered with different settings. Review it manually.";
    if agent.is_toml() {
        let mut doc = old
            .unwrap_or_default()
            .parse::<DocumentMut>()
            .map_err(|_| anyhow::anyhow!("Existing configuration is not valid TOML"))?;
        let mut server = Table::new();
        server.insert("command", value(command));
        server.insert("args", value(args.iter().copied().collect::<Array>()));
        let mut patch = DocumentMut::new();
        let mut patch_servers = Table::new();
        patch_servers.set_implicit(true);
        patch_servers.insert("runtrace", Item::Table(server.clone()));
        patch["mcp_servers"] = Item::Table(patch_servers);
        let servers = doc
            .entry("mcp_servers")
            .or_insert(Item::Table(Table::new()));
        let inline = servers.is_inline_table();
        let servers = servers
            .as_table_like_mut()
            .context("mcp_servers must be a TOML table")?;
        if let Some(existing) = servers.get("runtrace") {
            let same = existing.as_table_like().is_some_and(|existing| {
                existing.get("command").and_then(Item::as_str) == Some(command)
                    && existing
                        .get("args")
                        .and_then(Item::as_array)
                        .is_some_and(|array| {
                            array
                                .iter()
                                .map(toml_edit::Value::as_str)
                                .eq(args.iter().copied().map(Some))
                        })
            });
            ensure!(same, "{conflict}");
            return Ok(None);
        }
        if inline {
            servers.insert("runtrace", Item::Value(server.into_inline_table().into()));
        } else {
            servers.insert("runtrace", Item::Table(server));
        }
        Ok(Some((doc.to_string(), patch.to_string())))
    } else {
        let mut doc: Value = serde_json::from_str(old.unwrap_or("{}"))
            .map_err(|_| anyhow::anyhow!("Existing configuration is not valid JSON"))?;
        let key = if matches!(agent, Agent::Muse) {
            "mcp_servers"
        } else {
            "mcpServers"
        };
        let mut server = json!({"command":command,"args":args});
        if matches!(agent, Agent::Claude) {
            server["type"] = json!("stdio");
        }
        if matches!(agent, Agent::Muse) {
            server["transport"] = json!("stdio");
            server["mode"] = json!("optional");
        }
        let root = doc
            .as_object_mut()
            .context("Config must be a JSON object")?;
        let servers = root
            .entry(key)
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("The MCP servers field must be an object")?;
        if let Some(existing) = servers.get("runtrace") {
            ensure!(
                server
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(k, v)| existing.get(k) == Some(v)),
                "{conflict}"
            );
            return Ok(None);
        }
        servers.insert("runtrace".into(), server.clone());
        Ok(Some((
            format!("{}\n", serde_json::to_string_pretty(&doc)?),
            serde_json::to_string_pretty(&json!({key:{"runtrace":server}}))?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_apply_and_repeat_use_only_isolated_agent_configs() {
        let home = tempfile::tempdir().unwrap();
        let args = ["mcp", "serve"];
        for agent in [
            Agent::Claude,
            Agent::Codex,
            Agent::Gemini,
            Agent::Antigravity,
            Agent::Grok,
            Agent::Muse,
        ] {
            let target = agent.target(home.path(), |_| None);
            let original = if agent.is_toml() {
                "# comment\nprivate = 'dummy'\n"
            } else {
                r#"{"private":"dummy"}"#
            };
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, original).unwrap();

            let mut preview = Vec::new();
            install(agent, &target, "runtrace-test", &args, false, &mut preview).unwrap();
            assert_eq!(fs::read_to_string(&target).unwrap(), original);
            let diff = String::from_utf8(preview).unwrap();
            assert!(
                diff.lines()
                    .any(|line| line.starts_with('+') && line.contains("runtrace-test"))
            );
            assert!(!diff.contains("dummy"));

            install(
                agent,
                &target,
                "runtrace-test",
                &args,
                true,
                &mut io::sink(),
            )
            .unwrap();
            let applied = fs::read_to_string(&target).unwrap();
            assert!(applied.contains("dummy"));
            if agent.is_toml() {
                assert!(applied.contains("# comment"));
            }
            assert!(
                merge(agent, Some(&applied), "runtrace-test", &args)
                    .unwrap()
                    .is_none()
            );
            assert!(install(agent, &target, "different", &args, true, &mut io::sink()).is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), applied);
        }
    }

    #[test]
    fn preview_missing_config_does_not_create_its_parent() {
        let home = tempfile::tempdir().unwrap();
        let target = Agent::Codex.target(home.path(), |_| None);
        install(
            Agent::Codex,
            &target,
            "runtrace",
            &["mcp", "serve"],
            false,
            &mut io::sink(),
        )
        .unwrap();
        assert!(!target.parent().unwrap().exists());
    }
}
