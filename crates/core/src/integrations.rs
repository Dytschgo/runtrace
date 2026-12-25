//! Shared MCP client configuration merging and atomic registration for coding agents.
//! Used by both `runtrace integrations install` (hub) and `runtrace-agent mcp install` / `connect` (agent).
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json, value::RawValue};
use std::{
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use toml_edit::{Array, DocumentMut, Item, Table, value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Gemini,
    Antigravity,
    Grok,
    Muse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Previewed,
    Registered,
    AlreadyRegistered,
}

impl Agent {
    pub const ALL: [Self; 6] = [
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Antigravity,
        Self::Grok,
        Self::Muse,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
            Self::Grok => "grok",
            Self::Muse => "muse",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" => Some(Self::Gemini),
            "antigravity" => Some(Self::Antigravity),
            "grok" => Some(Self::Grok),
            "muse" => Some(Self::Muse),
            _ => None,
        }
    }

    pub fn target(self, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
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

    /// Whether this coding agent appears to be installed for `home`, so bulk registration skips absent programs
    /// without creating empty settings folders.
    pub fn is_installed(self, home: &Path, env: impl Fn(&str) -> Option<OsString>) -> bool {
        let target = self.target(home, &env);
        if fs::symlink_metadata(&target).is_ok() {
            return true;
        }
        match self {
            Self::Claude => home.join(".claude").is_dir(),
            Self::Codex => target.parent().is_some_and(Path::is_dir),
            // `~/.gemini` is shared with Antigravity, so auto-detection looks for Gemini's own settings file.
            Self::Gemini => false,
            Self::Antigravity => {
                home.join(".gemini/config").is_dir() || home.join(".gemini/antigravity").is_dir()
            }
            Self::Grok => target.parent().is_some_and(Path::is_dir),
            Self::Muse => target.parent().is_some_and(Path::is_dir),
        }
    }

    pub fn is_toml(self) -> bool {
        matches!(self, Self::Codex | Self::Grok)
    }

    fn json_key(self) -> &'static str {
        if matches!(self, Self::Muse) {
            "mcp_servers"
        } else {
            "mcpServers"
        }
    }
}

/// Home folder for agent configs. `RUNTRACE_USER_HOME` isolates tests on Windows, where `dirs::home_dir`
/// ignores `HOME` and `USERPROFILE`.
pub fn user_home() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("RUNTRACE_USER_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    dirs::home_dir().context("Could not locate the user home")
}

/// Read-only check for whether `target` already has this exact Runtrace MCP registration.
pub fn is_registered(agent: Agent, target: &Path, command: &str, args: &[&str]) -> bool {
    let Ok(Some(old)) = read(target) else {
        return false;
    };
    matches!(merge(agent, Some(&old), command, args), Ok(None))
}

pub fn install(
    agent: Agent,
    target: &Path,
    command: &str,
    args: &[&str],
    apply: bool,
    out: &mut impl Write,
) -> Result<Outcome> {
    let old = read(target)?;
    let Some((new, snippet)) = merge(agent, old.as_deref(), command, args)? else {
        writeln!(
            out,
            "Runtrace is already registered in {}",
            target.display()
        )?;
        return Ok(Outcome::AlreadyRegistered);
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
        return Ok(Outcome::Previewed);
    }
    write(target, old.as_deref(), &new)?;
    writeln!(out, "Registered Runtrace in {}", target.display())?;
    Ok(Outcome::Registered)
}

/// Takes this exact registration out again and leaves everything else. False when it is not there.
pub fn remove(agent: Agent, target: &Path, command: &str, args: &[&str]) -> Result<bool> {
    let Some(old) = read(target)? else {
        return Ok(false);
    };
    if merge(agent, Some(&old), command, args)?.is_some() {
        return Ok(false);
    }
    let new = if agent.is_toml() {
        let mut doc = old.parse::<DocumentMut>()?;
        doc["mcp_servers"]
            .as_table_like_mut()
            .context("mcp_servers must be a TOML table")?
            .remove("runtrace");
        doc.to_string()
    } else {
        edit_json(&old, agent.json_key(), None)?
    };
    write(target, Some(&old), &new)?;
    Ok(true)
}

/// Replaces the file in one step, unless another program changed it since `old` was read.
fn write(target: &Path, old: Option<&str>, new: &str) -> Result<()> {
    let parent = target
        .parent()
        .context("Config must have a parent folder")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(new.as_bytes())?;
    temp.as_file().sync_all()?;
    ensure!(
        read(target)?.as_deref() == old,
        "Config changed while editing it. Run this again."
    );
    if old.is_some() {
        replace_config(temp, target)?;
    } else {
        temp.persist_noclobber(target)?;
    }
    Ok(())
}

/// The members of a JSON object in file order, each value exactly as it was written.
struct Members(Vec<(String, Box<RawValue>)>);

impl<'de> serde::Deserialize<'de> for Members {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Members;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Members, M::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }
        from.deserialize_map(Visitor)
    }
}

impl Members {
    fn text(&self, indent: &str) -> Result<String> {
        if self.0.is_empty() {
            return Ok("{}".into());
        }
        let members = self
            .0
            .iter()
            .map(|(name, value)| {
                Ok(format!(
                    "{indent}  {}: {}",
                    serde_json::to_string(name)?,
                    value.get()
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(format!("{{\n{}\n{indent}}}", members.join(",\n")))
    }
}

/// Sets or removes `runtrace` under `key`. A person's settings keep their order and their exact values.
fn edit_json(old: &str, key: &str, server: Option<&Value>) -> Result<String> {
    let mut root: Members = serde_json::from_str(old)?;
    let at = root.0.iter().position(|(name, _)| name == key);
    let mut servers: Members = match at {
        Some(at) => serde_json::from_str(root.0[at].1.get())?,
        None => Members(Vec::new()),
    };
    servers.0.retain(|(name, _)| name != "runtrace");
    if let Some(server) = server {
        let text = serde_json::to_string_pretty(server)?.replace('\n', "\n    ");
        servers
            .0
            .push(("runtrace".into(), RawValue::from_string(text)?));
    }
    let servers = RawValue::from_string(servers.text("  ")?)?;
    match at {
        Some(at) => root.0[at].1 = servers,
        None => root.0.push((key.into(), servers)),
    }
    Ok(format!("{}\n", root.text("")?))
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

pub fn merge(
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
        let mut empty = Table::new();
        empty.set_implicit(true);
        let servers = doc.entry("mcp_servers").or_insert(Item::Table(empty));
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
        let source = old.filter(|text| !text.trim().is_empty()).unwrap_or("{}");
        let mut doc: Value = serde_json::from_str(source)
            .map_err(|_| anyhow::anyhow!("Existing configuration is not valid JSON"))?;
        let key = agent.json_key();
        let mut server = json!({"command": command, "args": args});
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
        Ok(Some((
            edit_json(source, key, Some(&server))?,
            serde_json::to_string_pretty(&json!({key: {"runtrace": server}}))?,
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
        for agent in Agent::ALL {
            let target = agent.target(home.path(), |_| None);
            let original = if agent.is_toml() {
                "# comment\nprivate = 'dummy'\n"
            } else {
                r#"{"private":"dummy"}"#
            };
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, original).unwrap();

            let mut preview = Vec::new();
            assert_eq!(
                install(agent, &target, "runtrace-test", &args, false, &mut preview).unwrap(),
                Outcome::Previewed
            );
            assert_eq!(fs::read_to_string(&target).unwrap(), original);
            let diff = String::from_utf8(preview).unwrap();
            assert!(
                diff.lines()
                    .any(|line| line.starts_with('+') && line.contains("runtrace-test"))
            );
            assert!(!diff.contains("dummy"));

            assert_eq!(
                install(
                    agent,
                    &target,
                    "runtrace-test",
                    &args,
                    true,
                    &mut io::sink()
                )
                .unwrap(),
                Outcome::Registered
            );
            let applied = fs::read_to_string(&target).unwrap();
            assert!(applied.contains("dummy"));
            if agent.is_toml() {
                assert!(applied.contains("# comment"));
            }
            assert!(is_registered(agent, &target, "runtrace-test", &args));
            assert_eq!(
                install(
                    agent,
                    &target,
                    "runtrace-test",
                    &args,
                    true,
                    &mut io::sink()
                )
                .unwrap(),
                Outcome::AlreadyRegistered
            );
            assert!(install(agent, &target, "different", &args, true, &mut io::sink()).is_err());
            assert_eq!(fs::read_to_string(&target).unwrap(), applied);
        }
    }

    #[test]
    fn registering_and_removing_keep_a_persons_settings_as_written() {
        let json = "{\n  \"zeta\": 0.10000000000000000555,\n  \"mcpServers\": {\n    \"other\": { \"b\":1, \"a\":[ ] }\n  },\n  \"alpha\": {\"y\": 1, \"x\": 123456789012345678901234567890}\n}\n";
        let toml = "# mine\nzeta = 1\n\n[mcp_servers.other]\ncommand = 'x'\n\n[alpha]\nkey = 2\n";
        let home = tempfile::tempdir().unwrap();
        for agent in Agent::ALL {
            let target = agent.target(home.path(), |_| None);
            let original = if agent.is_toml() {
                toml.into()
            } else {
                json.replace("mcpServers", agent.json_key())
            };
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, &original).unwrap();
            assert!(!remove(agent, &target, "program", &["mcp"]).unwrap());
            install(agent, &target, "program", &["mcp"], true, &mut io::sink()).unwrap();
            let added = fs::read_to_string(&target).unwrap();
            for line in original.lines().filter(|line| {
                line.contains("other") || line.contains("alpha") || line.contains("zeta")
            }) {
                assert!(added.contains(line.trim_end_matches(',')), "{added}");
            }
            // Someone else's registration is not ours to remove.
            assert!(!remove(agent, &target, "another", &["mcp"]).unwrap_or(false));
            assert_eq!(fs::read_to_string(&target).unwrap(), added);
            assert!(remove(agent, &target, "program", &["mcp"]).unwrap());
            assert_eq!(fs::read_to_string(&target).unwrap(), original);
        }
    }

    #[test]
    fn empty_json_config_is_merged_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let target = Agent::Antigravity.target(home.path(), |_| None);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "").unwrap();
        assert_eq!(
            install(
                Agent::Antigravity,
                &target,
                "runtrace-agent",
                &["mcp"],
                true,
                &mut io::sink(),
            )
            .unwrap(),
            Outcome::Registered
        );
        assert!(is_registered(
            Agent::Antigravity,
            &target,
            "runtrace-agent",
            &["mcp"]
        ));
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

    #[test]
    fn installed_detection_skips_absent_agents_and_avoids_gemini_antigravity_collision() {
        let home = tempfile::tempdir().unwrap();
        for agent in Agent::ALL {
            assert!(!agent.is_installed(home.path(), |_| None));
        }
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::create_dir_all(home.path().join(".gemini/antigravity")).unwrap();
        assert!(Agent::Claude.is_installed(home.path(), |_| None));
        assert!(Agent::Antigravity.is_installed(home.path(), |_| None));
        assert!(!Agent::Gemini.is_installed(home.path(), |_| None));
        assert!(!Agent::Codex.is_installed(home.path(), |_| None));
        assert!(!Agent::Grok.is_installed(home.path(), |_| None));
        assert!(!Agent::Muse.is_installed(home.path(), |_| None));
    }
}
