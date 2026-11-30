//! Replay native forecasts and warning dispatch with a fresh store and an in-process sink.
use anyhow::{Context, Result, ensure};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::json;
use std::io;
use t3ui_core::{
    config::Config,
    quota_alerts,
    quota_forecast::{History, MINUTE_MS, Reading},
    storage::Store,
};

#[derive(Deserialize)]
struct Window {
    provider: String,
    kind: String,
    minutes: i64,
    reset: i64,
    readings: Vec<Reading>,
}

#[derive(Deserialize)]
struct Replay {
    windows: Vec<Window>,
    first: usize,
    targets: Vec<Vec<(i64, i64)>>,
    continuation_targets: Option<Vec<Vec<i64>>>,
}

fn main() -> Result<()> {
    let replay: Replay = serde_json::from_reader(io::stdin().lock())?;
    let evaluated = replay
        .windows
        .get(replay.first..)
        .context("Invalid split")?;
    ensure!(
        evaluated.len() == replay.targets.len(),
        "Invalid target count"
    );
    if let Some(targets) = &replay.continuation_targets {
        ensure!(
            evaluated.len() == targets.len(),
            "Invalid continuation target count"
        );
    }
    let mut history = History::default();
    for window in &replay.windows {
        history.insert(
            window.provider.clone(),
            window.kind.clone(),
            window.minutes,
            window.reset,
            window.readings.clone(),
        );
    }
    let scratch = tempfile::tempdir()?;
    let mut config: Config = toml::from_str(include_str!("../../../config/default.toml"))?;
    config.storage.duckdb_path = ":memory:".into();
    config.storage.archive_path = scratch.path().join("archive").to_string_lossy().into();
    config.storage.purge_ledger_path =
        Some(scratch.path().join("purges.jsonl").to_string_lossy().into());
    let store = Store::open(&config)?;

    let mut predictions = Vec::with_capacity(evaluated.len());
    let mut continuation_predictions = Vec::new();
    let mut first_warnings = Vec::with_capacity(evaluated.len());
    for (index, (window, targets)) in evaluated.iter().zip(replay.targets).enumerate() {
        let project = |now| history.project(&window.provider, &window.kind, window.reset, now);
        predictions.push(
            targets
                .into_iter()
                .map(|(now, target)| project(now).map(|projection| projection.used_at(target)))
                .collect::<Vec<_>>(),
        );
        if let Some(targets) = &replay.continuation_targets {
            let start = window.reset - window.minutes * MINUTE_MS;
            continuation_predictions.push(
                targets[index]
                    .iter()
                    .map(|&now| {
                        // The API exposes a forecast only after an observed reading.
                        let observed = window.readings.iter().any(|r| {
                            (start..=now).contains(&r.at) && r.used.is_finite() && r.used >= 0.0
                        });
                        let forecast = project(now).filter(|_| observed)?.summary();
                        Some(json!({
                            "used": forecast.at_1h.used_percentage,
                            "limit_at": forecast.limit_hit_at.map(|at| at.timestamp_millis()),
                        }))
                    })
                    .collect::<Vec<_>>(),
            );
        }
        let mut first_warning = None;
        let reset = DateTime::from_timestamp_millis(window.reset).context("Invalid reset")?;
        for reading in &window.readings {
            let now = reading.at;
            let at = DateTime::from_timestamp_millis(now).context("Invalid sample timestamp")?;
            let row = json!({
                "provider": window.provider,
                "window": window.kind,
                "sampled_at": at,
                "reset_at": reset,
                "used_percentage": reading.used,
                "forecast": project(now).map(|projection| projection.summary()),
            });
            quota_alerts::dispatch(&store, true, now, &[row], |_| {
                first_warning.get_or_insert(now);
                Ok(())
            })?;
        }
        first_warnings.push(first_warning);
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "predictions": predictions,
            "first_warnings": first_warnings,
            "continuation_predictions": continuation_predictions,
        }),
    )?;
    Ok(())
}
