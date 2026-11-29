//! Fault injection for the local update qualification builds.
use anyhow::{Context, Result, ensure};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::io::{Read, Seek, SeekFrom};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use t3ui_core::config::Config;
use t3ui_core::storage::Store;

// The harness appends this trailer to each unsigned fixture executable.
// Keeping the selector in the packaged executable avoids relinking DuckDB per fault.
fn fault() -> &'static str {
    const MARKER: &[u8] = b"\nRUNTRACE_UPDATE_FIXTURE\0";
    const NAME_LEN: usize = 32;
    static FAULT: OnceLock<String> = OnceLock::new();
    FAULT.get_or_init(|| {
        let read_trailer = || -> Option<String> {
            let mut exe = std::fs::File::open(std::env::current_exe().ok()?).ok()?;
            let mut trailer = [0; MARKER.len() + NAME_LEN];
            exe.seek(SeekFrom::End(-(trailer.len() as i64))).ok()?;
            exe.read_exact(&mut trailer).ok()?;
            let name = std::str::from_utf8(trailer.strip_prefix(MARKER)?).ok()?;
            Some(name.trim_end_matches('\0').to_owned())
        };
        read_trailer().unwrap_or_default()
    })
}

fn require_scratch(config: &Config) -> Result<()> {
    let database = std::path::Path::new(&config.storage.duckdb_path);
    let scratch = std::fs::canonicalize(r"D:\Scratch\Runtrace\hcd-updater")?;
    let directory = database
        .parent()
        .context("Fixture database needs a directory")?;
    ensure!(
        (4450..=4459).contains(&config.server.port)
            && directory.canonicalize()?.starts_with(scratch)
            && !std::fs::symlink_metadata(database)
                .is_ok_and(|metadata| metadata.file_type().is_symlink()),
        "Update qualification builds require their scratch installation"
    );
    Ok(())
}

pub fn before_open(config: &Config) -> Result<()> {
    if !fault().is_empty() {
        require_scratch(config)?;
    }
    if fault() == "exit-at-start" {
        std::process::exit(41);
    }
    Ok(())
}

pub fn after_open(config: &Config, store: &Store) -> Result<()> {
    if fault() == "migration-failure" {
        // Simulate a committed migration that changed user-visible data before failing.
        store
            .conn
            .execute_batch("DELETE FROM records; DELETE FROM cold_segments; CHECKPOINT")?;
        anyhow::bail!("Injected failure after a committed migration");
    }
    if fault() == "interrupt-updater" {
        // Store::put also updates the existing analytics read model before readiness.
        put_thread(
            store,
            &config.source.instance_id,
            "rollback-candidate-thread",
            &t3ui_core::storage::now(),
        )?;
        store.conn.execute_batch("CHECKPOINT")?;
    }
    Ok(())
}

pub fn seed(config: &Config, store: &Store, now: &str) -> Result<bool> {
    if fault() != "seed" {
        return Ok(false);
    }
    let old = "2026-01-01T00:00:00Z";
    let instance = &config.source.instance_id;
    store.put(
        instance,
        "instance",
        instance,
        "",
        "",
        "",
        old,
        old,
        "complete",
        "update-fixture",
        json!({"display_name":"Rollback qualification"}),
    )?;
    for (thread, recorded_at) in [("rollback-cold-thread", old), ("rollback-hot-thread", now)] {
        put_thread(store, instance, thread, recorded_at)?;
    }
    store.conn.execute_batch("CHECKPOINT")?;
    Ok(true)
}

fn put_thread(store: &Store, instance: &str, thread: &str, recorded_at: &str) -> Result<()> {
    store.put(
        instance,
        "thread",
        thread,
        "rollback-project",
        thread,
        "",
        recorded_at,
        recorded_at,
        "complete",
        "update-fixture",
        json!({"title":"Synthetic rollback thread"}),
    )?;
    Ok(())
}

pub async fn readiness(mut body: Value) -> (StatusCode, Value) {
    static FIRST_REQUEST: OnceLock<Instant> = OnceLock::new();
    let first = FIRST_REQUEST.get_or_init(|| {
        let fault = fault();
        if matches!(fault, "panic-after-ready" | "exit-during-grace") {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                if fault == "panic-after-ready" {
                    // A startup-thread panic must terminate the process in this test.
                    std::panic::set_hook(Box::new(|info| {
                        eprintln!("{info}");
                        std::process::exit(43);
                    }));
                    panic!("Injected panic after readiness");
                }
                std::process::exit(42);
            });
        }
        Instant::now()
    });
    match fault() {
        "never-ready" => body["ready"] = json!(false),
        "wrong-version" => body["version"] = json!("0.0.0"),
        "hang-after-ready" if first.elapsed() >= Duration::from_millis(900) => {
            return std::future::pending().await;
        }
        "health-500" => return (StatusCode::INTERNAL_SERVER_ERROR, body),
        _ => {}
    }
    (StatusCode::OK, body)
}
