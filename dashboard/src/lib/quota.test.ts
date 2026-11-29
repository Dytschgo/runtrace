import { describe, expect, it } from 'vitest';
import { freshness, leftBand, leftOf, quotaCards, quotaTrack, readForecast, warns, windowLabel, windowName } from './quota';

const H = 3_600_000;
const NOW = Date.parse('2026-11-07T18:00:00Z');
const RESET = NOW + 3 * H;
const r = (hoursAgo: number, used: number, resetAt: number | null = RESET) => ({ at: NOW - hoursAgo * H, used, resetAt });

describe('quota chart observation gaps', () => {
  it('breaks the path through an overnight gap and hatches stale tails', () => {
    const t = quotaTrack([r(6, 10), r(5.9, 12), r(1, 20)], NOW - 6 * H, NOW);
    expect(t.segments.map((s) => s.length)).toEqual([2, 1]);
    expect(t.gaps).toEqual([{ start_epoch_ms: NOW - 5.9 * H, end_epoch_ms: NOW - H }, { start_epoch_ms: NOW - H, end_epoch_ms: NOW }]);
  });
  it('does not carry a figure across a reset or invent observations before the first one', () => {
    const t = quotaTrack([{ at: NOW, used: 90, resetAt: NOW + 5 * 60_000 }, { at: NOW + 10 * 60_000, used: 1, resetAt: RESET }], NOW - H, NOW + 15 * 60_000);
    expect(t.segments).toHaveLength(2);
    expect(t.gaps).toEqual([{ start_epoch_ms: NOW - H, end_epoch_ms: NOW }, { start_epoch_ms: NOW, end_epoch_ms: NOW + 10 * 60_000 }]);
  });
  it('keeps closely watched readings connected and clips a recent preceding reading', () => {
    const t = quotaTrack([r(.1, 10), r(0, 11)], NOW - 60_000, NOW + 60_000);
    expect(t.gaps).toEqual([]);
    expect(t.segments[0][0].at).toBe(NOW - 60_000);
    expect(t.segments[0].at(-1)?.at).toBe(NOW + 60_000);
  });
});

describe('service forecast', () => {
  const iso = (t: number) => new Date(t).toISOString();
  const point = (hours: number, used: number, lower: number, upper: number) => ({ at: iso(NOW + hours * H), used_percentage: used, lower_used_percentage: lower, upper_used_percentage: upper });
  const raw = (over: Record<string, unknown> = {}) => ({
    as_of: iso(NOW), current_used_percentage: 60, at_1h: point(1, 75, 70, 82), at_3h: point(3, 100, 90, 100), at_reset: point(3, 100, 90, 100),
    limit_hit_at: iso(NOW + 2 * H), limit_hit_supported: true, method: 'recent_pace_and_window_history',
    coverage: { samples: 12, first_sample_at: iso(NOW - H), last_sample_at: iso(NOW), historical_windows: 3 }, ...over,
  });
  it('reads every horizon, the crossing and the coverage', () => {
    const f = readForecast(raw())!;
    expect(f).toMatchObject({ current: 60, limitHitAt: NOW + 2 * H, supported: true, samples: 12, historicalWindows: 3 });
    expect(f.at1h).toEqual({ at: NOW + H, used: 75, lower: 70, upper: 82 });
    expect(warns(f, NOW)).toBe(true);
  });
  it('turns the band round when it speaks of what is left', () => {
    expect(leftBand({ at: NOW, used: 75, lower: 70, upper: 82 })).toEqual({ left: 25, low: 18, high: 30 });
    expect(leftBand({ at: NOW, used: 110, lower: 100, upper: 120 })).toEqual({ left: 0, low: 0, high: 0 });
  });
  it('warns only when sustained use backs a crossing that is still ahead', () => {
    expect(warns(readForecast(raw({ limit_hit_supported: false })), NOW)).toBe(false);
    expect(warns(readForecast(raw({ limit_hit_at: null })), NOW)).toBe(false);
    expect(warns(readForecast(raw({ limit_hit_at: iso(NOW - 60_000) })), NOW)).toBe(false);
  });
  it('has no forecast rather than a made-up one when the service sends none or a broken one', () => {
    expect(readForecast(null)).toBeNull();
    expect(readForecast({ as_of: 'nonsense', current_used_percentage: 4 })).toBeNull();
    expect(readForecast(raw({ at_1h: null }))).toMatchObject({ at1h: null });
  });
  it('carries the newer forecast onto the card, from the live check or the stored reading', () => {
    const at = (m: number) => new Date(Date.UTC(2026, 0, 1, 1, m)).toISOString();
    const live = [{ harness: 'codex', quota_key: 'codex', checked_at: at(10), reports_limits: true, windows: [{ window: 'five_hour', used_percentage: 30, reset_at: at(200), window_minutes: 300, forecast: raw({ as_of: at(10) }) }] }];
    const stored = [{ provider: 'codex', window: 'five_hour', used_percentage: 35, reset_at: at(200), sampled_at: at(12), forecast: raw({ as_of: at(12), current_used_percentage: 35 }) }];
    const w = quotaCards(stored, live, (k) => k).cards[0].windows[0];
    expect(w.used).toBe(35);
    expect(w.forecast?.current).toBe(35);
    expect(quotaCards([], [{ ...live[0], windows: [{ ...live[0].windows[0], forecast: null }] }], (k) => k).cards[0].windows[0].forecast).toBeNull();
  });
});

describe('live quota cards', () => {
  const at = (m: number) => new Date(Date.UTC(2026, 0, 1, 1, m)).toISOString();
  const harnessOf = (k: string) => (k === 'claude' ? 'claudeAgent' : k);
  const live = [
    { harness: 'claudeAgent', quota_key: 'claude', checked_at: at(10), reports_limits: true,
      windows: [{ window: 'five_hour', used_percentage: 30, reset_at: at(200), window_minutes: 300 }, { window: 'seven_day_fable', used_percentage: 60, reset_at: at(5000), window_minutes: 10080 }],
      credits: { available: 2, next_expires_at: at(9000), options: [{ label: 'Full reset', description: 'Refills both.', available: 1, expires_at: at(9000) }] } },
    { harness: 'grok', quota_key: 'grok', checked_at: at(9), reports_limits: true, windows: [{ window: 'weekly', used_percentage: 81, reset_at: at(4000), window_minutes: 10080 }], credits: null },
    { harness: 'codex-ollama', quota_key: 'codex-ollama', reports_limits: true, windows: [], unavailable: { reason: 'probeFailed', message: 'Codex could not read usage.' } },
    { harness: 'muse', quota_key: 'muse', reports_limits: false, windows: [] },
    { harness: 'codex-local', quota_key: 'codex-local', reports_limits: true, windows: [], unavailable: { reason: 'local', message: 'Runs models on this machine through Ollama, so it has no limit' } },
    { harness: 'antigravity', quota_key: 'antigravity', checked_at: at(12), checked_by: 'runtrace', plan: null, reports_limits: true,
      windows: [{ window: 'seven_day_claude_and_gpt', label: 'Weekly · Claude and GPT', used_percentage: 25, reset_at: at(6000), window_minutes: 10080 }] },
  ];

  it('takes the windows T3 reports, with the newer of its figure and the agent’s own reading', () => {
    const current = [
      // Claude Code's own reading is older than T3's check, so T3's figure wins.
      { provider: 'claude', window: 'five_hour', used_percentage: 20, reset_at: at(200), sampled_at: at(5), window_minutes: 300 },
      // An old window T3 no longer reports is not shown beside the ones it does.
      { provider: 'claude', window: 'seven_day_opus', used_percentage: 5, reset_at: at(100), sampled_at: at(1) },
      // Codex has no live answer, so its stored reading stands alone, with its plan.
      { provider: 'codex', window: 'weekly', used_percentage: 45, reset_at: at(3000), sampled_at: at(8), plan: 'pro', window_minutes: 10080 },
    ];
    const { cards, silent } = quotaCards(current, live, harnessOf);
    expect(cards.map((c) => c.harness)).toEqual(['claudeAgent', 'grok', 'antigravity', 'codex']);
    expect(cards[0].windows.map((w) => [w.window, w.used])).toEqual([['five_hour', 30], ['seven_day_fable', 60]]);
    expect(cards[0].credits).toMatchObject({ available: 2, options: [{ label: 'Full reset', available: 1 }] });
    expect(cards[0].checkedBy).toBe('t3');
    expect(cards[2]).toMatchObject({ key: 'antigravity', checkedBy: 'runtrace', windows: [{ label: 'Weekly · Claude and GPT', used: 25 }] });
    expect(cards[3]).toMatchObject({ key: 'codex', plan: 'pro', checkedAt: null, checkedBy: null });
    expect(silent).toEqual([
      { harness: 'codex-ollama', why: 'The check failed: Codex could not read usage.', kind: 'failed', plan: null },
      { harness: 'muse', why: 'Nothing checks its limits', kind: 'none', plan: null },
      { harness: 'codex-local', why: 'Runs models on this machine through Ollama, so it has no limit', kind: 'local', plan: null },
    ]);
  });

  it('prefers an agent reading taken after T3 last checked', () => {
    const current = [{ provider: 'grok', window: 'weekly', used_percentage: 83, reset_at: at(4000), sampled_at: at(30) }];
    const grok = quotaCards(current, live, harnessOf).cards.find((c) => c.key === 'grok');
    expect(grok?.windows[0]).toMatchObject({ used: 83, readAt: Date.parse(at(30)) });
  });

  it('names windows the way T3 labels them', () => {
    expect(windowName('five_hour')).toBe('5-hour');
    expect(windowName('seven_day')).toBe('Weekly');
    expect(windowName('seven_day_fable')).toBe('Weekly · Fable');
    expect(windowName('90_minutes')).toBe('90 minutes');
    // A window only the harness can name keeps its own label; the common ones read the same everywhere.
    expect(windowLabel('seven_day_claude_and_gpt', 'Weekly · Claude and GPT')).toBe('Weekly · Claude and GPT');
    expect(windowLabel('five_hour', 'Session')).toBe('5-hour');
  });

  it('turns what was used into what is left, never below nothing', () => {
    expect(leftOf(13)).toBe(87);
    expect(leftOf(104)).toBe(0);
  });

  it('says how fresh a check is', () => {
    const now = Date.parse(at(60));
    expect(freshness(Date.parse(at(55)), now)).toBe('live');
    expect(freshness(Date.parse(at(20)), now)).toBe('recent');
    expect(freshness(now - 2 * 3_600_000, now)).toBe('stale');
    expect(freshness(null, now)).toBe('unknown');
  });
});
