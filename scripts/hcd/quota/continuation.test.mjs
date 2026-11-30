import assert from 'node:assert/strict';
import { test } from 'node:test';
import { continuationMetrics, continuationTargets, continuedThrough, indexActivity } from './continuation.mjs';

const min = 60_000;
const activity = (turns, through = 200) => indexActivity({
  version: 1,
  through: through * min,
  turns: Object.fromEntries(Object.entries(turns).map(([provider, spans]) => [
    provider, spans.map(([start, end]) => [start * min, end * min]),
  ])),
});

test('a start or active turn must intersect each half-open slice', () => {
  const continued = (spans) => continuedThrough(activity({ codex: spans }).indexed.get('codex'), 15 * min);
  assert.equal(continued([[0, 75]]), true);
  assert.equal(continued([[0, 75], [29, 29], [31, 31]]), true);
  assert.equal(continued([[15, 15], [30, 30], [45, 45], [60, 60]]), true);
  assert.equal(continued([[0, 60], [75, 75]]), false);
  assert.equal(continued([[0, 15], [30, 75]]), false);
});

test('continuation is provider-specific and points past activity coverage are unobserved', () => {
  const window = {
    provider: 'codex', startAt: 0, resetAt: 105 * min,
    readings: [{ at: 13 * min, used: 15 }, { at: 14 * min, used: 12 },
      { at: 65 * min, used: 17 }, { at: 85 * min, used: 20 }],
  };
  const targets = continuationTargets(window, activity({ codex: [[16, 61]], claude: [[0, 100]] }, 90));
  // One hour continues. At the equal-distance reading tie, use the earlier reading.
  assert.deepEqual(targets.points, [{ now: 15 * min, actual: 17, latest: 12 }]);
  assert.equal(targets.stopped, 1);
  assert.equal(targets.unobserved, 1);
});

test('scores both tolerances inclusively, falls back on abstention and gates B at ten points', () => {
  const windows = [{ provider: 'codex', kind: 'five_hour' }];
  const target = {
    firstLimit: 120 * min, stopped: 3, unobserved: 2,
    points: Array.from({ length: 11 }, (_, i) => ({
      actual: i === 10 ? null : 50, latest: 45,
    })),
  };
  const predictions = [null, ...Array.from({ length: 10 }, (_, i) => ({
    used: 55, limit_at: (i < 7 ? 135 : 136) * min,
  }))];
  const withB = continuationMetrics(windows, [target], [predictions]);
  assert.equal(withB.kept_points, 11);
  assert.equal(withB.dropped_points, 5);
  assert.equal(withB.abstained_level_points, 1);
  assert.equal(withB.missing_level_reading, 1);
  assert.equal(withB.level_hit_share, 1);
  assert.equal(withB.limit_time_hit_share, 0.7);
  assert.equal(withB.limit_time_in_score, true);
  assert.equal(withB.score, 8);
  const withoutB = continuationMetrics(windows, [target], [[...predictions.slice(0, -1), null]]);
  assert.equal(withoutB.limit_time_points, 9);
  assert.equal(withoutB.limit_time_in_score, false);
  assert.equal(withoutB.score, 10);
  assert.equal(withoutB.by_provider_window[0].level_points, 10);
});
