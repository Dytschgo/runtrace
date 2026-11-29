//! Replay native warning dispatch with a fresh store and an in-process sink.
use anyhow::{Context, Result};
use serde_json::Value;
use std::io;
use t3ui_core::{
    config::Config,
    quota_alerts,
    storage::{Store, parse_time},
};

fn main() -> Result<()> {
    let windows: Vec<Vec<Value>> = serde_json::from_reader(io::stdin().lock())?;
    let scratch = tempfile::tempdir()?;
    let mut config: Config = toml::from_str(include_str!("../../../config/default.toml"))?;
    config.storage.duckdb_path = ":memory:".into();
    config.storage.archive_path = scratch.path().join("archive").to_string_lossy().into();
    config.storage.purge_ledger_path =
        Some(scratch.path().join("purges.jsonl").to_string_lossy().into());
    let store = Store::open(&config)?;

    let mut first_warnings = Vec::with_capacity(windows.len());
    for readings in &windows {
        let mut first_warning = None;
        for row in readings {
            let now = row["sampled_at"]
                .as_str()
                .and_then(parse_time)
                .context("Invalid replay sample timestamp")?
                .timestamp_millis();
            quota_alerts::dispatch(&store, true, now, std::slice::from_ref(row), |_| {
                first_warning.get_or_insert(now);
                Ok(())
            })?;
        }
        first_warnings.push(first_warning);
    }
    serde_json::to_writer(io::stdout().lock(), &first_warnings)?;
    Ok(())
}
