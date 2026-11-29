import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { forecast } from './forecast.mjs';

const MINUTE = 60_000;
const HORIZON = 180 * MINUTE;
const STEP = 15 * MINUTE;
const TOLERANCE = 10 * MINUTE;
const MIN_WARNING_LEAD = 5 * MINUTE;
const WEEK = 7 * 24 * 60 * MINUTE;

function readExport(path) {
  const contents = readFileSync(path);
  const { data } = JSON.parse(contents);
  if (!Array.isArray(data)) throw new Error('Expected a quota export with a data array');
  return { data, sha256: createHash('sha256').update(contents).digest('hex') };
}

function instant(value) {
  const at = Date.parse(value);
  if (!Number.isFinite(at)) throw new Error('Invalid quota timestamp');
  return at;
}

function keyOf(row, resetAt) {
  return JSON.stringify([row.provider, row.window, resetAt]);
}

function splitWindows(samples, summaries) {
  const summaryByKey = new Map(summaries.filter((row) => row.reset_at != null)
    .map((row) => [keyOf(row, instant(row.reset_at)), row]));
  const groups = new Map();
  let exportAt = -Infinity;
  for (const row of samples) {
    const at = instant(row.sampled_at);
    exportAt = Math.max(exportAt, at);
    if (row.reset_at == null) continue;
    const resetAt = instant(row.reset_at);
    const key = keyOf(row, resetAt);
    if (!Number.isFinite(row.used_percentage)) throw new Error('Invalid quota percentage');
    if (!groups.has(key)) groups.set(key, { key, resetAt, readings: [] });
    groups.get(key).readings.push({ at, used: row.used_percentage, resetAt, row });
  }

  const eligible = [];
  for (const group of groups.values()) {
    if (group.resetAt >= exportAt || group.readings.length < 4) continue;
    const summary = summaryByKey.get(group.key);
    if (!Number.isFinite(summary?.window_minutes) || summary.window_minutes <= 0) {
      throw new Error('An eligible window has no positive duration in the summary export');
    }
    if (!Number.isInteger(summary.limit_hits) || summary.limit_hits < 0) {
      throw new Error('An eligible window has no valid limit event count in the summary export');
    }
    group.readings.sort((a, b) => a.at - b.at);
    eligible.push({
      ...group,
      provider: summary.provider,
      kind: summary.window,
      minutes: summary.window_minutes,
      limitHits: summary.limit_hits,
      startAt: group.resetAt - summary.window_minutes * MINUTE,
    });
  }
  eligible.sort((a, b) => a.startAt - b.startAt || (a.key < b.key ? -1 : Number(a.key > b.key)));
  const tuningCount = Math.floor(eligible.length * 0.4);
  return { exportAt, groupCount: groups.size, tuningCount, test: eligible.slice(tuningCount) };
}

function forecastErrors(window) {
  const { startAt, resetAt, minutes, provider, kind } = window;
  const context = { startAt, resetAt, minutes, provider, kind };
  const readings = window.readings.map(({ at, used }) => ({ at, used, resetAt }));
  let lastKnown = 0;
  let closest = 0;
  let targetPoints = 0;
  const errors = [];
  let abstained = 0;
  for (let now = startAt + STEP; now + HORIZON <= resetAt; now += STEP) {
    const target = now + HORIZON;
    while (closest + 1 < readings.length && readings[closest + 1].at < target) closest++;
    const next = readings[closest + 1];
    const actual = next && Math.abs(next.at - target) < Math.abs(readings[closest].at - target)
      ? next
      : readings[closest];
    if (Math.abs(actual.at - target) > TOLERANCE) continue;

    targetPoints++;
    while (lastKnown < readings.length && readings[lastKnown].at <= now) lastKnown++;
    const prefix = readings.slice(0, lastKnown);
    let predicted = forecast(context, prefix, now, target);
    // An abstention still leaves the user looking at the current reading, so it is scored as "no change":
    // the latest observed usage (0 before the first reading). Abstaining can never lower the error.
    if (predicted === null) {
      abstained++;
      predicted = prefix.length ? prefix.reduce((peak, reading) => Math.max(peak, reading.used), 0) : 0;
    }
    errors.push(Math.abs(predicted - actual.used));
  }
  return { window, targetPoints, errors, abstained };
}

function mean(values) {
  return values.length ? values.reduce((sum, value) => sum + value, 0) / values.length : null;
}

function median(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function forecastStats(results) {
  const windowMeans = results.filter(({ errors }) => errors.length).map(({ errors }) => mean(errors));
  const points = results.flatMap(({ errors }) => errors);
  return {
    test_windows: results.length,
    contributing_windows: windowMeans.length,
    target_points: results.reduce((total, result) => total + result.targetPoints, 0),
    forecast_points: points.length,
    abstained_points_scored_as_no_change: results.reduce((total, result) => total + result.abstained, 0),
    window_mean_mae_pp: mean(windowMeans),
    window_median_mae_pp: median(windowMeans),
    pooled_mae_pp: mean(points),
    pooled_median_error_pp: median(points),
  };
}

function forecastMetrics(test) {
  const results = test.map(forecastErrors);
  const groups = new Map();
  for (const result of results) {
    const key = JSON.stringify([result.window.provider, result.window.kind]);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(result);
  }
  const totals = forecastStats(results);
  return {
    ...totals,
    meets_minimum_forecast_windows: totals.contributing_windows >= 50,
    score: totals.window_mean_mae_pp === null ? 1 : score((20 - totals.window_mean_mae_pp) / 18),
    by_provider_window: [...groups.keys()].sort().map((key) => {
      const [provider, window] = JSON.parse(key);
      return { provider, window, ...forecastStats(groups.get(key)) };
    }),
  };
}

function replayWarnings(test) {
  const cwd = fileURLToPath(new URL('../../../', import.meta.url));
  const example = 'hcd-quota-warnings';
  const build = spawnSync('cargo', [
    'build', '--locked', '--workspace', '--example', example, '--message-format=json-render-diagnostics',
  ], {
    cwd,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
    maxBuffer: 8 * 1024 * 1024,
  });
  if (build.error) throw build.error;
  if (build.status !== 0) throw new Error('Native quota warning replay failed to build');
  const executable = build.stdout.trim().split('\n').map((line) => JSON.parse(line))
    .find((message) => message.reason === 'compiler-artifact' && message.target.name === example)?.executable;
  if (!executable) throw new Error('Cargo did not report the quota replay executable');

  const replay = spawnSync(executable, [], {
    cwd,
    input: JSON.stringify(test.map(({ readings }) => readings.map(({ row }) => row))),
    encoding: 'utf8',
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  if (replay.error) throw replay.error;
  if (replay.status !== 0) throw new Error('Native quota warning replay failed');
  const firstWarnings = JSON.parse(replay.stdout);
  if (!Array.isArray(firstWarnings) || firstWarnings.length !== test.length
    || firstWarnings.some((at) => at !== null && !Number.isSafeInteger(at))) {
    throw new Error('Unexpected result from native quota warning replay');
  }
  return firstWarnings;
}

function warningMetrics(test, firstWarnings) {
  let limitWindows = 0;
  let successes = 0;
  let falseAlarms = 0;
  let samplesAndEvents = 0;
  let samplesOnly = 0;
  let eventsOnly = 0;
  for (const [index, window] of test.entries()) {
    const firstLimit = window.readings.find((reading) => reading.used >= 100);
    const warningAt = firstWarnings[index];
    if (firstLimit) {
      limitWindows++;
      if (warningAt !== null && firstLimit.at - warningAt >= MIN_WARNING_LEAD) successes++;
      if (window.limitHits > 0) samplesAndEvents++;
      else samplesOnly++;
    } else {
      if (warningAt !== null) falseAlarms++;
      if (window.limitHits > 0) eventsOnly++;
    }
  }
  const span = test.length ? Math.max(...test.map((window) => window.resetAt)) - test[0].startAt : 0;
  const weeks = span / WEEK;
  const successShare = limitWindows ? successes / limitWindows : null;
  const falseAlarmsPerWeek = weeks ? falseAlarms / weeks : null;
  const penalty = falseAlarmsPerWeek > 1;
  return {
    limit_windows: limitWindows,
    meets_minimum_limit_windows: limitWindows >= 10,
    successful_windows: successes,
    success_share: successShare,
    false_alarms: falseAlarms,
    replayed_weeks: weeks,
    false_alarms_per_week: falseAlarmsPerWeek,
    false_alarm_penalty: penalty,
    score: penalty || successShare === null ? 1 : score((successShare - 0.5) / 0.45),
    limit_hits_cross_check: {
      both: samplesAndEvents,
      samples_only: samplesOnly,
      events_only: eventsOnly,
      neither: test.length - limitWindows - eventsOnly,
    },
  };
}

function score(fraction) {
  return Math.max(1, Math.min(10, 1 + 9 * fraction));
}

const [samplesPath, windowsPath, ...extra] = process.argv.slice(2);
if (!samplesPath || !windowsPath || extra.length) {
  throw new Error('Usage: node scripts/hcd/quota/replay.mjs SAMPLES_JSON WINDOWS_JSON');
}
const samples = readExport(samplesPath);
const summaries = readExport(windowsPath);
const { exportAt, groupCount, tuningCount, test } = splitWindows(samples.data, summaries.data);
const m5 = forecastMetrics(test);
const m6 = warningMetrics(test, replayWarnings(test));
console.log(JSON.stringify({
  samples_sha256: samples.sha256,
  windows_sha256: summaries.sha256,
  export_time: new Date(exportAt).toISOString(),
  samples: samples.data.length,
  grouped_windows: groupCount,
  eligible_windows: tuningCount + test.length,
  tuning_windows: tuningCount,
  test_windows: test.length,
  m5,
  m6,
}, null, 2));
