//! Quota readings, window coverage and forecast enrichment for analytics.
use crate::storage::Store;
use anyhow::Result;
use duckdb::OptionalExt;
use serde_json::{Value, json};

/// Readings no further apart than this, starting and ending this close to a window's edges, watched the whole window.
const COVERED_GAP_MS: i64 = crate::quota::MAX_READING_GAP_MS;

/// A finished window is complete when its readings cover it from start to end, so the last one before the reset is close
/// to what was really left. Anything less is partial: more may have been used between readings.
pub(super) fn quota_windows(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let now = clock.timestamp_micros();
    let source = if s.analytics_ready() {
        "analytics_quota_windows".to_string()
    } else {
        format!(
            "({})",
            crate::quota::window_counts("quota_samples", "quota_events")
        )
    };
    let rows = s.rows(
        &format!(
            "WITH windows AS (
           SELECT *,runtrace_time_us(reset_at)<={now} OR next_window_at IS NOT NULL ended,
             CASE WHEN runtrace_time_us(reset_at)>{now} THEN next_window_at END ended_early_at
           FROM {source} ORDER BY reset_at DESC NULLS LAST,provider,window_kind LIMIT 200
         )
         SELECT json_object('provider',provider,'window',window_kind,'reset_at',reset_at,
            'ended',ended,'ended_early_at',ended_early_at,'peak_used_percentage',peak,
            'unused_percentage_before_reset',CASE WHEN ended THEN 100-last_used END,
            'first_sample_at',first_at,'last_sample_at',last_at,'samples',n,
            'window_minutes',window_minutes,'sample_times',times,'limit_hits',limit_hits)::VARCHAR
         FROM windows ORDER BY reset_at DESC NULLS LAST,provider,window_kind"
        ),
        &[],
    )?;
    window_coverage(s, rows, clock.timestamp_millis())
}

fn window_coverage(s: &Store, rows: Vec<Value>, now: i64) -> Result<Vec<Value>> {
    let power: Value = s
        .setting("quota:power")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let sleep = power["intervals"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ms = |v: &Value| {
        v.as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|d| d.timestamp_millis())
    };
    Ok(rows
        .into_iter()
        .map(|mut r| {
            let reset = ms(&r["reset_at"]);
            let end = ms(&r["ended_early_at"]).or(reset);
            let start = reset
                .zip(r["window_minutes"].as_i64())
                .filter(|(_, m)| *m > 0)
                .and_then(|(reset, m)| reset.checked_sub(m.checked_mul(60_000)?));
            let times: Vec<i64> = r["sample_times"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(ms)
                .collect();
            let gaps = start
                .zip(end)
                .map(|(start, end)| {
                    crate::quota::reading_gaps(
                        &times,
                        start,
                        if r["ended"] == true {
                            end
                        } else {
                            end.min(now)
                        },
                        sleep,
                    )
                })
                .unwrap_or_default();
            let mut reasons = vec![];
            if r["ended"] != true {
                reasons.push("window_still_running");
            }
            if start.is_none() || end.is_none() {
                reasons.push("window_length_unreported");
            }
            if !gaps.is_empty() {
                reasons.push("missing_readings");
            }
            let complete = r["ended"] == true
                && start.zip(end).is_some_and(|(start, end)| {
                    let samples: Vec<crate::quota::Sample> = times
                        .iter()
                        .copied()
                        .map(|at| crate::quota::Sample {
                            sampled_at: at,
                            reset_at: end,
                            remaining_percentage: Some(0.0),
                            valid: true,
                        })
                        .collect();
                    crate::quota::reset_window(&samples, start, end, COVERED_GAP_MS).complete
                });
            if let Some(o) = r.as_object_mut() {
                o.remove("sample_times");
                o.insert("gaps".into(), json!(gaps));
                o.insert("coverage_reasons".into(), json!(reasons));
                o.insert(
                    "capture_quality".into(),
                    json!(if complete { "complete" } else { "partial" }),
                );
            }
            r
        })
        .collect())
}

pub(super) fn current_quota(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let mut rows = current_quota_rows(s, clock, None)?;
    if !rows.is_empty() {
        let history = crate::quota_forecast::History::load_for(s, clock, None)?;
        for row in &mut rows {
            let provider = row["provider"].as_str().unwrap_or_default().to_string();
            let sampled = row["sampled_at"]
                .as_str()
                .and_then(crate::storage::parse_time);
            history.enrich(row, &provider, sampled, clock, &[])?;
        }
    }
    Ok(rows)
}

pub(crate) fn current_quota_rows(
    s: &Store,
    clock: chrono::DateTime<chrono::Utc>,
    provider: Option<&str>,
) -> Result<Vec<Value>> {
    let now = clock.timestamp_micros();
    s.rows(&format!("SELECT json_object('provider',provider,'window',window_kind,'used_percentage',used_percent,'remaining_percentage',CASE WHEN runtrace_time_us(reset_at)>{now} THEN 100-used_percent END,'reset_at',reset_at,'reset_passed',runtrace_time_us(reset_at)<={now},'window_minutes',window_minutes,'sampled_at',sampled_at,'plan',plan,'source',source,'capture_quality','partial')::VARCHAR FROM (SELECT *,row_number() OVER (PARTITION BY provider,window_kind ORDER BY sampled_at DESC) rn FROM quota_samples WHERE (? IS NULL OR provider=?)) WHERE rn=1 ORDER BY provider,window_kind"),&[&provider,&provider])
}

/// The live snapshot the collector keeps, one row per harness, each carrying when it was read.
pub(super) fn live_quota(s: &Store, clock: chrono::DateTime<chrono::Utc>) -> Result<Vec<Value>> {
    let mut rows = live_quota_rows(s).unwrap_or_default();
    if !rows.is_empty() {
        let history = crate::quota_forecast::History::load_for(s, clock, None)?;
        for harness in &mut rows {
            let provider = harness["quota_key"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let sampled = harness["checked_at"]
                .as_str()
                .and_then(crate::storage::parse_time);
            for row in harness["windows"].as_array_mut().into_iter().flatten() {
                history.enrich(row, &provider, sampled, clock, &[])?;
            }
        }
    }
    Ok(rows)
}

pub(crate) fn live_quota_rows(s: &Store) -> Result<Vec<Value>> {
    let saved: Option<String> = s
        .conn
        .prepare_cached("SELECT value FROM settings WHERE key=?")?
        .query_row([crate::quota_sources::LIVE], |row| row.get(0))
        .optional()?;
    let Some(saved) = saved else {
        return Ok(vec![]);
    };
    let mut value: Value = serde_json::from_str(&saved)?;
    let read_at = value["read_at"].take();
    let mut rows: Vec<Value> =
        serde_json::from_value(value["harnesses"].take()).unwrap_or_default();
    for harness in &mut rows {
        harness["read_at"] = read_at.clone();
    }
    Ok(rows)
}
