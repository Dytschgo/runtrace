mod assets;
mod budget_api;
mod collector;
mod control;
mod devices;
mod host_load;
mod hosts;
mod integrations;
mod job_deadline;
mod mcp;
mod memory;
mod peers;
mod power_history;
mod queries;
mod quota_notify;
mod quota_sampler;
mod request_usage;
mod serve;
mod update;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use serve::{refresh_quota, serve};
use t3ui_core::{
    analytics::{self, Filter},
    config::Config,
    importer::{self, Options},
    storage::Store,
};
#[derive(Parser)]
#[command(
    name = "runtrace",
    version = update::VERSION,
    about = "Local analytics for coding agents, read from the history they keep on your computers."
)]
struct Cli {
    /// Settings file to use, instead of the one in your Runtrace folder.
    #[arg(long, global = true)]
    config: Option<std::path::PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Start Runtrace in the background (updating the database first) and print the dashboard address.
    Start {
        /// Open the dashboard in your browser once it is running.
        #[arg(long)]
        open: bool,
    },
    /// Stop the background service.
    Stop,
    /// Show whether Runtrace is running, its version, and where its settings, data and logs are.
    Status {
        /// Print one JSON object (state: running, stopped or port_in_use) for scripts and agents.
        #[arg(long)]
        json: bool,
    },
    /// Open the dashboard in your browser.
    Open,
    /// Install the latest release from GitHub, after a backup of the database.
    Update {
        /// Only report whether a newer version exists.
        #[arg(long)]
        check: bool,
        /// Install without asking.
        #[arg(long)]
        yes: bool,
        /// Start Runtrace after updating even if it was not running.
        #[arg(long)]
        restart: bool,
    },
    /// Start Runtrace when you log in (on), or stop doing so (off).
    Autostart { action: String },
    /// Connect other computers, whose small background agent sends their history here: device add <name>.
    Device {
        #[command(subcommand)]
        action: devices::Action,
    },
    /// Show several computers in one dashboard: share this one, or add others to pull from.
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    /// Create the archive folder and, for encrypted capture, the keychain key.
    Init,
    /// Check the database, the history sources, the keychain and the built-in dashboard.
    Doctor,
    /// Bring the database up to date, with progress. `start` does this by itself.
    Migrate {
        /// Temporary offline DuckDB budget in MB. The service keeps its configured budget.
        #[arg(long, value_parser = clap::value_parser!(u32).range(64..=8192))]
        memory_limit_mb: Option<u32>,
    },
    /// One-time import of token usage that exists only in T3's previous database and the agents' session logs.
    ImportSessionLogs {
        #[arg(long)]
        cache: String,
        #[arg(long)]
        old_db: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Reads the quota the coding agents recorded since last time, as the collector does on every sync.
    QuotaCollect,
    /// Refresh per-request billing evidence from local agent session logs.
    CollectRequestUsage,
    /// Send due native quota warnings from the latest stored readings.
    QuotaNotify {
        /// Suppress new warnings for this provider for 30 minutes.
        #[arg(long)]
        snooze: Option<String>,
    },
    /// One-time import from a Runtrace 1.x database.
    ImportLegacy {
        #[arg(long)]
        source: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Check that the T3 database can be read, without importing anything.
    ValidateSource {
        #[arg(long)]
        project: Option<String>,
    },
    #[command(hide = true)]
    Supervise,
    /// Run the dashboard and collector in this terminal (what `start` runs in the background).
    Serve,
    /// Run only the collector in this terminal, without the dashboard.
    Collect,
    /// Import T3 history once. Stop the service first.
    Import {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        repair: bool,
        #[arg(long, hide = true)]
        thread_limit: Option<usize>,
        /// Read a frozen, checkpointed SQLite copy with parallel readers and archive its initial history.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=16))]
        immutable_source_readers: Option<u16>,
        /// Offline import memory budget. Defaults to at most 128 MB, independently of serving.
        #[arg(long, value_parser = clap::value_parser!(u32).range(64..=8192))]
        memory_limit_mb: Option<u32>,
        /// Database workers for the offline import. The default loads with one worker.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=16))]
        threads: Option<u16>,
    },
    /// Serve analytics and budget tools over stdio: runtrace mcp serve.
    Mcp { action: String },
    /// Preview or install agent MCP registrations.
    Integrations {
        #[command(subcommand)]
        action: integrations::Action,
    },
    /// Database size and compression (stats), or compare with a stopped backup (verify --against).
    Storage {
        action: String,
        #[arg(long)]
        against: Option<String>,
    },
    /// Pause or resume reading new history: capture pause, capture resume.
    Capture { action: String },
    /// Set what one project keeps: project privacy <id> full_encrypted|redacted_only|metadata_only|disabled.
    Project {
        action: String,
        project_id: String,
        policy: String,
    },
    /// Delete stored history: purge thread <id>, purge project <id>, or purge before <date>.
    Purge { scope: String, id: String },
    /// Write up to 500 redacted records to a JSON file.
    Export {
        #[arg(long, default_value = "data/export.json")]
        output: String,
    },
    /// Snapshots of the database: archive run, archive verify, archive restore --path <dir>, archive compact.
    Archive {
        action: String,
        #[arg(long)]
        path: Option<String>,
    },
    /// Remove conversation text older than storage.content_retention_days now: retention run.
    Retention { action: String },
    /// Fills an empty database with the synthetic history the browser tests read, placed relative to --now. Not for real use.
    #[command(hide = true)]
    Fixture {
        #[arg(long)]
        now: String,
    },
}
#[derive(clap::Subcommand)]
enum SyncAction {
    /// Let another computer's Runtrace (the hub) read this computer's history, and print the command to run there.
    Share {
        /// Address and port to accept the hub on (default 0.0.0.0:4311). A Tailscale address keeps it on your tailnet.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Stop sharing this computer's history.
    Unshare,
    /// Pull another computer's history into this dashboard: sync add <name> <url> <token>, as `sync share` printed it.
    Add {
        name: String,
        url: String,
        token: String,
    },
    /// Stop pulling from a computer. What was already pulled stays.
    Remove { name: String },
    /// Show whether this computer shares, and how each added computer's pulls are going.
    Status,
}
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive("runtrace=warn".parse().expect("valid log directive"))
                .from_env_lossy(),
        )
        .init();
    let cli = Cli::parse();
    if let Command::Integrations { action } = cli.command {
        return integrations::run(action, cli.config.as_deref());
    }
    if let Some(pinned) = t3ui_core::config::fixture_env("NOW") {
        anyhow::ensure!(
            t3ui_core::storage::pinned_now().is_some(),
            "RUNTRACE_NOW must be an RFC 3339 instant, such as 2026-11-08T13:37:00Z, not {pinned:?}"
        );
    }
    let config_path = match &cli.config {
        Some(p) => p.clone(),
        None => t3ui_core::config::config_path()?,
    };
    // Absolute, so a service or updater started from here finds the same settings from any folder.
    let config_path = std::path::absolute(&config_path)?;
    let mut c = Config::load_from(&config_path)?;
    hosts::HostPolicy::new(&c.server)?;
    // These run beside a live service, which holds the database, so they never open it here.
    match &cli.command {
        Command::QuotaNotify {
            snooze: Some(provider),
        } => return quota_notify::snooze(&c, provider),
        Command::Supervise => return control::supervise(&c, &config_path),
        Command::Start { open } => return update::start(&c, &config_path, *open),
        Command::Stop => {
            println!(
                "{}",
                if control::stop(&c)? {
                    "Runtrace stopped."
                } else {
                    "Runtrace was not running."
                }
            );
            return Ok(());
        }
        Command::Status { json } => {
            control::status(&c, &config_path, *json);
            return Ok(());
        }
        Command::Open => return update::start(&c, &config_path, true),
        Command::Device { action } => return devices::run(action, &c, &config_path),
        Command::Sync { action } => {
            return match action {
                SyncAction::Share { listen } => {
                    peers::share_command(&c, &config_path, listen.clone())
                }
                SyncAction::Unshare => peers::unshare_command(&c, &config_path),
                SyncAction::Add { name, url, token } => {
                    peers::add_command(&c, &config_path, name, url, token)
                }
                SyncAction::Remove { name } => peers::remove_command(&c, &config_path, name),
                SyncAction::Status => peers::status_command(&c),
            };
        }
        Command::Autostart { action } => {
            anyhow::ensure!(
                action == "on" || action == "off",
                "Use `runtrace autostart on` or `runtrace autostart off`"
            );
            return control::autostart(action == "on", &config_path);
        }
        Command::Update {
            check,
            yes,
            restart,
        } => {
            let status = update::check(&c)?;
            if !status["available"].as_bool().unwrap_or(false) {
                println!(
                    "Runtrace {} is up to date (latest release: {}).",
                    update::VERSION,
                    status["latest"].as_str().unwrap_or("none")
                );
                return Ok(());
            }
            println!(
                "Runtrace {} is available (you have {}). {}",
                status["latest"].as_str().unwrap_or("?"),
                update::VERSION,
                status["url"].as_str().unwrap_or("")
            );
            if *check {
                return Ok(());
            }
            if !*yes {
                print!("Install it now? The database is backed up first. [y/N] ");
                std::io::Write::flush(&mut std::io::stdout())?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !answer.trim().eq_ignore_ascii_case("y") {
                    return Ok(());
                }
            }
            return update::apply(&c, &config_path, *restart);
        }
        _ => {}
    }
    if let Command::ValidateSource { ref project } = cli.command {
        println!("{}", importer::validate_source(&c, project.as_deref())?);
        return Ok(());
    }
    if let Command::Capture { ref action } = cli.command {
        anyhow::ensure!(
            ["pause", "resume"].contains(&action.as_str()),
            "Use capture pause or capture resume"
        );
        let path = importer::pause_path(&c);
        if action == "resume" {
            let _ = Store::open(&c);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if action == "pause" {
            std::fs::write(&path, b"paused")?;
        } else if path.exists() {
            std::fs::remove_file(path)?;
        }
        println!("Capture {action}");
        return Ok(());
    }
    if let Command::ImportSessionLogs {
        ref cache,
        ref old_db,
        dry_run: true,
    } = cli.command
    {
        println!(
            "{}",
            t3ui_core::session_logs::import(&c, None, cache, old_db)?
        );
        return Ok(());
    }
    if let Command::ImportLegacy {
        ref source,
        dry_run: true,
    } = cli.command
    {
        println!("{}", t3ui_core::legacy::import_v1(&c, None, source)?);
        return Ok(());
    }
    if matches!(cli.command, Command::Mcp { .. }) {
        return tokio::task::spawn_blocking(move || mcp::serve_remote(&c)).await?;
    }
    let opened = std::time::Instant::now();
    if let Command::Migrate {
        memory_limit_mb: Some(limit),
    } = &cli.command
    {
        c.storage.memory_limit_mb = *limit;
    }
    if let Command::Import {
        memory_limit_mb,
        verify,
        ..
    } = &cli.command
    {
        c.storage.memory_limit_mb = memory_limit_mb.unwrap_or_else(|| {
            let configured = c.storage.memory_limit_mb;
            if *verify {
                configured.min(128)
            } else if !std::path::Path::new(&c.storage.duckdb_path).exists() {
                configured.min(112)
            } else {
                // A populated store may need to replay its WAL and hold
                // identity indexes before the incremental import can start.
                configured
            }
        });
    }
    #[cfg(feature = "update-test-fixtures")]
    if matches!(cli.command, Command::Serve | Command::Fixture { .. }) {
        update::test_faults::before_open(&c)?;
    }
    let exclusive_import = c.storage.duckdb_path != ":memory:"
        && matches!(
            &cli.command,
            Command::Import {
                project: None,
                since: None,
                dry_run: false,
                verify: false,
                repair: false,
                thread_limit: None,
                ..
            }
        );
    let mut s = if exclusive_import {
        Store::open_frozen_import(&c)?
    } else if matches!(cli.command, Command::Serve | Command::Migrate { .. }) {
        Store::open_exclusive(&c)?
    } else {
        Store::open(&c)?
    };
    #[cfg(feature = "update-test-fixtures")]
    if matches!(cli.command, Command::Serve) {
        update::test_faults::after_open(&c, &s)?;
    }
    if matches!(cli.command, Command::Serve | Command::Migrate { .. }) {
        s.enable_analytics()?;
    }
    if let Command::Import { threads, .. } = &cli.command {
        let threads = threads.unwrap_or(1);
        s.conn.execute_batch(&format!(
            "SET threads={threads}; SET force_compression='uncompressed'; SET preserve_insertion_order=false"
        ))?;
    }
    match cli.command {
        Command::Supervise
        | Command::Start { .. }
        | Command::Stop
        | Command::Status { .. }
        | Command::Open
        | Command::Update { .. }
        | Command::Sync { .. }
        | Command::Device { .. }
        | Command::Autostart { .. } => unreachable!("handled above"),
        Command::Migrate { .. } => {
            s.conn
                .execute_batch("CHECKPOINT")
                .context("Checkpoint the upgraded database")?;
            println!(
                "Database is up to date ({:.1} s)",
                opened.elapsed().as_secs_f64()
            );
        }
        Command::Init => {
            std::fs::create_dir_all(&c.storage.archive_path)?;
            if c.capture.default_policy == "full_encrypted" {
                t3ui_core::privacy::key(true)?;
            }
            println!("Initialized. Policy: {}", c.capture.default_policy);
        }
        Command::ImportSessionLogs { cache, old_db, .. } => {
            println!(
                "{}",
                t3ui_core::session_logs::import(&c, Some(&s), &cache, &old_db)?
            );
        }
        Command::QuotaCollect => {
            println!("{}", refresh_quota(&c, &s)?);
        }
        Command::CollectRequestUsage => println!(
            "{}",
            json!({"request_records_read":t3ui_core::session_logs::collect_request_usage(&c, &s)?})
        ),
        Command::QuotaNotify { .. } => println!("{}", quota_notify::run(&c, &s)?),
        Command::ImportLegacy { source, .. } => {
            println!("{}", t3ui_core::legacy::import_v1(&c, Some(&s), &source)?);
        }
        Command::Doctor => println!(
            "{}",
            json!({"database":"writable","source_exists":std::path::Path::new(&c.source.sqlite_path).exists(),"transport":"sqlite_readonly","http_auth":"not configured","websocket":"not implemented","quota":if t3ui_core::quota_sources::t3_caches(&c.source.sqlite_path).is_some_and(|d| d.is_dir()) {"t3 usage cache, agent logs"} else {"agent logs"},"keychain":t3ui_core::privacy::key(false).is_ok(),"dashboard_built":std::path::Path::new("dashboard/dist/index.html").exists(),"clock_offset":"unavailable","mcp":"stdio implemented"})
        ),
        Command::Import {
            instance,
            project,
            since,
            dry_run,
            verify,
            repair,
            thread_limit,
            immutable_source_readers,
            threads,
            memory_limit_mb,
            ..
        } => {
            anyhow::ensure!(
                instance.as_ref().is_none_or(|i| i == &c.source.instance_id),
                "Instance not configured; use separate TOML source.instance_id/sqlite_path"
            );
            if verify {
                println!(
                    "{}",
                    analytics::query(&s, "data-quality", &Filter::default())?
                )
            } else {
                if memory_limit_mb.is_none()
                    && c.storage.memory_limit_mb > 112
                    && importer::initial_import_budget(&s)?
                {
                    s.conn.execute_batch("SET memory_limit='112MB'")?;
                    c.storage.memory_limit_mb = 112;
                }
                if let Some(ref d) = since {
                    Filter {
                        since: Some(d.clone()),
                        ..Default::default()
                    }
                    .validate()?;
                }
                let options = Options {
                    project,
                    since: if repair { Some(String::new()) } else { since },
                    dry_run,
                    thread_limit,
                    archive_batches: true,
                    immutable_source_readers,
                    idle_pacing: false,
                    collector_catch_up: false,
                    parallel_checkpoint: threads.is_none(),
                };
                let mut report = if exclusive_import {
                    importer::import_frozen(&c, &mut s, &options)?
                } else {
                    importer::import(&c, &s, &options)?
                };
                report["import_memory_limit_mb"] = json!(c.storage.memory_limit_mb);
                report["import_threads"] = json!(threads.unwrap_or(1));
                println!("{report}");
            }
        }
        Command::Collect => {
            let mut delay = c.source.poll_seconds;
            loop {
                match importer::collect_while(&c, &s, || true).and_then(|mut report| {
                    report["native"] = t3ui_core::native_import::collect(&c, &s, || true)?;
                    report["quota"] = refresh_quota(&c, &s)?;
                    report["storage_maintenance"] = t3ui_core::cold::maintain_due(&c, &s)?;
                    Ok(report)
                }) {
                    Ok(report) => {
                        tracing::info!(operation="collect",instance_id=c.source.instance_id,report=%report);
                        delay = c.source.poll_seconds
                    }
                    Err(error) => {
                        tracing::warn!(
                            operation = "collect",
                            error_category = importer::error_category(&error),
                            error = %t3ui_core::privacy::redact(&format!("{error:#}")).0,
                            retry_seconds = delay
                        );
                        delay = (delay * 2).min(3600)
                    }
                }
                tokio::select! {_=tokio::signal::ctrl_c()=>break,_=tokio::time::sleep(std::time::Duration::from_secs(delay))=>{}}
            }
        }
        Command::Serve => serve(c, s, config_path).await?,
        Command::Mcp { .. } => unreachable!(),
        Command::Integrations { .. } => unreachable!(),
        Command::ValidateSource { .. } => unreachable!(),
        Command::Storage { action, against } => {
            if action == "benchmark" {
                println!("{}", t3ui_core::compression::benchmark(&c, &s)?)
            } else if action == "verify" {
                let path = against.ok_or_else(|| {
                    anyhow::anyhow!("Use storage verify --against <stopped-DuckDB-backup>")
                })?;
                let quoted = path.replace('\'', "''");
                s.conn
                    .execute_batch(&format!("ATTACH '{quoted}' AS prior (READ_ONLY)"))?;
                let different =
                    t3ui_core::storage::verify_original_records(&s.conn, "prior.records")?;
                println!(
                    "{}",
                    json!({"different_original_rows":different,"comparison":"exact original columns and preserved physical order, 128-row sequential batches","unchanged":different==0})
                );
                anyhow::ensure!(different == 0, "Original captured data differs from backup");
            } else {
                anyhow::ensure!(action == "stats", "Use storage stats or storage benchmark");
                println!("{}", s.stats()?)
            }
        }
        Command::Capture { action } => {
            anyhow::ensure!(
                ["pause", "resume"].contains(&action.as_str()),
                "Use pause or resume"
            );
            s.set("paused", if action == "pause" { "true" } else { "false" })?;
            println!("Capture {action}");
        }
        Command::Project {
            action,
            project_id,
            policy,
        } => {
            anyhow::ensure!(
                action == "privacy"
                    && [
                        "full_encrypted",
                        "redacted_only",
                        "metadata_only",
                        "disabled"
                    ]
                    .contains(&policy.as_str()),
                "Use project privacy <id> <policy>"
            );
            s.set(&format!("privacy:{project_id}"), &policy)?;
            println!("Future capture policy updated; purge existing content separately");
        }
        Command::Purge { scope, id } => {
            s.purge(&scope, &id)?;
            println!("Purged with reimport tombstone. Remove old backups separately.");
        }
        Command::Export { output } => {
            std::fs::write(
                &output,
                serde_json::to_vec_pretty(&analytics::query(
                    &s,
                    "search",
                    &Filter {
                        limit: Some(500),
                        ..Default::default()
                    },
                )?)?,
            )?;
            println!("Exported at most 500 redacted records: {output}");
        }
        Command::Archive { action, path } => {
            if action == "restore" {
                println!("{}",t3ui_core::archive::restore(&s,std::path::Path::new(path.as_deref().ok_or_else(||anyhow::anyhow!("Use archive restore --path <snapshot-directory> with an empty target database"))?))?)
            } else if action == "compact" {
                println!("{}", t3ui_core::cold::compact(&c, &s)?)
            } else {
                println!("{}", t3ui_core::archive::run(&c, &s, &action)?)
            }
        }
        Command::Fixture { now } => {
            #[cfg(feature = "update-test-fixtures")]
            if update::test_faults::seed(&c, &s, &now)? {
                return Ok(());
            }
            println!(
                "{}",
                t3ui_core::fixture::build(&s, &c.source.instance_id, &now)?
            )
        }
        Command::Retention { action } => {
            anyhow::ensure!(action == "run", "Use retention run");
            t3ui_core::storage::retain_content(&s.conn, c.storage.content_retention_days)?;
            println!("Expired retained content; metadata kept");
        }
    }
    Ok(())
}
