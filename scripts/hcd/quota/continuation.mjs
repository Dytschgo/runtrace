const MINUTE = 60_000;
const STEP = 15 * MINUTE;
const HOUR = 4 * STEP;
const READING_TOLERANCE = 10 * MINUTE;

export function indexActivity({ version, through, turns }) {
  if (version !== 1 || !Number.isSafeInteger(through) || !turns || typeof turns !== 'object') {
    throw new Error('Expected an activity export from export_activity.py --continuation');
  }
  const indexed = new Map();
  for (const [provider, spans] of Object.entries(turns)) {
    let furthestEnd = -Infinity;
    let lastStart = -Infinity;
    indexed.set(provider, spans.map(([start, end]) => {
      if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || end < start || start < lastStart) {
        throw new Error('Invalid or unsorted model-turn span');
      }
      lastStart = start;
      furthestEnd = Math.max(furthestEnd, end);
      return { at: start, furthestEnd };
    }));
  }
  return { through, indexed };
}

function firstAtOrAfter(rows, at) {
  let left = 0;
  let right = rows.length;
  while (left < right) {
    const mid = Math.floor((left + right) / 2);
    if (rows[mid].at < at) left = mid + 1;
    else right = mid;
  }
  return left;
}

export function continuedThrough(turns, now) {
  for (let start = now; start < now + HOUR; start += STEP) {
    const last = turns[firstAtOrAfter(turns, start + STEP) - 1];
    if (!last || (last.at < start && last.furthestEnd <= start)) return false;
  }
  return true;
}

function closestReading(readings, at) {
  const i = firstAtOrAfter(readings, at);
  const before = readings[i - 1];
  const after = readings[i];
  const reading = before && (!after || at - before.at <= after.at - at) ? before : after;
  return reading && Math.abs(reading.at - at) <= READING_TOLERANCE ? reading.used : null;
}

export function continuationTargets({ provider, startAt, resetAt, readings }, activity) {
  const turns = activity.indexed.get(provider) ?? [];
  const points = [];
  let stopped = 0;
  let unobserved = 0;
  let last = -1;
  for (let now = startAt + STEP; now + HOUR <= resetAt; now += STEP) {
    if (now + HOUR > activity.through) unobserved++;
    else if (!continuedThrough(turns, now)) stopped++;
    else {
      while (last + 1 < readings.length && readings[last + 1].at <= now) last++;
      points.push({ now, actual: closestReading(readings, now + HOUR), latest: readings[last]?.used ?? 0 });
    }
  }
  return { points, stopped, unobserved, firstLimit: readings.find(({ used }) => used >= 100)?.at };
}

function totals(results) {
  const result = {
    kept_points: 0,
    dropped_points: 0,
    dropped_no_continuation: 0,
    dropped_past_activity_cutoff: 0,
    level_points: 0,
    level_hits: 0,
    abstained_level_points: 0,
    limit_time_points: 0,
    limit_time_hits: 0,
  };
  for (const { stopped, unobserved, points, firstLimit, predictions } of results) {
    result.kept_points += points.length;
    result.dropped_no_continuation += stopped;
    result.dropped_past_activity_cutoff += unobserved;
    for (const [index, { actual, latest }] of points.entries()) {
      const forecast = predictions[index];
      if (actual !== null) {
        const used = forecast?.used ?? latest;
        result.level_points++;
        result.level_hits += Number(Math.abs(used - actual) <= 5);
        result.abstained_level_points += Number(forecast === null);
      }
      if (firstLimit !== undefined && forecast?.limit_at != null) {
        result.limit_time_points++;
        result.limit_time_hits += Number(Math.abs(forecast.limit_at - firstLimit) <= STEP);
      }
    }
  }
  result.dropped_points = result.dropped_no_continuation + result.dropped_past_activity_cutoff;
  const level = result.level_points ? result.level_hits / result.level_points : null;
  const limit = result.limit_time_points ? result.limit_time_hits / result.limit_time_points : null;
  const includeLimit = result.limit_time_points >= 10;
  const share = level === null ? null : includeLimit ? (level + limit) / 2 : level;
  return {
    ...result,
    missing_level_reading: result.kept_points - result.level_points,
    level_hit_share: level,
    limit_time_hit_share: limit,
    limit_time_in_score: includeLimit && level !== null,
    score: share === null ? null : Math.max(1, Math.min(10, 1 + 20 * (share - 0.5))),
  };
}

export function continuationMetrics(windows, targets, predictions) {
  const results = targets.map((target, i) => ({ ...target, predictions: predictions[i] }));
  const groups = new Map();
  for (const [i, { provider, kind }] of windows.entries()) {
    const key = JSON.stringify([provider, kind]);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(results[i]);
  }
  return {
    ...totals(results),
    by_provider_window: [...groups.keys()].sort().map((key) => {
      const [provider, window] = JSON.parse(key);
      return { provider, window, ...totals(groups.get(key)) };
    }),
  };
}
