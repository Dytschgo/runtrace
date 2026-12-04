//! Monotone quota projections from observed usage and completed comparable windows.
use crate::storage::{Store, parse_time};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const HISTORY_MS: i64 = 28 * 24 * HOUR_MS;
const MAX_PRIORS: usize = 32;
pub(crate) const WARNING_HORIZON_MS: i64 = 2 * HOUR_MS;

#[derive(Clone, Copy, Deserialize)]
pub struct Reading {
    pub at: i64,
    pub used: f64,
}

struct Window {
    minutes: i64,
    start: i64,
    readings: Vec<Reading>,
}

impl Window {
    fn new(minutes: i64, reset: i64, mut readings: Vec<Reading>) -> Option<Self> {
        let start = reset.checked_sub(minutes.checked_mul(MINUTE_MS)?)?;
        if start >= reset || instant(start).is_none() || instant(reset).is_none() {
            return None;
        }
        readings.retain(|r| (start..=reset).contains(&r.at) && r.used.is_finite() && r.used >= 0.0);
        readings.sort_unstable_by_key(|r| r.at);
        let mut peak: f64 = 0.0;
        for reading in &mut readings {
            peak = peak.max(reading.used).min(100.0);
            reading.used = peak;
        }
        // Keep the last (peak) value at each instant.
        readings.reverse();
        readings.dedup_by_key(|reading| reading.at);
        readings.reverse();
        Some(Self {
            minutes,
            start,
            readings,
        })
    }

    fn historical_usage(&self, at: i64) -> f64 {
        let i = self.readings.partition_point(|reading| reading.at <= at);
        if i == 0 {
            let first = self.readings[0];
            return if first.at - at <= 10 * MINUTE_MS {
                first.used
            } else {
                0.0
            };
        }
        let left = self.readings[i - 1];
        if let Some(right) = self.readings.get(i) {
            left.used
                + (right.used - left.used) * (at - left.at) as f64 / (right.at - left.at) as f64
        } else {
            left.used
        }
    }
}

/// Reset keys are normalized epoch milliseconds. History is indexed by the
/// account and quota kind so another quota cannot influence the estimate.
#[derive(Default)]
pub struct History(BTreeMap<String, BTreeMap<String, Windows>>);

type Windows = BTreeMap<i64, Window>;

#[derive(Default)]
struct StoredReadings {
    minutes: Option<i64>,
    readings: Vec<Reading>,
}

impl History {
    /// The analytics read snapshot exposes the union of hot and archived rows.
    pub(crate) fn load_for(
        store: &Store,
        now: DateTime<Utc>,
        provider: Option<&str>,
    ) -> Result<Self> {
        let mut query = store.conn.prepare(
            "SELECT provider, window_kind, runtrace_time_us(reset_at), window_minutes,
                    runtrace_time_us(sampled_at), used_percent
             FROM quota_samples
             WHERE runtrace_time_us(reset_at) >= ? AND runtrace_time_us(sampled_at) <= ?
                   AND used_percent IS NOT NULL AND (? IS NULL OR provider=?)",
        )?;
        let rows = query.query_map(
            duckdb::params![
                now.timestamp_micros() - HISTORY_MS * 1000,
                now.timestamp_micros(),
                provider,
                provider,
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.div_euclid(1000),
                    row.get::<_, Option<i64>>(3)?.filter(|m| *m > 0),
                    Reading {
                        at: row.get::<_, i64>(4)?.div_euclid(1000),
                        used: row.get(5)?,
                    },
                ))
            },
        )?;
        let mut samples: BTreeMap<_, StoredReadings> = BTreeMap::new();
        for row in rows {
            let (provider, kind, reset, minutes, reading) = row?;
            let window = samples.entry((provider, kind, reset)).or_default();
            window.minutes = window.minutes.max(minutes);
            window.readings.push(reading);
        }
        let mut history = Self::default();
        for ((provider, kind, reset), window) in samples {
            if let Some(minutes) = window.minutes {
                history.insert(provider, kind, minutes, reset, window.readings);
            }
        }
        Ok(history)
    }

    pub(crate) fn enrich(
        &self,
        row: &mut Value,
        provider: &str,
        sampled_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        reported: &[(i64, f64)],
    ) -> Result<()> {
        let forecast = self
            .for_reading(row, provider, sampled_at, now, reported)
            .map(|projection| projection.summary());
        row["forecast"] = serde_json::to_value(forecast)?;
        Ok(())
    }

    pub(crate) fn for_reading(
        &self,
        row: &Value,
        provider: &str,
        sampled_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
        reported: &[(i64, f64)],
    ) -> Option<Projection<'_>> {
        let kind = row["window"].as_str()?;
        let reset = parse_time(row["reset_at"].as_str()?)?.timestamp_millis();
        let used = row["used_percentage"].as_f64()?;
        if !used.is_finite() || used < 0.0 || sampled_at? > now {
            return None;
        }
        let mut projection = self.project(provider, kind, reset, now.timestamp_millis())?;
        if projection.prefix.is_empty() || projection.current < used.min(100.0) {
            return None;
        }
        projection.exclude_reported_pace(reported);
        Some(projection)
    }

    pub fn insert(
        &mut self,
        provider: String,
        kind: String,
        minutes: i64,
        reset: i64,
        readings: Vec<Reading>,
    ) {
        if let Some(window) = Window::new(minutes, reset, readings) {
            self.0
                .entry(provider)
                .or_default()
                .entry(kind)
                .or_default()
                .insert(reset, window);
        }
    }

    pub fn project(
        &self,
        provider: &str,
        kind: &str,
        reset: i64,
        now: i64,
    ) -> Option<Projection<'_>> {
        let windows = self.0.get(provider)?.get(kind)?;
        let window = windows.get(&reset)?;
        if !(window.start..reset).contains(&now) {
            return None;
        }
        let prefix = &window.readings[..window.readings.partition_point(|r| r.at <= now)];
        let current = prefix.last().map_or(0.0, |r| r.used);
        let age = now - window.start;
        let prior: Vec<_> = windows
            .range(now - HISTORY_MS..=now)
            .rev()
            .map(|(_, previous)| previous)
            .filter(|previous| previous.minutes == window.minutes && previous.readings.len() >= 4)
            .take(MAX_PRIORS)
            .map(|previous| {
                let at = previous.start + age;
                let base = if prefix.is_empty() {
                    0.0
                } else {
                    previous.historical_usage(at)
                };
                let weight = 1.0 / (1.0 + (current - base).abs() / 10.0);
                (previous, at, base, weight)
            })
            .collect();
        if prefix.is_empty() && prior.is_empty() {
            return None;
        }
        let rate = prefix.first().map_or(0.0, |first| {
            let from = (now - HOUR_MS).max(first.at);
            (current - usage_at(prefix, from)) / (now - from).max(30 * MINUTE_MS) as f64
        });
        Some(Projection {
            now,
            reset,
            prefix,
            current,
            prior,
            recent_rate: rate * 0.4,
            warning_rate: warning_rate(prefix, now, window.minutes),
        })
    }
}

fn instant(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
}

fn usage_at(readings: &[Reading], at: i64) -> f64 {
    let i = readings.partition_point(|reading| reading.at <= at);
    readings[i - 1].used
}

// Near a limit, estimate crossing at a discounted sustained rate. Require a
// meaningful span, so a single new reading after a long gap cannot set the pace.
fn warning_rate(prefix: &[Reading], now: i64, minutes: i64) -> f64 {
    let Some(last) = prefix.last() else {
        return 0.0;
    };
    if !(75.0..100.0).contains(&last.used) || now - last.at > 20 * MINUTE_MS {
        return 0.0;
    }
    let short_window = minutes <= 12 * 60;
    let coarse_steps = last.used < 94.0;
    if coarse_steps && !short_window {
        return 0.0;
    }
    let lookback = match (short_window, coarse_steps) {
        (true, true) => 60,
        (true, false) => 30,
        (false, _) => 120,
    } * MINUTE_MS;
    let i = prefix.partition_point(|r| r.at <= now - lookback);
    let tail = &prefix[i.saturating_sub(1)..];
    let base = tail[0];
    let span = now - base.at;
    if span < lookback * 2 / 5 || span > lookback * 2 {
        return 0.0;
    }
    if coarse_steps {
        // A coarse quota meter can cross on another step of the size it has
        // already reported twice. Require comparable jumps to distinguish it
        // from an isolated burst on a fine-grained meter.
        let (mut largest, mut second) = (0.0_f64, 0.0_f64);
        for pair in tail.windows(2) {
            let step = pair[1].used - pair[0].used;
            second = second.max(step.min(largest));
            largest = largest.max(step);
        }
        if second < 100.0 - last.used || largest > 1.25 * second {
            return 0.0;
        }
    }
    0.8 * (last.used - base.used) / span.max(lookback / 2) as f64
}

pub struct Projection<'a> {
    now: i64,
    reset: i64,
    prefix: &'a [Reading],
    current: f64,
    // (historical window, comparable instant, usage there, similarity weight)
    prior: Vec<(&'a Window, i64, f64, f64)>,
    recent_rate: f64,
    warning_rate: f64,
}

#[derive(Serialize)]
pub struct Point {
    pub at: DateTime<Utc>,
    pub used_percentage: f64,
    pub lower_used_percentage: f64,
    pub upper_used_percentage: f64,
}

#[derive(Serialize)]
struct Coverage {
    samples: usize,
    first_sample_at: Option<DateTime<Utc>>,
    last_sample_at: Option<DateTime<Utc>>,
    historical_windows: usize,
}

#[derive(Serialize)]
pub struct Forecast {
    pub as_of: DateTime<Utc>,
    pub at_1h: Point,
    pub at_3h: Point,
    pub at_reset: Point,
    pub limit_hit_at: Option<DateTime<Utc>>,
    pub limit_hit_band: Option<LimitHitBand>,
    pub limit_hit_supported: bool,
    pub current_used_percentage: f64,
    pub if_pace_continues_at_reset_used_percentage: Option<f64>,
    method: &'static str,
    coverage: Coverage,
}

#[derive(Debug, serde::Deserialize, Serialize)]
pub struct LimitHitBand {
    pub earliest_at: DateTime<Utc>,
    /// None when the slower scenario does not hit the limit before reset.
    pub latest_at: Option<DateTime<Utc>>,
}

impl Projection<'_> {
    /// A smoothed rate can hide a burst that fits between observations.
    /// Measure recent jumps after removing local charges verified by time.
    pub(crate) fn unattributed_burst(&self, horizon_ms: i64, reported: &[(i64, f64)]) -> f64 {
        let from = self.now - horizon_ms;
        let start = self.prefix.partition_point(|reading| reading.at < from);
        let mut reports = reported.iter().peekable();
        let mut largest: f64 = 0.0;
        for pair in self.prefix[start..].windows(2) {
            while reports.next_if(|(at, _)| *at <= pair[0].at).is_some() {}
            let mut covered = 0.0;
            while let Some((_, amount)) = reports.next_if(|(at, _)| *at < pair[1].at) {
                covered += amount;
            }
            largest = largest.max(pair[1].used - pair[0].used - covered);
        }
        largest
    }

    fn exclude_reported_pace(&mut self, reported: &[(i64, f64)]) {
        let (Some(first), Some(last)) = (self.prefix.first(), self.prefix.last()) else {
            return;
        };
        let from = (self.now - HOUR_MS).max(first.at);
        let base = self.prefix[self.prefix.partition_point(|reading| reading.at <= from) - 1];
        // A completed local step already reflected in the meter should
        // not also project future background work at the same pace.
        let reflected: f64 = reported
            .iter()
            .filter(|(at, _)| base.at < *at && *at < last.at)
            .map(|(_, quota)| quota)
            .sum();
        let reflected_rate = 0.4 * reflected / (self.now - from).max(30 * MINUTE_MS) as f64;
        self.recent_rate = (self.recent_rate - reflected_rate).max(0.0);
    }

    fn prior_increments(&self, horizon: i64) -> Vec<(f64, f64)> {
        let mut values: Vec<_> = self
            .prior
            .iter()
            .map(|(window, at, base, weight)| {
                (
                    (window.historical_usage(at + horizon) - base).max(0.0),
                    *weight,
                )
            })
            .collect();
        values.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        values
    }

    fn expected_increase(&self, horizon: i64, priors: &[(f64, f64)]) -> f64 {
        // Fade the contribution of today's pace beyond the three-hour horizon.
        let recent = self.recent_rate * horizon.min(3 * HOUR_MS) as f64;
        let estimate = if priors.is_empty() {
            recent
        } else if self.prefix.is_empty() {
            weighted_quantile(priors, 0.5)
        } else {
            (recent + weighted_quantile(priors, 0.5)) * 0.5
        };
        estimate.max(self.warning_rate * horizon.min(WARNING_HORIZON_MS) as f64)
    }

    pub fn used_at(&self, target: i64) -> f64 {
        self.used_at_pace(target, 1.0)
    }

    fn used_at_pace(&self, target: i64, pace: f64) -> f64 {
        let horizon = target.clamp(self.now, self.reset) - self.now;
        if horizon == 0 {
            return self.current;
        }
        let prior = self.prior_increments(horizon);
        (self.current + self.expected_increase(horizon, &prior) * pace).min(100.0)
    }

    pub(crate) fn point(&self, target: i64) -> Point {
        let at = target.min(self.reset);
        let horizon = at - self.now;
        let prior = self.prior_increments(horizon);
        let expected = self.expected_increase(horizon, &prior);
        let low = if prior.len() >= 4 {
            weighted_quantile(&prior, 0.2) * 0.5
        } else {
            0.0
        };
        // The heuristic scenario range widens when the input is sparse.
        let upper = weighted_quantile(&prior, 0.8).max(expected * 2.0)
            + 5.0 * (horizon as f64 / HOUR_MS as f64).min(3.0);
        Point {
            at: instant(at).expect("bounded by a validated reset"),
            used_percentage: (self.current + expected).min(100.0),
            lower_used_percentage: (self.current + low.min(expected)).min(100.0),
            upper_used_percentage: (self.current + upper).min(100.0),
        }
    }

    fn limit_at_pace(&self, pace: f64) -> Option<DateTime<Utc>> {
        if self.current >= 100.0 || self.used_at_pace(self.reset - 1, pace) < 100.0 {
            return None;
        }
        let (mut lo, mut hi) = (self.now, self.reset - 1);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if self.used_at_pace(mid, pace) >= 100.0 {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        instant(hi)
    }

    pub fn summary(&self) -> Forecast {
        let limit_hit_at = self.limit_at_pace(1.0);
        // Show what a 25% change in projected burn would do to crossing time.
        let limit_hit_band = limit_hit_at.map(|eta| LimitHitBand {
            earliest_at: self.limit_at_pace(1.25).unwrap_or(eta),
            latest_at: self.limit_at_pace(0.75),
        });
        let sustained_eta = (100.0 - self.current) / self.warning_rate;
        let supported = self.warning_rate > 0.0
            && sustained_eta <= WARNING_HORIZON_MS as f64
            && sustained_eta * 1.25 < (self.reset - self.now) as f64;
        Forecast {
            as_of: instant(self.now).expect("bounded by a validated window"),
            at_1h: self.point(self.now + HOUR_MS),
            at_3h: self.point(self.now + 3 * HOUR_MS),
            at_reset: self.point(self.reset),
            limit_hit_at,
            limit_hit_band,
            limit_hit_supported: supported,
            current_used_percentage: self.current,
            if_pace_continues_at_reset_used_percentage: (self.prefix.len() >= 2).then(|| {
                (self.current + self.recent_rate * (self.reset - self.now) as f64).min(100.0)
            }),
            method: "recent_pace_and_window_history",
            coverage: Coverage {
                samples: self.prefix.len(),
                first_sample_at: self.prefix.first().and_then(|r| instant(r.at)),
                last_sample_at: self.prefix.last().and_then(|r| instant(r.at)),
                historical_windows: self.prior.len(),
            },
        }
    }
}

fn weighted_quantile(sorted: &[(f64, f64)], quantile: f64) -> f64 {
    let mut remaining = sorted.iter().map(|(_, weight)| weight).sum::<f64>() * quantile;
    for &(value, weight) in sorted {
        remaining -= weight;
        if remaining <= 1e-10 {
            return value;
        }
    }
    sorted.last().map_or(0.0, |(value, _)| *value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(history: &mut History, reset: i64, points: &[(i64, f64)]) {
        history.insert(
            "neutral".into(),
            "five_hour".into(),
            300,
            reset,
            points
                .iter()
                .map(|&(at, used)| Reading { at, used })
                .collect(),
        );
    }

    #[test]
    fn budget_forecast_excludes_only_reported_spend_between_observations() {
        let mut history = History::default();
        let now = 30 * MINUTE_MS;
        let reset = now + HOUR_MS;
        insert(&mut history, reset, &[(0, 20.0), (now, 40.0)]);
        let mut forecast = history.project("neutral", "five_hour", reset, now).unwrap();
        let before = forecast.used_at(reset);
        forecast.exclude_reported_pace(&[(0, 10.0), (now / 2, 15.0), (now + 1, 10.0)]);
        assert_eq!(before, 56.0);
        assert_eq!(forecast.used_at(reset), 44.0);
        assert_eq!(forecast.used_at(now), 40.0);
    }

    #[test]
    fn budget_burst_ignores_settled_charges_and_outdated_observations() {
        let mut history = History::default();
        let now = 30 * MINUTE_MS;
        let reset = now + HOUR_MS;
        let recent = now - 2 * MINUTE_MS;
        insert(
            &mut history,
            reset,
            &[(0, 20.0), (recent, 80.0), (now, 90.0)],
        );
        let forecast = history.project("neutral", "five_hour", reset, now).unwrap();
        assert_eq!(
            forecast.unattributed_burst(
                5 * MINUTE_MS,
                &[(recent - 1, 15.0), (recent + 1, 8.0), (now + 1, 9.0)],
            ),
            2.0
        );
    }

    #[test]
    fn forecast_is_monotone_capped_and_never_below_peak() {
        let mut history = History::default();
        let now = HOUR_MS;
        let reset = now + 3 * HOUR_MS;
        insert(
            &mut history,
            reset,
            &[(0, 30.0), (now / 2, 95.0), (now, 94.0)],
        );
        let p = history.project("neutral", "five_hour", reset, now).unwrap();
        let forecasts: Vec<_> = (0..=180)
            .map(|minute| p.used_at(now + minute * MINUTE_MS))
            .collect();
        assert_eq!(forecasts[0], 95.0);
        assert_eq!(forecasts[180], 100.0);
        assert!(forecasts.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(p.used_at(reset + HOUR_MS), 100.0);
        let result = p.summary();
        for point in [result.at_1h, result.at_3h, result.at_reset] {
            assert!((95.0..=100.0).contains(&point.used_percentage));
            assert!(point.lower_used_percentage <= point.used_percentage);
            assert!(point.used_percentage <= point.upper_used_percentage);
        }
        assert!(
            result
                .limit_hit_at
                .is_some_and(|at| at.timestamp_millis() < reset)
        );
        assert!(
            history
                .project("neutral", "five_hour", reset, reset)
                .is_none()
        );
    }

    #[test]
    fn future_samples_and_unfinished_windows_cannot_change_a_forecast() {
        let now = 9 * HOUR_MS;
        let reset = 12 * HOUR_MS;
        let mut history = History::default();
        let current = [(now - HOUR_MS, 10.0), (now, 20.0)];
        insert(&mut history, reset, &current);
        let current_summary = |history: &History| {
            serde_json::to_value(
                history
                    .project("neutral", "five_hour", reset, now)
                    .unwrap()
                    .summary(),
            )
            .unwrap()
        };
        let without_future = current_summary(&history);
        insert(
            &mut history,
            reset,
            &[current[0], current[1], (now + 1, 100.0)],
        );
        insert(
            &mut history,
            now + HOUR_MS,
            &[
                (now - 3, 0.0),
                (now - 2, 50.0),
                (now - 1, 90.0),
                (now + 1, 100.0),
            ],
        );
        assert_eq!(current_summary(&history), without_future);
        insert(
            &mut history,
            now - HOUR_MS,
            &[
                (4 * HOUR_MS, 20.0),
                (5 * HOUR_MS, 50.0),
                (6 * HOUR_MS, 70.0),
                (7 * HOUR_MS, 90.0),
            ],
        );
        let with_completed_history = current_summary(&history);
        assert_eq!(with_completed_history["coverage"]["historical_windows"], 1);
        assert_ne!(with_completed_history["at_3h"], without_future["at_3h"]);
    }

    #[test]
    fn empty_history_abstains_and_one_sample_holds() {
        let mut history = History::default();
        let reset = 5 * HOUR_MS;
        insert(&mut history, reset, &[]);
        assert!(
            history
                .project("neutral", "five_hour", reset, HOUR_MS)
                .is_none()
        );
        insert(&mut history, reset, &[(HOUR_MS, 96.0)]);
        let p = history
            .project("neutral", "five_hour", reset, HOUR_MS)
            .unwrap();
        assert_eq!(p.used_at(reset), 96.0);
        assert!(p.summary().limit_hit_at.is_none());
        assert!(!p.summary().limit_hit_supported);
    }

    #[test]
    fn repeated_coarse_steps_can_support_a_warning_before_the_last_step() {
        let mut history = History::default();
        let reset = 4 * HOUR_MS;
        let now = 2 * HOUR_MS;
        let summary = |history: &History| {
            history
                .project("neutral", "five_hour", reset, now)
                .unwrap()
                .summary()
        };
        insert(
            &mut history,
            reset,
            &[(HOUR_MS, 40.0), (now - HOUR_MS / 2, 60.0), (now, 80.0)],
        );
        assert!(summary(&history).limit_hit_supported);
        insert(
            &mut history,
            reset,
            &[(HOUR_MS, 40.0), (now - HOUR_MS / 2, 66.0), (now, 84.0)],
        );
        assert!(!summary(&history).limit_hit_supported);
    }
}
