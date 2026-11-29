mod assets;
mod budget_api;
mod collector;
mod control;
mod host_load;
mod hosts;
mod mcp;
mod peers;
mod power_history;
mod queries;
mod quota_notify;
mod quota_sampler;
mod update;
use anyhow::Result;
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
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
    about = "Local analytics for coding agents, read from T3 Code history."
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
    /// Show several computers in one dashboard: share this one, or add others to pull from.
    Sync {
        #[command(subcommand)]
        action: SyncAction,
    },
    /// Create the archive folder and, for encrypted capture, the keychain key.
    Init,
    /// Check the database, the T3 source, the keychain and the built-in dashboard.
    Doctor,
    /// Bring the database up to date, with progress. `start` does this by itself.
    Migrate,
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
    QuotaNotify,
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
        /// Database workers for the offline import.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=16))]
        threads: u16,
    },
    /// Serve analytics and budget tools over stdio: runtrace mcp serve.
    Mcp { action: String },
    /// Database size and compression (stats), or compare with a stopped backup (verify --against).
    Storage {
        action: String,
        #[arg(long)]
        against: Option<String>,
    },
    /// Pause or resume reading new T3 history: capture pause, capture resume.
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
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let cli = Cli::parse();
    if let Some(pinned) = t3ui_core::config::env("NOW") {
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
    if let Command::Import {
        memory_limit_mb,
        verify,
        ..
    } = &cli.command
    {
        let default_limit = if *verify { 128 } else { 112 };
        c.storage.memory_limit_mb =
            memory_limit_mb.unwrap_or(c.storage.memory_limit_mb.min(default_limit));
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
    } else {
        Store::open(&c)?
    };
    #[cfg(feature = "update-test-fixtures")]
    if matches!(cli.command, Command::Serve) {
        update::test_faults::after_open(&s)?;
    }
    if matches!(cli.command, Command::Serve | Command::Migrate) {
        s.enable_analytics()?;
    }
    if let Command::Import { threads, .. } = &cli.command {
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
        | Command::Autostart { .. } => unreachable!("handled above"),
        Command::Migrate => println!(
            "Database is up to date ({:.1} s)",
            opened.elapsed().as_secs_f64()
        ),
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
        Command::QuotaNotify => println!("{}", quota_notify::run(&c, &s)?),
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
                };
                let mut report = if exclusive_import {
                    importer::import_frozen(&c, &mut s, &options)?
                } else {
                    importer::import(&c, &s, &options)?
                };
                report["import_memory_limit_mb"] = json!(c.storage.memory_limit_mb);
                report["import_threads"] = json!(threads);
                println!("{report}");
            }
        }
        Command::Collect => {
            let mut delay = c.source.poll_seconds;
            loop {
                match importer::collect_while(&c, &s, || true).and_then(|mut report| {
                    report["quota"] = refresh_quota(&c, &s)?;
                    report["storage_maintenance"] = t3ui_core::cold::maintain_due(&c, &s)?;
                    Ok(report)
                }) {
                    Ok(report) => {
                        tracing::info!(operation="collect",instance_id=c.source.instance_id,report=%report);
                        delay = c.source.poll_seconds
                    }
                    Err(_) => {
                        tracing::warn!(
                            operation = "collect",
                            error_category = "source_sync_failed",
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
type Shared = Arc<queries::Queries>;
async fn serve(c: Config, s: Store, config_path: std::path::PathBuf) -> Result<()> {
    serve_with_quota_refresh(c, s, config_path, refresh_quota).await
}

async fn serve_with_quota_refresh<F>(
    c: Config,
    s: Store,
    config_path: std::path::PathBuf,
    refresh: F,
) -> Result<()>
where
    F: Fn(&Config, &Store) -> Result<Value> + Send + Sync + 'static,
{
    use axum::{Router, routing::get};
    let addr = format!("{}:{}", c.server.host, c.server.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    // The collector's state lives in one typed value; see collector.rs for its states and transitions.
    let status = Arc::new(Mutex::new(collector::CollectorStatus::initial(
        c.source.collect_on_serve,
    )));
    let ready_status = status.clone();
    let collector_poll_seconds = c.source.poll_seconds;
    let storage_identity = c.storage_identity()?;
    let (quota_status, _quota_task) = quota_sampler::spawn(c.clone(), s.try_clone()?, refresh);
    // Other computers: pulls from added peers, and the listener a hub reads this computer from.
    let peer_status = peers::spawn_pulls(&c, s.try_clone()?);
    let sync_health = {
        let peer_status = peer_status.clone();
        let sharing = c.sync.share.then(|| c.sync.listen.clone());
        move || json!({"sharing": sharing, "peers": &*peer_status.lock().unwrap()})
    };
    if c.sync.share {
        let share_config = c.clone();
        let share_store = s.try_clone()?;
        tokio::spawn(async move {
            if let Err(error) = peers::share(&share_config, share_store).await {
                tracing::error!(operation = "sync_share", error = %error);
            }
        });
    }
    if c.source.collect_on_serve {
        // A spare connection, so a crashed import round can be retried with a fresh writer instead of ending collection.
        let spare = s.try_clone()?;
        let writer = s.try_clone()?;
        let collect_config = c.clone();
        tokio::spawn(async move {
            use collector::Event;
            let mut writer = writer;
            let mut delay = collect_config.source.poll_seconds;
            let poll = collect_config.source.poll_seconds;
            let backoff = |d: u64| (d * 2).min(3600);
            loop {
                let config = collect_config.clone();
                let started = std::time::Instant::now();
                let result = tokio::task::spawn_blocking(move || {
                    let report = collector::run_round(&config, &writer, |sample_cpu| {
                        host_load::busy(&config.source.background, sample_cpu)
                    });
                    (writer, report)
                })
                .await;
                let event = match result {
                    Ok((returned, report)) => {
                        writer = returned;
                        match report {
                            Ok(collector::Round::Finished(report)) => {
                                delay = poll;
                                Event::Synced {
                                    report,
                                    duration_ms: started.elapsed().as_millis(),
                                    at: t3ui_core::storage::now(),
                                }
                            }
                            Ok(collector::Round::Deferred(reason)) => {
                                delay = poll;
                                Event::Deferred {
                                    reason,
                                    retry_seconds: delay,
                                }
                            }
                            // The wait is lengthened first, so the reported retry time is the one that follows.
                            Err(_) => {
                                delay = backoff(delay);
                                Event::SyncFailed {
                                    retry_seconds: delay,
                                }
                            }
                        }
                    }
                    Err(error) => {
                        tracing::error!(operation = "collect", error = %error, "The import task crashed; retrying with a fresh connection");
                        match spare.try_clone() {
                            Ok(fresh) => {
                                writer = fresh;
                                delay = backoff(delay);
                                Event::TaskCrashed {
                                    retry_seconds: delay,
                                }
                            }
                            Err(_) => {
                                let mut st = status.lock().unwrap();
                                *st = st.after(Event::CannotContinue);
                                break;
                            }
                        }
                    }
                };
                {
                    let mut st = status.lock().unwrap();
                    *st = st.after(event);
                }
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            }
        });
    }
    // Whether a newer release exists, checked shortly after starting and then once a day. Nothing installs on its own.
    // The update side's state lives in one typed value; see update::UpdateStatus for its states and transitions.
    let update_status = Arc::new(Mutex::new(update::UpdateStatus::new(c.update.check)));
    if c.update.check {
        let status = update_status.clone();
        let cfg = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            loop {
                let cfg2 = cfg.clone();
                let result = tokio::task::spawn_blocking(move || update::check(&cfg2)).await;
                // A failed check (offline, or GitHub unreachable) is tried again within the hour, not the next day.
                let result = result.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                let ok = result.is_ok();
                status
                    .lock()
                    .unwrap()
                    .checked(result, t3ui_core::storage::now());
                let wait = if ok { 24 * 3600 } else { 3600 };
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
        });
    }
    let read_status = update_status.clone();
    let report_config = c.clone();
    let apply_config = c.clone();
    let apply_path = config_path.clone();
    let port = c.server.port;
    let budgets = budget_api::routes(s.try_clone()?, &c)?;
    let app = Router::new()
        .route(
            "/api/v1/update",
            get(move || {
                let status = read_status.clone();
                let cfg = report_config.clone();
                async move {
                    let mut report = status.lock().unwrap().report();
                    report["installation"] = update::installation_report(&cfg);
                    axum::Json(report)
                }
            }),
        )
        .route(
            "/api/v1/update/apply",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let cfg = apply_config.clone();
                let path = apply_path.clone();
                let status = update_status.clone();
                async move {
                    use axum::http::StatusCode;
                    // Only this computer's own dashboard may ask. A web page elsewhere cannot set this header without the
                    // service agreeing to it first, and it never does, so a click on another site cannot start an update.
                    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
                    let local = |h: &str| [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].iter().any(|x| h == x);
                    let origin_ok = header("origin").is_empty() || header("origin").strip_prefix("http://").is_some_and(local);
                    if header("x-runtrace-action") != "update" || !local(header("host")) || !origin_ok {
                        return (StatusCode::FORBIDDEN, axum::Json(json!({"error":{"code":"forbidden","message":"Updates can only be started from this computer's dashboard"}})));
                    }
                    // Held across the check and the start, so two requests cannot both start an updater.
                    let mut st = status.lock().unwrap();
                    match st.may_apply() {
                        Err(update::ApplyRefused::AlreadyRunning) => return (StatusCode::CONFLICT, axum::Json(json!({"error":{"code":"update_running","message":"An update is already running"}}))),
                        Err(update::ApplyRefused::NothingNewer) => return (StatusCode::CONFLICT, axum::Json(json!({"error":{"code":"no_update","message":"No newer version is known"}}))),
                        Ok(()) => {}
                    }
                    match update::spawn_apply(&cfg, &path) {
                        Ok((child, log)) => {
                            st.applying(child, log);
                            (StatusCode::ACCEPTED, axum::Json(json!({"started":true})))
                        }
                        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error":{"code":"update_failed","message":e.to_string()}}))),
                    }
                }
            }),
        )
        .route(
            "/health/live",
            get(|| async { axum::Json(json!({"status":"live"})) }),
        )
        .route(
            "/health/ready",
            get(move || {
                let status = ready_status.clone();
                let identity = storage_identity.clone();
                let quota_status = quota_status.clone();
                let sync = sync_health();
                async move {
                    let body = json!({"ready":true,"version":update::VERSION,"pid":std::process::id(),"storage_identity":identity,"poll_seconds":collector_poll_seconds,"collector":status.lock().unwrap().to_json(),"quota_sampler":&*quota_status.lock().unwrap(),"sync":sync});
                    #[cfg(feature = "update-test-fixtures")]
                    let (http, body) = update::test_faults::readiness(body).await;
                    #[cfg(not(feature = "update-test-fixtures"))]
                    let http = axum::http::StatusCode::OK;
                    (http, axum::Json(body))
                }
            }),
        )
        .route("/api/v1/{*path}", get(api))
        .with_state(Arc::new(queries::Queries::new(s)?))
        .merge(budgets)
        ;
    // The dashboard built into the program; a build without one serves the folder in the settings instead.
    let app = if assets::embedded() {
        app.fallback(assets::serve)
    } else {
        app.fallback_service(
            tower_http::services::ServeDir::new(&c.dashboard.assets_path).not_found_service(
                tower_http::services::ServeFile::new(
                    std::path::Path::new(&c.dashboard.assets_path).join("index.html"),
                ),
            ),
        )
    };
    let host_policy = Arc::new(hosts::HostPolicy::new(&c.server)?);
    let app = app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let policy = host_policy.clone();
            async move {
                use axum::response::IntoResponse;
                if let Err(code) = policy.check(request.headers()) {
                    return (
                        axum::http::StatusCode::FORBIDDEN,
                        axum::Json(json!({"error":{"code":code}})),
                    )
                        .into_response();
                }
                next.run(request).await
            }
        },
    ));
    println!("Runtrace {} http://{addr}", update::VERSION);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            #[cfg(unix)]
            {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("signal handler");
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn refresh_quota(c: &Config, s: &Store) -> Result<Value> {
    power_history::refresh(s)?;
    let caches = t3ui_core::quota_sources::t3_caches(&c.source.sqlite_path);
    if c.quota.checks
        && let Err(error) = t3ui_core::quota_checks::run_due(s, caches.as_deref())
    {
        tracing::warn!(operation="quota_checks",error=%error);
    }
    let mut report = t3ui_core::quota_sources::collect(s, caches.as_deref())?;
    report["notifications"] = quota_notify::run(c, s)?;
    Ok(report)
}
async fn api(
    axum::extract::State(s): axum::extract::State<Shared>,
    axum::extract::Path(path): axum::extract::Path<String>,
    query: Result<axum::extract::Query<Filter>, axum::extract::rejection::QueryRejection>,
) -> axum::response::Response {
    use axum::{
        http::{StatusCode, header},
        response::IntoResponse,
    };
    let mut f = match query {
        Ok(axum::extract::Query(f)) => f,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(
                    json!({"error":{"code":"invalid_filters","message":"Unknown filter or invalid parameter value"}}),
                ),
            ).into_response();
        }
    };
    if let Err(error) = f.validate() {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error":{"code":"invalid_filters","message":error.to_string()}})),
        )
            .into_response();
    }
    let parts: Vec<_> = path.split('/').collect();
    let name = if let ["threads", id, "cost"] = parts.as_slice() {
        f.id = Some((*id).into());
        "cost/thread"
    } else if parts.len() >= 2
        && ["threads", "projects", "agents", "tool-calls", "model-turns"].contains(&parts[0])
    {
        f.id = Some(parts[1].into());
        f.include_content = Some(true);
        if parts.get(2) == Some(&"timeline") {
            "timeline"
        } else if parts.get(2) == Some(&"tree") {
            "agents"
        } else {
            parts[0]
        }
    } else {
        &path
    };
    if f.cursor.is_some() && !analytics::supports_cursor(name) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({"error":{"code":"invalid_filters","message":"cursor is only supported on record lists"}})),
        ).into_response();
    }
    match s.get(name.to_string(), f).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        Err(error) => {
            if error.to_string() == "Unknown analytics operation" {
                return (
                    StatusCode::NOT_FOUND,
                    axum::Json(json!({"error":{"code":"unknown_endpoint"}})),
                )
                    .into_response();
            }
            if error.is::<tokio::task::JoinError>() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error":{"code":"query_task_failed"}})),
                )
                    .into_response();
            }
            let category = importer::error_category(&error);
            tracing::warn!(operation = "api_query", error_category = category);
            let (status, message) = if category == "database_memory_limit" {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Query exceeded the configured database memory budget",
                )
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Analytics query failed; inspect local service logs",
                )
            };
            (
                status,
                axum::Json(
                    json!({"error":{"code":category,"message":message,"retryable":category=="database_memory_limit"}}),
                ),
            ).into_response()
        }
    }
}
