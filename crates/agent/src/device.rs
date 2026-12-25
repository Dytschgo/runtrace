//! `connect`, `status`, `disconnect` and `mcp`: what a person runs on a computer whose history goes to a hub.
use crate::{
    Hello, Pair, background_command, hello, hello_http, integrations, mcp_http, mcp_protocol,
    privacy,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub const HELP: &str = "Runtrace agent: sends this computer's coding-agent history to your Runtrace hub.

  runtrace-agent connect [code]   connect with the code `runtrace device add` printed on the hub, or update in place
  runtrace-agent status           show the hub, the last sync, MCP status and what was found here
  runtrace-agent disconnect       stop, and remove the agent and its files from this computer
  runtrace-agent mcp              let this computer's agents query the hub (stdio MCP server)
  runtrace-agent mcp install      register Runtrace MCP in installed coding agents (--agent <name>, --dry-run)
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
    let hub = hello(&hello_http(Duration::from_secs(15)), &pair)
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
    println!("  MCP:     \"{program}\" mcp install");
    println!("  Remove:  \"{program}\" disconnect");
    if hub.mcp {
        println!("\nThis computer may query the hub. Checking installed coding agents...");
        let mut out = io::stdout().lock();
        if let Err(error) = register_agents(&target, None, true, &mut out) {
            println!("Could not register MCP automatically: {error:#}");
            println!("Run `\"{program}\" mcp install` to try again.");
        }
    } else {
        println!(
            "\nMCP is not allowed for \"{}\" on the hub yet. To enable it later, run `runtrace device allow-mcp {}` on the hub, then `\"{program}\" mcp install` here.",
            pair.name, pair.name
        );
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
    let program = installed_program()?;
    println!("Hub: {} (this computer is \"{}\")", pair.url, pair.name);
    let hub_mcp = match hello(&hello_http(Duration::from_secs(10)), &pair) {
        Ok(Hello { mcp, .. }) => {
            println!(
                "Hub accepts this computer. Querying it over MCP is {}.",
                if mcp { "allowed" } else { "not allowed" }
            );
            Some(mcp)
        }
        Err(error) => {
            println!("Hub: {}", privacy::redact(&format!("{error:#}")).0);
            None
        }
    };
    if let Ok(home) = integrations::user_home()
        && let Some(command) = program.to_str()
    {
        let registered: Vec<_> = integrations::Agent::ALL
            .into_iter()
            .filter(|agent| {
                let target = agent.target(&home, |key| std::env::var_os(key));
                integrations::is_registered(*agent, &target, command, &["mcp"])
            })
            .map(integrations::Agent::name)
            .collect();
        if !registered.is_empty() {
            println!("MCP registered in: {}", registered.join(", "));
        } else if hub_mcp == Some(true) {
            println!(
                "MCP is not registered in any coding agent yet. Run: \"{}\" mcp install",
                program.display()
            );
        } else if hub_mcp == Some(false) {
            println!(
                "To enable MCP, run `runtrace device allow-mcp {}` on the hub, then `\"{}\" mcp install` here.",
                pair.name,
                program.display()
            );
        }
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
    println!("Program: {}", program.display());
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
    unregister_agents(&std::path::absolute(root.join(PROGRAM))?);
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

/// Dispatches `runtrace-agent mcp` (stdio server) and `runtrace-agent mcp install [...]`.
pub fn mcp_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None => mcp(),
        Some("install") => mcp_install(&args[1..]),
        Some("-h" | "--help" | "help") => {
            print!("{MCP_HELP}");
            Ok(())
        }
        Some(other) => bail!("Unknown mcp subcommand {other:?}.\n\n{MCP_HELP}"),
    }
}

const MCP_HELP: &str = "Usage:
  runtrace-agent mcp                                        run the stdio MCP server
  runtrace-agent mcp install [--agent <name>] [--dry-run]   register Runtrace MCP in installed coding agents

Supported agents: claude, codex, gemini, antigravity, grok, muse
";

fn installed_program() -> Result<PathBuf> {
    let installed = root()?.join(PROGRAM);
    let path = if installed.exists() {
        installed
    } else {
        std::env::current_exe()?
    };
    Ok(std::path::absolute(path)?)
}

fn mcp_install(args: &[String]) -> Result<()> {
    let mut selected: Option<integrations::Agent> = None;
    let mut dry_run = false;
    let mut apply_flag = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-h" | "--help" => {
                print!("{MCP_HELP}");
                return Ok(());
            }
            "--dry-run" => dry_run = true,
            "--apply" => apply_flag = true,
            "--agent" => {
                index += 1;
                let value = args
                    .get(index)
                    .context("Expected an agent name after --agent")?;
                selected = Some(parse_agent(value)?);
            }
            _ if arg.starts_with("--agent=") => {
                let value = &arg["--agent=".len()..];
                selected = Some(parse_agent(value)?);
            }
            _ => bail!("Unknown option {arg:?}.\n\n{MCP_HELP}"),
        }
        index += 1;
    }
    ensure!(
        !(dry_run && apply_flag),
        "Cannot combine --dry-run and --apply"
    );
    let pair = load(&config()?)?;
    let program = installed_program()?;
    let mut out = io::stdout().lock();
    register_agents(&program, selected, !dry_run, &mut out)?;
    // Advisory check with a short timeout so registration never blocks on an offline hub.
    match hello(&hello_http(Duration::from_secs(2)), &pair) {
        Ok(Hello { mcp: false, .. }) => {
            writeln!(
                out,
                "Note: the hub does not allow MCP from \"{}\" yet. On the hub, run: runtrace device allow-mcp {}",
                pair.name, pair.name
            )?;
        }
        Err(_) => {
            writeln!(
                out,
                "Note: could not reach the hub right now to verify MCP permission. Run `runtrace-agent status` once online."
            )?;
        }
        Ok(Hello { mcp: true, .. }) => {}
    }
    Ok(())
}

fn parse_agent(name: &str) -> Result<integrations::Agent> {
    integrations::Agent::parse(name).with_context(|| {
        format!(
            "Unknown agent {name:?}. Choose one of: claude, codex, gemini, antigravity, grok, muse."
        )
    })
}

fn register_agents(
    program: &Path,
    selected: Option<integrations::Agent>,
    apply: bool,
    out: &mut impl Write,
) -> Result<()> {
    let home = integrations::user_home()?;
    register_agents_in_home(
        &home,
        |key| std::env::var_os(key),
        program,
        selected,
        apply,
        out,
    )
}

/// The program is about to go, so a coding agent that still named it would report a broken server.
fn unregister_agents(program: &Path) {
    let (Ok(home), Some(command)) = (integrations::user_home(), program.to_str()) else {
        return;
    };
    for agent in integrations::Agent::ALL {
        let target = agent.target(&home, |key| std::env::var_os(key));
        if !integrations::is_registered(agent, &target, command, &["mcp"]) {
            continue;
        }
        match integrations::remove(agent, &target, command, &["mcp"]) {
            Ok(_) => println!("Removed Runtrace MCP from {}.", agent.name()),
            Err(error) => println!(
                "Could not remove Runtrace MCP from {}: {error:#}. Remove `runtrace` from {} yourself.",
                agent.name(),
                target.display()
            ),
        }
    }
}

fn register_agents_in_home(
    home: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    program: &Path,
    selected: Option<integrations::Agent>,
    apply: bool,
    out: &mut impl Write,
) -> Result<()> {
    let command = program
        .to_str()
        .context("Runtrace agent executable path is not UTF-8")?;
    let mcp_args = ["mcp"];
    if let Some(agent) = selected {
        let target = agent.target(home, &env);
        let outcome = integrations::install(agent, &target, command, &mcp_args, apply, out)?;
        if apply && outcome == integrations::Outcome::Registered {
            writeln!(
                out,
                "Restart {} to load the Runtrace MCP server.",
                agent.name()
            )?;
        }
        return Ok(());
    }

    let mut installed_any = false;
    let mut registered = 0usize;
    let mut already = 0usize;
    let mut previewed = 0usize;
    let mut skipped_missing = Vec::new();
    let mut failed = 0usize;

    for agent in integrations::Agent::ALL {
        if !agent.is_installed(home, &env) {
            skipped_missing.push(agent.name());
            continue;
        }
        installed_any = true;
        let target = agent.target(home, &env);
        match integrations::install(agent, &target, command, &mcp_args, apply, out) {
            Ok(integrations::Outcome::Registered) => registered += 1,
            Ok(integrations::Outcome::AlreadyRegistered) => already += 1,
            Ok(integrations::Outcome::Previewed) => previewed += 1,
            Err(error) => {
                failed += 1;
                writeln!(
                    out,
                    "Skipped {} ({}): {error:#}",
                    agent.name(),
                    target.display()
                )?;
            }
        }
    }

    if !skipped_missing.is_empty() {
        writeln!(
            out,
            "Not installed (skipped): {}",
            skipped_missing.join(", ")
        )?;
    }
    if !installed_any {
        writeln!(
            out,
            "No supported coding agents were found (claude, codex, gemini, antigravity, grok, muse). Pass --agent <name> to write one anyway."
        )?;
        return Ok(());
    }
    if apply && registered > 0 {
        writeln!(
            out,
            "Restart your coding agents to load the Runtrace MCP server."
        )?;
    }
    ensure!(
        failed == 0 || registered > 0 || already > 0 || previewed > 0,
        "Could not register Runtrace MCP in any installed coding agent."
    );
    Ok(())
}

/// Passes MCP messages between this computer's agent and the hub. Protocol and discovery methods are answered locally
/// so startup never blocks on the network; tool calls and resource reads go over a pooled HTTPS client to the hub.
pub fn mcp() -> Result<()> {
    let pair = load(&config()?)?;
    let http = mcp_http();
    let stdin = io::stdin();
    let stdout = io::stdout();
    mcp_stdio(&pair, &http, stdin.lock(), stdout.lock())
}

fn mcp_stdio(
    pair: &Pair,
    http: &ureq::Agent,
    input: impl BufRead,
    mut out: impl Write,
) -> Result<()> {
    let base = pair.url.trim_end_matches('/');
    let url = format!("{base}/sync/v1/mcp");
    let live_url = format!("{base}/health/live");
    let mut warmed = false;
    for line in input.lines() {
        let line = line?;
        ensure!(line.len() <= 1024 * 1024, "MCP input exceeds 1 MiB");
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = request.get("id") else {
            continue;
        };
        let method = request["method"].as_str().unwrap_or("");
        let answer = if let Some(local) = mcp_protocol::local_reply(&request) {
            mcp_protocol::envelope(id, local)
        } else {
            forward_mcp(http, &url, pair, &request, id, &line)
        };
        writeln!(out, "{answer}")?;
        out.flush()?;
        if method == "initialize" && !warmed {
            warmed = true;
            warm_connection(http.clone(), live_url.clone());
        }
    }
    Ok(())
}

/// Opens and pools a keep-alive HTTPS connection to the hub right after `initialize`, without blocking startup.
fn warm_connection(http: ureq::Agent, live_url: String) {
    let _ = std::thread::Builder::new()
        .name("mcp-warm".into())
        .spawn(move || {
            if let Ok(mut response) = http
                .get(&live_url)
                .config()
                .timeout_global(Some(Duration::from_secs(3)))
                .build()
                .call()
            {
                let _ = response.body_mut().with_config().limit(4096).read_to_vec();
            }
        });
}

fn forward_mcp(
    http: &ureq::Agent,
    url: &str,
    pair: &Pair,
    request: &Value,
    id: &Value,
    line: &str,
) -> Value {
    let reply = http
        .post(url)
        .header("authorization", format!("Bearer {}", pair.token))
        .header("content-type", "application/json")
        .send(line.as_bytes());
    let mut response = match reply {
        Ok(response) => response,
        Err(ureq::Error::Timeout(_)) => {
            return mcp_error(
                request,
                id,
                "Timed out waiting for the Runtrace hub. Check that the hub is awake, Tailscale is connected (`tailscale status`), and Runtrace is running on the hub.",
            );
        }
        Err(_) => {
            return mcp_error(
                request,
                id,
                "Could not reach the Runtrace hub. Check that the hub is online, Tailscale is connected (`tailscale status`), and Runtrace is running on the hub (`runtrace-agent status` here shows more).",
            );
        }
    };
    let status = response.status().as_u16();
    let body = match response
        .body_mut()
        .with_config()
        .limit(16 * 1024 * 1024)
        .read_to_string()
    {
        Ok(body) => body,
        Err(_) => {
            return mcp_error(
                request,
                id,
                "The Runtrace hub closed the connection before finishing its response. Try again or check `runtrace status` on the hub.",
            );
        }
    };
    match status {
        200 => serde_json::from_str::<Value>(&body).unwrap_or_else(|_| {
            mcp_error(
                request,
                id,
                "The Runtrace hub returned a response that was not valid JSON. Check that the hub address points to Runtrace and update the hub if needed.",
            )
        }),
        403 => {
            let invalid_host = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"]["code"].as_str().map(|code| code == "invalid_host"))
                .unwrap_or(false);
            let message = if invalid_host {
                format!(
                    "The Runtrace hub refused this address (invalid_host). On the hub, run `runtrace device add {} --url <hub-url> --renew` and reconnect this computer.",
                    pair.name
                )
            } else {
                format!(
                    "The hub does not allow MCP queries from \"{}\". On the hub, run `runtrace device allow-mcp {}` (or enable MCP for it in Settings > Connected computers).",
                    pair.name, pair.name
                )
            };
            mcp_error(request, id, &message)
        }
        401 => mcp_error(
            request,
            id,
            &format!(
                "The hub no longer accepts this computer (\"{}\"). On the hub, run `runtrace device add {} --renew`, then reconnect this computer.",
                pair.name, pair.name
            ),
        ),
        404 | 405 => mcp_error(
            request,
            id,
            &format!(
                "The Runtrace hub does not support remote MCP (HTTP {status}). Update Runtrace on the hub (`runtrace update`) and make sure its HTTPS proxy forwards `/sync/v1/`."
            ),
        ),
        502..=504 => mcp_error(
            request,
            id,
            &format!(
                "The Runtrace hub service is unavailable (HTTP {status}). Check that Runtrace is running on the hub (`runtrace status` / `runtrace start`)."
            ),
        ),
        _ => mcp_error(
            request,
            id,
            &format!(
                "The Runtrace hub returned an unexpected response (HTTP {status}). Check `runtrace status` and the hub log."
            ),
        ),
    }
}

fn mcp_error(request: &Value, id: &Value, message: &str) -> Value {
    if request["method"].as_str() == Some("tools/call") {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{"type": "text", "text": message}],
                "isError": true
            }
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32000, "message": message}
        })
    }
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

    fn test_pair(url: String) -> Pair {
        Pair {
            name: "workstation".into(),
            display_name: "workstation".into(),
            url,
            token: "a".repeat(64),
            sqlite_path: None,
            policy: None,
            exclude_projects: vec![],
            native: false,
            history_home: None,
        }
    }

    fn run_mcp_lines(pair: &Pair, http: &ureq::Agent, requests: &[Value]) -> Vec<Value> {
        let mut input = String::new();
        for req in requests {
            input.push_str(&req.to_string());
            input.push('\n');
        }
        let mut out = Vec::new();
        mcp_stdio(pair, http, io::Cursor::new(input), &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn mcp_startup_and_discovery_do_not_wait_on_network() {
        // Bind a listener that accepts connections and never replies, simulating a stalled hub.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = std::thread::spawn(move || {
            let mut held = Vec::new();
            let _ = listener.set_nonblocking(true);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if let Ok((stream, _)) = listener.accept() {
                    held.push(stream);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(held);
        });
        let pair = test_pair(format!("http://127.0.0.1:{port}"));
        let started = std::time::Instant::now();
        let replies = run_mcp_lines(
            &pair,
            &mcp_http(),
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
                json!({"jsonrpc":"2.0","id":3,"method":"ping"}),
                json!({"jsonrpc":"2.0","id":4,"method":"resources/list"}),
                json!({"jsonrpc":"2.0","id":5,"method":"resources/templates/list"}),
                json!({"jsonrpc":"2.0","id":6,"method":"prompts/list"}),
                json!({"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"analyse-my-day"}}),
            ],
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "startup/discovery waited on network: {:?}",
            started.elapsed()
        );
        assert_eq!(replies.len(), 7);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 26);
        assert_eq!(replies[2]["result"], json!({}));
        assert_eq!(
            replies[3]["result"]["resources"].as_array().unwrap().len(),
            5
        );
        assert_eq!(
            replies[4]["result"]["resourceTemplates"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(replies[5]["result"]["prompts"].as_array().unwrap().len(), 8);
        assert!(replies[6]["result"]["messages"].is_array());
        drop(hold);
    }

    #[test]
    fn mcp_unreachable_hub_fails_fast_with_clear_message() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let pair = test_pair(format!("http://127.0.0.1:{port}"));
        let started = std::time::Instant::now();
        let replies = run_mcp_lines(
            &pair,
            &mcp_http(),
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"usage_by_machine","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"t3analytics://overview"}}),
            ],
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(replies[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 26);
        assert_eq!(replies[2]["result"]["isError"], true);
        let tool_err = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            tool_err.contains("Could not reach the Runtrace hub"),
            "{tool_err}"
        );
        assert!(tool_err.contains("tailscale status"), "{tool_err}");
        assert!(
            replies[3]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Could not reach the Runtrace hub")
        );
    }

    fn spawn_mock_hub(
        handler: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
    ) -> (
        u16,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<(usize, usize)>,
    ) {
        use std::io::Read;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut connections = 0usize;
            let mut mcp_requests = 0usize;
            while !stop_flag.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                connections += 1;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                loop {
                    let mut header_bytes = Vec::new();
                    let mut buf = [0u8; 1];
                    let mut ok = true;
                    while !header_bytes.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut buf) {
                            Ok(1) => header_bytes.push(buf[0]),
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok || header_bytes.is_empty() {
                        break;
                    }
                    let header_text = String::from_utf8_lossy(&header_bytes);
                    let mut lines = header_text.lines();
                    let request_line = lines.next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let mut content_len = 0usize;
                    let mut auth = String::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization") {
                                auth = v.trim().to_string();
                            }
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 && stream.read_exact(&mut body).is_err() {
                        break;
                    }
                    let (status, resp_body) = if path == "/health/live" {
                        (200, r#"{"status":"live"}"#.into())
                    } else {
                        mcp_requests += 1;
                        handler(method, path, &auth)
                    };
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    if stream.write_all(response.as_bytes()).is_err() {
                        break;
                    }
                }
            }
            (connections, mcp_requests)
        });
        (port, stop, handle)
    }

    #[test]
    fn mcp_refused_revoked_old_and_unavailable_hub_return_clear_guidance() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = step.clone();
        let (port, stop, handle) =
            spawn_mock_hub(
                move |_, _, _| match step_ref.fetch_add(1, Ordering::SeqCst) {
                    0 => (403, String::new()),
                    1 => (403, r#"{"error":{"code":"invalid_host"}}"#.into()),
                    2 => (401, String::new()),
                    3 => (404, String::new()),
                    4 => (405, String::new()),
                    _ => (503, String::new()),
                },
            );
        let pair = test_pair(format!("http://127.0.0.1:{port}"));
        let call = |id: u64| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"usage_by_machine","arguments":{}}});
        let replies = run_mcp_lines(
            &pair,
            &mcp_http(),
            &[call(1), call(2), call(3), call(4), call(5), call(6)],
        );
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();

        let text = |idx: usize| -> &str {
            assert_eq!(replies[idx]["result"]["isError"], true);
            replies[idx]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
        };
        assert!(text(0).contains("runtrace device allow-mcp workstation"));
        assert!(text(1).contains("invalid_host"));
        assert!(text(2).contains("runtrace device add workstation --renew"));
        assert!(text(3).contains("runtrace update"));
        assert!(text(4).contains("runtrace update"));
        assert!(text(5).contains("runtrace status"));
    }

    #[test]
    fn mcp_normal_session_reuses_http_connection() {
        use std::sync::atomic::Ordering;
        let expected_auth = format!("Bearer {}", "a".repeat(64));
        let (port, stop, handle) = spawn_mock_hub(move |method, path, auth| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/sync/v1/mcp");
            assert_eq!(auth, expected_auth);
            (
                200,
                json!({"jsonrpc":"2.0","id":99,"result":{"content":[{"type":"text","text":"ok"}],"isError":false}}).to_string(),
            )
        });
        let pair = test_pair(format!("http://127.0.0.1:{port}"));
        let http = mcp_http();
        let replies = run_mcp_lines(
            &pair,
            &http,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"storage_statistics","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"usage_by_machine","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"analytics_overview","arguments":{}}}),
            ],
        );
        stop.store(true, Ordering::Relaxed);
        let (connections, mcp_requests) = handle.join().unwrap();
        assert_eq!(replies.len(), 3);
        assert_eq!(mcp_requests, 3);
        assert_eq!(connections, 1, "expected pooled HTTP keep-alive reuse");
        for reply in &replies {
            assert_eq!(reply["result"]["isError"], false);
            assert_eq!(reply["result"]["content"][0]["text"], "ok");
        }
    }

    #[test]
    fn register_agents_handles_installed_absent_repeats_conflicts_and_dry_run() {
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join(PROGRAM);
        fs::write(&program, b"stub").unwrap();
        let command = program.to_str().unwrap();

        // Install Claude (with existing settings), Codex (with comments), and Antigravity (empty file).
        // Leave Gemini, Grok and Muse absent.
        let claude = home.path().join(".claude.json");
        fs::write(&claude, r#"{"existingKey":"keep-me"}"#).unwrap();
        let codex = home.path().join(".codex/config.toml");
        fs::create_dir_all(codex.parent().unwrap()).unwrap();
        fs::write(&codex, "# user comment\nmodel = \"gpt-5\"\n").unwrap();
        let antigravity = home.path().join(".gemini/config/mcp_config.json");
        fs::create_dir_all(antigravity.parent().unwrap()).unwrap();
        fs::write(&antigravity, "").unwrap();

        // Dry run writes nothing and never leaks existing settings.
        let mut preview = Vec::new();
        register_agents_in_home(home.path(), |_| None, &program, None, false, &mut preview)
            .unwrap();
        let preview_text = String::from_utf8(preview).unwrap();
        assert!(!preview_text.contains("keep-me"));
        assert!(preview_text.contains("Not installed (skipped): gemini, grok, muse"));
        assert_eq!(
            fs::read_to_string(&claude).unwrap(),
            r#"{"existingKey":"keep-me"}"#
        );
        assert!(!home.path().join(".grok").exists());
        assert!(!home.path().join(".config/muse").exists());

        // Apply registers installed agents and preserves existing settings & comments.
        let mut applied_out = Vec::new();
        register_agents_in_home(
            home.path(),
            |_| None,
            &program,
            None,
            true,
            &mut applied_out,
        )
        .unwrap();
        assert!(integrations::is_registered(
            integrations::Agent::Claude,
            &claude,
            command,
            &["mcp"]
        ));
        assert!(integrations::is_registered(
            integrations::Agent::Codex,
            &codex,
            command,
            &["mcp"]
        ));
        assert!(integrations::is_registered(
            integrations::Agent::Antigravity,
            &antigravity,
            command,
            &["mcp"]
        ));
        let claude_after = fs::read_to_string(&claude).unwrap();
        assert!(claude_after.contains("keep-me"));
        let codex_after = fs::read_to_string(&codex).unwrap();
        assert!(codex_after.contains("# user comment"));
        assert!(codex_after.contains("model = \"gpt-5\""));
        assert!(!home.path().join(".gemini/settings.json").exists());
        assert!(!home.path().join(".grok").exists());
        assert!(!home.path().join(".config/muse").exists());

        // Repeat is harmless and idempotent.
        let mut repeat_out = Vec::new();
        register_agents_in_home(home.path(), |_| None, &program, None, true, &mut repeat_out)
            .unwrap();
        let repeat_text = String::from_utf8(repeat_out).unwrap();
        assert!(repeat_text.contains("already registered"));
        assert_eq!(fs::read_to_string(&claude).unwrap(), claude_after);
        assert_eq!(fs::read_to_string(&codex).unwrap(), codex_after);

        // Conflicting Claude entry is left untouched while other installed agents still pass.
        fs::write(
            &claude,
            r#"{"existingKey":"keep-me","mcpServers":{"runtrace":{"command":"other","args":["mcp"],"type":"stdio"}}}"#,
        )
        .unwrap();
        let mut conflict_out = Vec::new();
        register_agents_in_home(
            home.path(),
            |_| None,
            &program,
            None,
            true,
            &mut conflict_out,
        )
        .unwrap();
        let conflict_text = String::from_utf8(conflict_out).unwrap();
        assert!(conflict_text.contains("Skipped claude"));
        assert!(fs::read_to_string(&claude).unwrap().contains("other"));

        // Explicit --agent installs even when the program was not detected yet.
        let mut explicit_out = Vec::new();
        register_agents_in_home(
            home.path(),
            |_| None,
            &program,
            Some(integrations::Agent::Grok),
            true,
            &mut explicit_out,
        )
        .unwrap();
        let grok = home.path().join(".grok/config.toml");
        assert!(integrations::is_registered(
            integrations::Agent::Grok,
            &grok,
            command,
            &["mcp"]
        ));
    }
}
