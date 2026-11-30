import { describe, expect, it } from 'vitest';
import { amountsText, readStatus, staleReasons, takenShare, tightest } from './budgetStatus';
import type { TurnRow } from './entities';
import { keepGoing, readForecast } from './quota';
import { buildTrace, type GroupBy, type Metric } from './series';
import { cellTurns, harnessCells, METRIC_FIELD, offsetSlices, rollupTypeSummary, seriesRequests, zoneOffset, type SeriesRow, type TokenField, type UsageTotals } from './usage';
import { harnessTotals, balanceByDay } from './harness';

const FIELDS: TokenField[] = ['total_tokens', 'input_tokens', 'uncached_input_tokens', 'cached_input_tokens', 'cache_write_tokens', 'output_tokens', 'reasoning_tokens'];

/** A turn as toTurn reads it, with only what the chart needs. */
const turn = (at: string, model: string | null, values: Partial<Pick<TurnRow, 'total' | 'input' | 'cached' | 'cacheWrite' | 'output' | 'reasoning'>>, extra: Partial<TurnRow> = {}): TurnRow => ({
  id: `${at}-${model}-${Math.random()}`, source_id: '', thread_id: 't', run_id: '', project_id: 'p1', instance_id: 'local', occurred_at: at, at: Date.parse(at), quality: 'partial',
  provider: 'codex', model, resolved: null, status: null, duration: null,
  total: null, input: null, cached: null, cacheWrite: null, output: null, reasoning: null, usage: 'complete', scope: null, hasSubagents: null, ...values, ...extra,
});

/** What the service returns for these turns, summed per bucket and group exactly as crates/core/src/analytics/usage.rs does. */
function serviceSeries(turns: TurnRow[], by: GroupBy, sizeMs: number, anchor = 0): SeriesRow[] {
  const m = new Map<string, TurnRow[]>();
  for (const t of turns) {
    const at = Date.parse(t.occurred_at);
    const bucket = Math.floor((at - anchor) / sizeMs) * sizeMs + anchor;
    const group = by === 'model' ? t.model ?? 'not-recorded' : by === 'harness' ? t.provider ?? 'not-recorded' : by === 'project' ? t.project_id || 'none' : 'openai';
    const key = `${bucket}|${group}`;
    m.set(key, [...(m.get(key) ?? []), t]);
  }
  return [...m.entries()].map(([key, rows]) => {
    const [bucket, group] = key.split('|');
    const values = (t: TurnRow): Record<TokenField, number | null> => ({
      total_tokens: t.total, input_tokens: t.input, cached_input_tokens: t.cached, cache_write_tokens: t.cacheWrite ?? null, output_tokens: t.output, reasoning_tokens: t.reasoning,
      uncached_input_tokens: t.input === null ? null : Math.max(0, t.input - (t.cached ?? 0) - (t.cacheWrite ?? 0)),
    });
    const sum = {} as Record<TokenField, number | null>;
    const reported = {} as Record<TokenField, number>;
    const reportedTurns = {} as Record<TokenField, number>;
    const complete = {} as Record<TokenField, number | null>;
    for (const f of FIELDS) {
      const list = rows.map((t) => ({ v: values(t)[f], log: !!t.log, total: t.total }));
      const known = list.filter((x) => x.v !== null);
      sum[f] = known.length ? known.reduce((s, x) => s + (x.v as number), 0) : null;
      reported[f] = known.length;
      reportedTurns[f] = known.filter((x) => !x.log).length;
      const comp = known.filter((x) => x.total !== null);
      complete[f] = comp.length ? comp.reduce((s, x) => s + (x.v as number), 0) : null;
    }
    const sorted = rows.map((t) => t.occurred_at).sort();
    return {
      bucket_ms: Number(bucket), group, records: rows.length, turns: rows.filter((t) => !t.log).length,
      turns_with_usage: rows.filter((t) => !t.log && [t.total, t.input, t.cached, t.output, t.reasoning].some((v) => v !== null)).length,
      parts_only_records: rows.filter((t) => t.total === null && [t.input, t.cached, t.cacheWrite, t.output, t.reasoning].some((v) => v !== null && v !== undefined)).length,
      first_at: sorted[0], last_at: sorted.at(-1)!, cost_usd: null, costed_turns: 0,
      ...sum, reported, reported_turns: reportedTurns, complete_parts: complete,
    } as SeriesRow;
  });
}

const H = 3_600_000;
const turns: TurnRow[] = [
  turn('2026-11-07T08:05:00Z', 'gpt-6.1-sol', { total: 1000, input: 900, cached: 400, output: 100 }),
  turn('2026-11-07T08:40:00Z', 'gpt-6.1-sol', { total: null }),
  turn('2026-11-07T09:10:00Z', 'gpt-6.1-sol', { total: 500, input: 450, cached: 0, output: 50 }),
  turn('2026-11-07T09:20:00Z', 'claude-opus-5-5', { total: null, input: 300, output: 20 }),
  turn('2026-11-07T11:00:00Z', null, { total: 70, input: 60, output: 10 }, { provider: 'grok' }),
  turn('2026-11-07T11:30:00Z', 'claude-opus-5-5', { total: 2000, input: 1500, cached: 1000, cacheWrite: 200, output: 500 }),
  turn('2026-11-07T12:00:00Z', 'claude-opus-5-5', { total: 300 }, { log: true }),
  turn('2026-11-07T12:10:00Z', 'claude-opus-5-5', { total: null }, { log: true }),
];

describe('rollup rows read like the turns', () => {
  const base = { tz: 'UTC', since: Date.parse('2026-11-07T08:00:00Z'), until: Date.parse('2026-11-07T13:00:00Z'), modelColors: new Map<string, string>(), projectName: () => 'atlas', limit: 8 };
  for (const metric of ['total', 'input', 'cached', 'cacheWrite', 'output', 'reasoning', 'turns'] as Metric[]) {
    it(`gives the same chart, gaps, lower bounds and totals for ${metric}`, () => {
      const rows = serviceSeries(turns, 'model', H);
      const fromTurns = buildTrace({ ...base, turns, by: 'model', metric, res: '1h' });
      const fromRows = buildTrace({ ...base, turns: cellTurns(rows, 'model', metric), by: 'model', metric, res: '1h' });
      expect(fromRows.total).toEqual(fromTurns.total);
      expect(fromRows.turns).toBe(fromTurns.turns);
      expect(fromRows.records).toBe(fromTurns.records);
      expect(fromRows.reported).toBe(fromTurns.reported);
      expect(fromRows.lines.map((l) => [l.key, l.value, l.turns, l.reported, l.partial])).toEqual(fromTurns.lines.map((l) => [l.key, l.value, l.turns, l.reported, l.partial]));
      expect(fromRows.rows.map(({ t, ...r }) => [t, r])).toEqual(fromTurns.rows.map(({ t, ...r }) => [t, r]));
      expect([...fromRows.gaps].map(([i, s]) => [i, [...s].sort()])).toEqual([...fromTurns.gaps].map(([i, s]) => [i, [...s].sort()]));
      expect([...fromRows.partials].map(([i, s]) => [i, [...s].sort()])).toEqual([...fromTurns.partials].map(([i, s]) => [i, [...s].sort()]));
      expect([...fromRows.unreported].map(([i, s]) => [i, [...s].sort()])).toEqual([...fromTurns.unreported].map(([i, s]) => [i, [...s].sort()]));
    });
  }

  for (const metric of ['total', 'input', 'cacheWrite', 'turns'] as Metric[]) {
    it(`reads a single-measure answer the same as the full one for ${metric}`, () => {
      const full = serviceSeries(turns, 'model', H) as (SeriesRow & UsageTotals)[];
      const one = full.map((r) => {
        const field = metric === 'turns' ? null : METRIC_FIELD[metric as Exclude<Metric, 'turns'>];
        return { bucket_ms: r.bucket_ms, group: r.group, records: r.records, turns: r.turns, first_at: r.first_at, last_at: r.last_at,
          value: field ? r[field] : r.turns, reported: field ? r.reported[field] : r.records, reported_turns: field ? r.reported_turns[field] : r.turns,
          has_usage: r.reported.total_tokens + r.parts_only_records > 0 } as SeriesRow;
      });
      const a = buildTrace({ ...base, turns: cellTurns(full, 'model', metric), by: 'model', metric, res: '1h' });
      const b = buildTrace({ ...base, turns: cellTurns(one, 'model', metric), by: 'model', metric, res: '1h' });
      expect(b.rows).toEqual(a.rows);
      expect([b.total, b.turns, b.records, b.reported]).toEqual([a.total, a.turns, a.records, a.reported]);
      expect(b.lines.map((l) => [l.key, l.value, l.turns, l.reported])).toEqual(a.lines.map((l) => [l.key, l.value, l.turns, l.reported]));
      expect([...b.gaps.keys()]).toEqual([...a.gaps.keys()]);
    });
  }

  it('keeps one set of rows per answer and measure', () => {
    const rows = serviceSeries(turns, 'model', H);
    expect(cellTurns(rows, 'model', 'total')).toBe(cellTurns(rows, 'model', 'total'));
    expect(cellTurns(rows, 'model', 'output')).not.toBe(cellTurns(rows, 'model', 'total'));
  });

  it('sums tokens by type from complete rows, so the parts add up to the total', () => {
    const { summary, partsOnly } = rollupTypeSummary(serviceSeries(turns, 'model', H) as unknown as UsageTotals[]);
    expect(summary.total).toBe(1000 + 500 + 70 + 2000 + 300);
    expect(summary.input).toBe(900 + 450 + 60 + 1500);
    expect(summary.cached).toBe(400 + 0 + 1000);
    expect(summary.cacheWrite).toBe(200);
    expect(summary.turns).toBe(6);
    expect(summary.withUsage).toBe(5);
    expect(partsOnly).toBe(1);
    expect(summary.short.reasoning).toBe(true);
  });

  it('gives harness totals and daily balances like the turns', () => {
    const rows = serviceSeries(turns, 'harness', 86_400_000);
    for (const measure of ['turns', 'tokens'] as const) {
      expect(harnessTotals(harnessCells(rows), measure)).toEqual(harnessTotals(turns, measure));
      expect(balanceByDay(harnessCells(rows), 'codex', 'grok', measure, 'UTC')).toEqual(balanceByDay(turns, 'codex', 'grok', measure, 'UTC'));
    }
  });
});

describe('local parts by arithmetic', () => {
  it('match Intl across clock changes in several zones', async () => {
    const { localParts } = await import('./format');
    const { fastParts } = await import('./zone');
    for (const tz of ['Europe/Zurich', 'America/New_York', 'Australia/Sydney', 'Asia/Kolkata', 'America/St_Johns', 'UTC']) {
      for (let t = Date.parse('2025-01-01T00:00:00Z'); t < Date.parse('2027-01-01T00:00:00Z'); t += 3 * 3_600_000 + 17 * 60_000) {
        expect(fastParts(t, tz), `${tz} ${new Date(t).toISOString()}`).toEqual(localParts(new Date(t), tz));
      }
    }
  });
});

describe('asking for a series', () => {
  it('reads a zone offset, including across a clock change', () => {
    expect(zoneOffset(Date.parse('2026-07-01T12:00:00Z'), 'Europe/Zurich')).toBe(120);
    expect(zoneOffset(Date.parse('2026-11-01T12:00:00Z'), 'Europe/Zurich')).toBe(60);
    expect(zoneOffset(Date.parse('2026-11-01T12:00:00Z'), 'Asia/Kolkata')).toBe(330);
  });

  it('cuts a window at the clock change, to the minute', () => {
    const slices = offsetSlices(Date.parse('2026-10-20T00:00:00Z'), Date.parse('2026-11-05T00:00:00Z'), 'Europe/Zurich');
    expect(slices).toEqual([
      { since: Date.parse('2026-10-20T00:00:00Z'), until: Date.parse('2026-10-25T01:00:00Z') - 1, offset: 120 },
      { since: Date.parse('2026-10-25T01:00:00Z'), until: Date.parse('2026-11-05T00:00:00Z'), offset: 60 },
    ]);
    expect(offsetSlices(null, null, 'UTC', Date.parse('2026-11-08T13:37:00Z'))).toEqual([{ since: null, until: null, offset: 0 }]);
  });

  it('asks for local days in pieces anchored at local midnight, and for finer buckets that nest in the local ones', () => {
    const f = { since: '2026-10-20T00:00:00.000Z', until: '2026-11-05T00:00:00.000Z', project: 'p1' };
    const days = seriesRequests(f, 'model', '1d', 'Europe/Zurich').map((p) => Object.fromEntries(p));
    expect(days).toEqual([
      { project: 'p1', since: '2026-10-20T00:00:00.000Z', until: '2026-10-25T00:59:59.999Z', group_by: 'model', bucket_minutes: '1440', bucket_offset_minutes: '-120', series_metric: 'all' },
      { project: 'p1', since: '2026-10-25T01:00:00.000Z', until: '2026-11-05T00:00:00.000Z', group_by: 'model', bucket_minutes: '1440', bucket_offset_minutes: '-60', series_metric: 'all' },
    ]);
    expect(Object.fromEntries(seriesRequests(f, 'harness', '6h', 'Europe/Zurich')[0])).toMatchObject({ bucket_minutes: '60', group_by: 'harness', since: f.since, until: f.until });
    expect(Object.fromEntries(seriesRequests(f, 'harness', '6h', 'Asia/Kolkata')[0])).toMatchObject({ bucket_minutes: '15' });
    expect(Object.fromEntries(seriesRequests(f, 'model', '5m', 'UTC')[0])).toMatchObject({ bucket_minutes: '5' });
  });
});

describe('live budgets', () => {
  const raw = {
    as_of: '2026-11-08T13:37:00Z', spend_data_age_seconds: 2000,
    reservations: [{ reservation_id: 'r', provider: 'codex', agent: 'codex-cli', estimate: { tokens: 4000 }, held: { tokens: 5200, usd: null }, expires_at: '2026-11-08T13:40:00Z' }],
    budgets: [{ period: 'day', resource: 'usd', provider: null, window: null, limit: 10, headroom: 2 }],
    quota_windows: [{ period: 'quota_window', resource: 'quota_pct', provider: 'codex', window: 'five_hour', limit: 100, headroom: null, problem: 'stale', age_seconds: 400 }],
    decisions: [{ at: '2026-11-08T13:36:00Z', provider: 'codex', agent: 'codex-cli', estimate: { quota_pct: 3 }, allowed: false, reason: 'Too little left.' }],
  };
  it('reads an answer defensively and words amounts in their units', () => {
    const s = readStatus(raw);
    expect(s.reservations[0]).toMatchObject({ agent: 'codex-cli', held: { tokens: 5200 }, expiresAt: Date.parse('2026-11-08T13:40:00Z') });
    expect(amountsText(s.reservations[0].estimate)).toBe('4,000 tokens');
    expect(amountsText({ usd: 0.2, quota_pct: 1 })).toBe('$0.20 · 1 point');
    expect(s.decisions[0]).toMatchObject({ allowed: false, reason: 'Too little left.' });
    expect(readStatus(null)).toEqual({ asOf: null, spendAgeSeconds: null, reservations: [], budgets: [], quotaWindows: [], decisions: [] });
  });
  it('finds the tightest limit and never draws unknown headroom', () => {
    const s = readStatus(raw);
    expect(takenShare(s.quotaWindows[0])).toBeNull();
    expect(takenShare(s.budgets[0])).toBeCloseTo(0.8);
    expect(tightest([...s.budgets, ...s.quotaWindows])).toBe(s.budgets[0]);
  });
  it('says why a view should not be read as current', () => {
    const s = readStatus(raw);
    const reasons = staleReasons(s, 5_000);
    expect(reasons).toHaveLength(2);
    expect(staleReasons(s, 90_000)[0]).toMatch(/not refreshed/);
  });
});

describe('if you keep going like this', () => {
  const now = Date.parse('2026-11-08T13:37:00Z');
  const point = (min: number, used: number, lower: number, upper: number) => ({ at: new Date(now + min * 60_000).toISOString(), used_percentage: used, lower_used_percentage: lower, upper_used_percentage: upper });
  const forecast = (extra: Record<string, unknown>) => readForecast({ as_of: new Date(now).toISOString(), current_used_percentage: 80, at_1h: point(60, 95, 90, 100), at_reset: point(120, 100, 95, 100), ...extra });
  it('gives a supported crossing with how far it could move, rounded to five minutes', () => {
    const k = keepGoing(forecast({ limit_hit_at: point(45, 0, 0, 0).at, limit_hit_supported: true, limit_hit_band: { earliest_at: point(38, 0, 0, 0).at, latest_at: point(57, 0, 0, 0).at } }), 80, now);
    expect(k).toMatchObject({ kind: 'hit', at: now + 45 * 60_000, give: 15 * 60_000 });
  });
  it('leaves the time open-ended when a slower pace lasts to the reset', () => {
    const k = keepGoing(forecast({ limit_hit_at: point(45, 0, 0, 0).at, limit_hit_supported: true, limit_hit_band: { earliest_at: point(40, 0, 0, 0).at, latest_at: null } }), 80, now);
    expect(k).toMatchObject({ kind: 'hit', give: null, earliest: now + 40 * 60_000 });
  });
  it('says a crossing softly when the service does not stand behind it, and lasts otherwise', () => {
    expect(keepGoing(forecast({ limit_hit_at: point(45, 0, 0, 0).at, limit_hit_supported: false }), 80, now).kind).toBe('maybe');
    expect(keepGoing(forecast({ limit_hit_at: null, if_pace_continues_at_reset_used_percentage: 92 }), 80, now)).toMatchObject({ kind: 'lasts', pace: 92 });
    expect(keepGoing(null, 40, now).kind).toBe('none');
    expect(keepGoing(forecast({}), 100, now).kind).toBe('reached');
  });
});
