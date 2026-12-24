//! `connect`, `status`, `disconnect` and `mcp`: what a person runs on a computer whose history goes to a hub.
use crate::{Hello, Pair, background_command, hello, http, privacy};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub const HELP: &str = "Runtrace agent: sends this computer's coding-agent history to your Runtrace hub.

  runtrace-agent connect [code]   connect with the code `runtrace device add` printed on the hub, or update in place
  runtrace-agent status           show the hub, the last sync and what was found here
  runtrace-agent disconnect       stop, and remove the agent and its files from this computer
  runtrace-agent mcp              let this computer's agents query the hub (stdio MCP server)
";

/// This computer's agent folder: settings, queue, status and the program itself.
pub fn root() -> Result<PathBuf> {
    if let Ok(root) = std::env::var("RUNTRACE_AGENT_HOME")
        && !root.is_empty()
    {
        return Ok(root.into());
    }
    let base = dirs::data_local_dir().context("No per-user data folder")?;
    Ok(base.join(if cfg!(target_os = "linux") {
        "runtrace-agent"
    } else {
        "RuntraceAgent"
    }))
}

fn config() -> Result<PathBuf> {
    let path = root()?.join("agent.toml");
    ensure!(
        path.exists(),
        "This computer is not connected. Run `runtrace device add <name>` on the hub and use the command it prints."
    );
    Ok(path)
}

pub fn load(path: &Path) -> Result<Pair> {
    let pair: Pair = toml::from_str(&fs::read_to_string(path)?)
        .ok()
        .context("agent.toml is not valid")?;
    pair.settings()?;
    Ok(pair)
}

/// `rtc1-<token>-<hex of name, newline, url>`.
fn parse(code: &str) -> Result<(String, String, String)> {
    let wrong =
        "That is not a connection code. Copy the whole command that `runtrace device add` printed.";
    let mut parts = code.trim().split('-');
    let (Some("rtc1"), Some(token), Some(rest), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!(wrong);
    };
    let text = hex::decode(rest)
        .ok()
        .and_then(|raw| String::from_utf8(raw).ok());
    let text = text.context(wrong)?;
    let (name, url) = text.split_once('\n').context(wrong)?;
    ensure!(
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        wrong
    );
    Ok((name.into(), url.into(), token.into()))
}

fn private(path: &Path, text: &str) -> Result<()> {
    let staged = path.with_extension("new");
    let _ = fs::remove_file(&staged);
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staged)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(staged, path)?;
    Ok(())
}

pub fn connect(code: Option<String>) -> Result<()> {
    let root = root()?;
    let path = root.join("agent.toml");
    let code = match code {
        Some(code) => Some(code),
        None if path.exists() => None,
        None => {
            ensure!(
                std::io::stdin().is_terminal(),
                "Pass the connection code that `runtrace device add` printed on the hub"
            );
            print!("Connection code from the hub: ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            Some(line)
        }
    };
    let mut settings = None;
    if let Some(code) = code {
        let (name, url, token) = parse(&code)?;
        let text = if path.exists() {
            let old = load(&path)?;
            ensure!(
                old.name == name && old.url.trim_end_matches('/') == url.trim_end_matches('/'),
                "This computer is already connected to {} as {}. Run `runtrace-agent disconnect` first.",
                old.url,
                old.name
            );
            // A new code for the same pairing only replaces the token; other settings stay as they are.
            let mut table: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
            table.insert("token".into(), token.into());
            toml::to_string(&table)?
        } else {
            format!(
                "name = {name:?}\ndisplay_name = {name:?}\nurl = {url:?}\ntoken = {token:?}\n\
                 # metadata_only sends no conversation text at all.\npolicy = \"redacted_only\"\nexclude_projects = []\n"
            )
        };
        settings = Some(text);
    }
    let pair: Pair = match &settings {
        Some(text) => toml::from_str(text)?,
        None => load(&path)?,
    };
    pair.settings()?;
    // Nothing is installed until the hub has accepted this computer.
    let hub = hello(&http(), &pair)
        .with_context(|| format!("Could not connect to the hub at {}", pair.url))?;
    fs::create_dir_all(&root)?;
    #[cfg(unix)]
    fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    if let Some(text) = settings {
        private(&path, &text)?;
    }
    if live() {
        stop(&root)?;
    }
    let _ = fs::remove_file(path.with_extension("status"));
    let target = install(&root)?;
    println!("Connected to {} as \"{}\".", pair.url, pair.name);
    if !live() {
        return Ok(());
    }
    start(&root, &target, &path)?;
    print!("Reading this computer's history for the first time...");
    std::io::stdout().flush()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Ok(text) = fs::read_to_string(path.with_extension("status")) {
            break Some(text);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    println!();
    match status {
        Some(text) => describe(&text),
        None => println!("Still reading. It continues in the background; see `status` below."),
    }
    let program = target.display();
    println!("\nIt starts by itself when you log in.");
    println!("  Status:  \"{program}\" status");
    println!("  Remove:  \"{program}\" disconnect");
    if hub.mcp {
        println!("\nThis computer may query the hub. To add it to your agents:");
        println!("  claude mcp add --scope user runtrace -- \"{program}\" mcp");
        println!("  codex mcp add runtrace -- \"{program}\" mcp");
    }
    Ok(())
}

/// `<time> synced|retrying`, then a reason or what was found.
fn describe(text: &str) {
    let mut lines = text.lines();
    let (at, state) = lines
        .next()
        .and_then(|l| l.split_once(' '))
        .unwrap_or(("", "unknown"));
    let detail = lines.next().unwrap_or("");
    if state == "synced" {
        println!("Up to date. Last sync: {at}");
        if let Ok(Value::Object(found)) = serde_json::from_str(detail) {
            for (harness, n) in found {
                println!("  {harness}: {} history files", n["files"]);
            }
        }
    } else {
        println!("Not synced yet, trying again by itself. Last try: {at}");
        if !detail.is_empty() {
            println!("  {detail}");
        }
    }
}

/// It writes its status about once a minute, and at most five minutes apart while it retries.
fn stale(text: &str) -> bool {
    text.split(' ')
        .next()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| chrono::Utc::now().signed_duration_since(at).num_minutes() >= 15)
}

pub fn status() -> Result<()> {
    let path = config()?;
    let pair = load(&path)?;
    println!("Hub: {} (this computer is \"{}\")", pair.url, pair.name);
    match hello(&http(), &pair) {
        Ok(Hello { mcp, .. }) => println!(
            "Hub accepts this computer. Querying it over MCP is {}.",
            if mcp { "allowed" } else { "not allowed" }
        ),
        Err(error) => println!("Hub: {}", privacy::redact(&format!("{error:#}")).0),
    }
    match fs::read_to_string(path.with_extension("status")) {
        Ok(text) => {
            describe(&text);
            if stale(&text) {
                println!(
                    "That is a while ago: it is reading a lot of history, or it has stopped. `connect` starts it again."
                );
            }
        }
        Err(_) => println!("No sync has finished yet."),
    }
    println!("Program: {}", std::env::current_exe()?.display());
    Ok(())
}

pub fn disconnect() -> Result<()> {
    let root = root()?;
    ensure!(
        root.join("agent.toml").exists(),
        "This computer is not connected."
    );
    if live() {
        stop(&root)?;
        unregister()?;
    }
    let mut left = false;
    // Only files this program made, by name, in its own folder.
    for entry in fs::read_dir(&root)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if (name.starts_with("agent")
            || name.starts_with("runtrace-agent")
            || name == "installed.txt")
            && entry.file_type()?.is_file()
        {
            left |= fs::remove_file(entry.path()).is_err();
        }
    }
    let _ = fs::remove_dir(&root);
    println!("Disconnected. History already on the hub stays there.");
    println!(
        "On the hub, `runtrace device remove <name>` also stops accepting this computer's code."
    );
    if left {
        println!(
            "Windows keeps this program's own file until it closes: {}",
            root.display()
        );
    }
    Ok(())
}

/// Off in tests, which must not touch a real agent or its login entry.
fn live() -> bool {
    std::env::var_os("RUNTRACE_AGENT_NO_START").is_none()
}

/// The installed program. The name is the same in every version, because MCP registrations hold this path.
const PROGRAM: &str = if cfg!(windows) {
    "runtrace-agent.exe"
} else {
    "runtrace-agent"
};

/// A replaced copy on Windows, and the installed program itself up to 0.4.0.
#[cfg(windows)]
fn retired(name: &str) -> bool {
    name.starts_with("agent-") && name.ends_with(".exe")
}

/// Copies the running program into the agent folder.
fn install(root: &Path) -> Result<PathBuf> {
    let program = std::env::current_exe()?;
    let bytes = fs::read(&program)?;
    let target = root.join(PROGRAM);
    let same = |a: &Path, b: &Path| {
        a.canonicalize()
            .ok()
            .is_some_and(|a| b.canonicalize().ok() == Some(a))
    };
    if !same(&program, &target) {
        let staged = root.join("runtrace-agent.staged");
        fs::write(&staged, &bytes)?;
        #[cfg(unix)]
        fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        // Windows cannot replace a program that is running, such as an open MCP session, but it can rename it.
        #[cfg(windows)]
        let old = root.join(format!(
            "agent-{}.exe",
            chrono::Utc::now().timestamp_micros()
        ));
        #[cfg(windows)]
        if target.exists() {
            fs::rename(&target, &old)?;
        }
        if let Err(error) = fs::rename(&staged, &target) {
            #[cfg(windows)]
            let _ = fs::rename(&old, &target);
            return Err(error.into());
        }
    }
    #[cfg(windows)]
    for entry in fs::read_dir(root)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if retired(&name) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(target)
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn stop(root: &Path) -> Result<()> {
    // This process may be one of these files too, when `connect` or `disconnect` runs from the installed copy.
    let own = std::process::id();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if retired(&name) || name == PROGRAM {
            let _ = background_command("taskkill.exe")
                .args(["/F", "/FI", &format!("PID ne {own}"), "/IM", &name])
                .output();
        }
    }
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

#[cfg(windows)]
fn unregister() -> Result<()> {
    let _ = background_command("reg.exe")
        .args(["delete", RUN_KEY, "/v", "RuntraceAgent", "/f"])
        .output();
    Ok(())
}

#[cfg(windows)]
pub fn start(root: &Path, target: &Path, config: &Path) -> Result<()> {
    let command = format!(r#""{}" --run "{}""#, target.display(), config.display());
    ensure!(
        command.encode_utf16().count() < 260,
        "Login command too long"
    );
    ensure!(
        background_command("reg.exe")
            .args([
                "add",
                RUN_KEY,
                "/v",
                "RuntraceAgent",
                "/t",
                "REG_SZ",
                "/d",
                &command,
                "/f"
            ])
            .output()?
            .status
            .success(),
        "Cannot register login"
    );
    launch(&command, target, config)?;
    fs::write(root.join("installed.txt"), command)?;
    Ok(())
}

/// Windows' own service starts the agent, so it belongs to no terminal. Started from here, it would end together with a
/// terminal that closes everything it started, and could hold an installer's output open for as long as it runs.
#[cfg(windows)]
fn launch(command: &str, target: &Path, config: &Path) -> Result<()> {
    const CREATE: &str = "$r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create \
        -Arguments @{CommandLine=$env:RUNTRACE_AGENT_COMMAND} -ErrorAction Stop; exit [int]$r.ReturnValue";
    let null = std::process::Stdio::null;
    let started = background_command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", CREATE])
        .env("RUNTRACE_AGENT_COMMAND", command)
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .status()
        .is_ok_and(|status| status.success());
    if started {
        return Ok(());
    }
    // Without that service, at least pass none of this program's streams on.
    unsafe {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            SetHandleInformation(GetStdHandle(stream), HANDLE_FLAG_INHERIT, 0);
        }
    }
    background_command(target)
        .arg("--run")
        .arg(config)
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .spawn()?;
    Ok(())
}

/// Double-click: an `agent.toml` beside the program connects without a terminal.
#[cfg(windows)]
pub fn double_click() -> Result<()> {
    let root = root()?;
    let config = root.join("agent.toml");
    if !config.exists() {
        let beside = std::env::current_exe()?.with_file_name("agent.toml");
        let text = fs::read_to_string(beside)?;
        toml::from_str::<Pair>(&text)?.settings()?;
        fs::create_dir_all(&root)?;
        private(&config, &text)?;
    }
    stop(&root)?;
    let target = install(&root)?;
    start(&root, &target, &config)
}

#[cfg(target_os = "macos")]
const LABEL: &str = "ch.runtrace.agent";

#[cfg(target_os = "macos")]
fn job() -> Result<PathBuf> {
    let home = dirs::home_dir().context("No home folder")?;
    Ok(home.join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

#[cfg(target_os = "macos")]
fn domain() -> Result<String> {
    let id = background_command("id").arg("-u").output()?;
    Ok(format!("gui/{}", String::from_utf8(id.stdout)?.trim()))
}

#[cfg(target_os = "macos")]
fn stop(_: &Path) -> Result<()> {
    if job()?.exists() {
        let _ = background_command("launchctl")
            .args(["bootout", &format!("{}/{LABEL}", domain()?)])
            .output();
        // The old process leaves shortly after the command returns.
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn unregister() -> Result<()> {
    let _ = fs::remove_file(job()?);
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn start(_: &Path, target: &Path, config: &Path) -> Result<()> {
    let text = |p: &Path| {
        p.to_string_lossy()
            .replace('&', "&amp;")
            .replace('<', "&lt;")
    };
    let path = job()?;
    fs::create_dir_all(path.parent().context("No LaunchAgents folder")?)?;
    fs::write(
        &path,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>{}</string><string>--run</string><string>{}</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>30</integer>
<key>ProcessType</key><string>Background</string>
<key>Umask</key><integer>63</integer>
</dict></plist>
"#,
            text(target),
            text(config)
        ),
    )?;
    let started = background_command("launchctl")
        .args(["bootstrap", &domain()?])
        .arg(&path)
        .output()?;
    ensure!(
        started.status.success(),
        "launchctl could not start the agent. Log in to this Mac's desktop once and run `connect` again."
    );
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
const UNIT: &str = "runtrace-agent.service";

#[cfg(all(unix, not(target_os = "macos")))]
fn unit() -> Result<PathBuf> {
    let base = dirs::config_dir().context("No settings folder")?;
    Ok(base.join("systemd/user").join(UNIT))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn systemctl(args: &[&str]) -> bool {
    background_command("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn stop(_: &Path) -> Result<()> {
    if unit()?.exists() {
        systemctl(&["stop", UNIT]);
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn unregister() -> Result<()> {
    systemctl(&["disable", UNIT]);
    let _ = fs::remove_file(unit()?);
    systemctl(&["daemon-reload"]);
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn start(_: &Path, target: &Path, config: &Path) -> Result<()> {
    // Inside quotes systemd still reads % and backslashes.
    let text = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    };
    let path = unit()?;
    fs::create_dir_all(path.parent().context("No systemd folder")?)?;
    fs::write(
        &path,
        format!(
            "[Unit]\nDescription=Runtrace Agent\n[Service]\nExecStart=\"{}\" --run \"{}\"\nRestart=on-failure\n\
             RestartSec=30\nUMask=0077\nNice=10\n[Install]\nWantedBy=default.target\n",
            text(target),
            text(config)
        ),
    )?;
    ensure!(
        systemctl(&["daemon-reload"])
            && systemctl(&["enable", UNIT])
            && systemctl(&["restart", UNIT]),
        "Could not start it with systemd. Run this yourself at login instead: \"{}\" --run \"{}\"",
        target.display(),
        config.display()
    );
    Ok(())
}

/// Passes MCP messages between this computer's agent and the hub. The hub decides what they may do.
pub fn mcp() -> Result<()> {
    let pair = load(&config()?)?;
    let http = http();
    let url = format!("{}/sync/v1/mcp", pair.url.trim_end_matches('/'));
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        ensure!(line.len() <= 1024 * 1024, "MCP input exceeds 1 MiB");
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = request.get("id") else {
            continue;
        };
        let answer = http
            .post(&url)
            .header("authorization", format!("Bearer {}", pair.token))
            .header("content-type", "application/json")
            .send(line.as_bytes())
            .and_then(|mut r| r.body_mut().read_json::<Value>())
            .unwrap_or_else(|error| {
                let message = match error {
                    ureq::Error::StatusCode(403) => {
                        "The hub does not let this computer query it. On the hub, run `runtrace device allow-mcp <name>`."
                    }
                    ureq::Error::StatusCode(401) => "The hub no longer accepts this computer.",
                    _ => "The Runtrace hub could not be reached.",
                };
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}})
            });
        let mut out = std::io::stdout().lock();
        writeln!(out, "{answer}")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_code_carries_name_address_and_token() {
        let token = "a".repeat(64);
        let code = format!(
            "rtc1-{token}-{}",
            hex::encode("my-mac\nhttps://hub.example:8443")
        );
        let (name, url, given) = parse(&format!(" {code}\n")).unwrap();
        assert_eq!(
            (name.as_str(), url.as_str()),
            ("my-mac", "https://hub.example:8443")
        );
        assert_eq!(given, token);
        assert!(parse("rtc1-x").is_err());
        assert!(parse(&code[1..]).is_err());
        assert!(parse(&format!("rtc1-{token}-{}", hex::encode("a\"b\nhttps://x"))).is_err());
    }

    #[test]
    fn an_old_status_is_pointed_out() {
        let line = |minutes: i64| {
            let at = chrono::Utc::now() - chrono::Duration::minutes(minutes);
            format!("{} synced\n{{}}\n", at.to_rfc3339())
        };
        assert!(!stale(&line(2)));
        assert!(stale(&line(60)));
        assert!(!stale("unreadable"));
    }

    #[cfg(unix)]
    #[test]
    fn settings_are_private_to_their_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        private(&path, "one").unwrap();
        private(&path, "two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    }
}
