import { useEffect, useState } from 'react';
import { keepPreviousData, useQueries } from '@tanstack/react-query';
import { getEntities, getJson } from './api';
import { sourceKey, toTurn, type TurnRow } from './entities';
import { apiParams, type Filters } from './filters';
import type { Provider } from './modelColors';
import type { GroupBy, Metric, Resolution } from './series';
import { zoneOffset } from './zone';
import type { Entity, Envelope } from './types';

/**
 * The service's rollup routes (`usage/series`, `usage/harnesses`, `usage/threads`, see docs/dashboard-contract.md). They
 * sum the same lean provider turns the pages used to download whole, so a first screen reads a few kilobytes instead of
 * the whole turn history. Each series row is turned into a handful of weighted rows the chart code already understands,
 * so the headline, list, chart and comparison keep one set of rules for missing values, lower bounds and silence.
 */

export const TOKEN_FIELDS = ['total_tokens', 'input_tokens', 'uncached_input_tokens', 'cached_input_tokens', 'cache_write_tokens', 'output_tokens', 'reasoning_tokens'] as const;
export type TokenField = (typeof TOKEN_FIELDS)[number];

export type UsageTotals = {
  records: number; turns: number; turns_with_usage: number; parts_only_records: number;
  first_at: string | null; last_at: string | null; cost_usd: number | null; costed_turns: number;
  /** Rows (session-log hours included) that reported each field. */
  reported: Record<TokenField, number>;
  /** Provider turns that reported each field. */
  reported_turns: Record<TokenField, number>;
  /** Each field summed over rows that reported a complete total, so the parts add up to `total_tokens`. */
  complete_parts: Record<TokenField, number | null>;
} & Record<TokenField, number | null>;

/**
 * A series row. With `series_metric=all` it carries every totals field; with one measure it carries that measure as
 * `value`, with `reported` and `reported_turns` as plain counts and `has_usage`, which is a third of the size.
 */
export type SeriesRow = { bucket_ms: number; group: string; records: number; turns: number; first_at: string | null; last_at: string | null }
  & ({ value: number | null; reported: number; reported_turns: number; has_usage: boolean } | UsageTotals);
export type SeriesMetric = TokenField | 'turns';
export const seriesMetric = (metric: Metric): SeriesMetric => (metric === 'turns' ? 'turns' : METRIC_FIELD[metric]);
const single = (row: SeriesRow): row is Extract<SeriesRow, { value: number | null }> => typeof row.reported === 'number';
export interface HarnessUsage extends UsageTotals { harness: string }
export interface ThreadUsage extends UsageTotals { instance_id: string; thread_id: string }

export const METRIC_FIELD: Record<Exclude<Metric, 'turns'>, TokenField> = {
  total: 'total_tokens', input: 'uncached_input_tokens', cached: 'cached_input_tokens', cacheWrite: 'cache_write_tokens', output: 'output_tokens', reasoning: 'reasoning_tokens',
};

const n = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : 0);
const reportedOf = (row: UsageTotals, field: TokenField) => n(row.reported?.[field]);
const reportedTurnsOf = (row: UsageTotals, field: TokenField) => n(row.reported_turns?.[field]);
/** Whether any row here reported any token field, which is what tells "reported parts" from "reported nothing". */
export const anyTokens = (row: UsageTotals) => n(row.parts_only_records) > 0 || TOKEN_FIELDS.some((f) => reportedOf(row, f) > 0);

/** A provider family as the service names it. */
const FAMILY_KEYS = new Set(['openai', 'anthropic', 'xai', 'meta', 'google', 'qwen', 'other']);

/**
 * Weighted rows for one measure. Per series row: the provider turns that reported the measure carry its sum, the ones
 * that did not are one silent row, and session-log hours the same, so every count, gap and lower bound comes out as if
 * each turn had been read. Rows are kept per array and measure, because dragging rebuilds charts on every move.
 */
const cellCache = new WeakMap<SeriesRow[], Map<string, TurnRow[]>>();
export function cellTurns(rows: SeriesRow[], by: GroupBy, metric: Metric): TurnRow[] {
  let byKey = cellCache.get(rows);
  if (!byKey) { byKey = new Map(); cellCache.set(rows, byKey); }
  const key = `${by}|${metric}`;
  const known = byKey.get(key);
  if (known) return known;
  const out: TurnRow[] = [];
  for (const row of rows) {
    if (!row.first_at || !(n(row.records) > 0)) continue;
    const at = Date.parse(row.first_at);
    const group = row.group;
    const base: TurnRow = {
      id: '', source_id: '', thread_id: '', run_id: '', instance_id: '', occurred_at: row.first_at, at, quality: 'partial',
      project_id: by === 'project' ? (group === 'none' ? '' : group) : '',
      model: by === 'model' && group !== 'not-recorded' ? group : null,
      provider: by === 'harness' && group !== 'not-recorded' ? group : null,
      family: by === 'provider' ? (FAMILY_KEYS.has(group) ? (group as Provider) : null) : undefined,
      resolved: null, status: null, duration: null, cacheWrite: null, input: null, cached: null, output: null, reasoning: null, total: null,
      usage: 'rollup', scope: null, hasSubagents: null, anyTokens: single(row) ? row.has_usage === true : anyTokens(row),
    };
    const turns = n(row.turns);
    const logs = Math.max(0, n(row.records) - turns);
    const push = (part: string, weight: number, log: boolean, value: number | null) => {
      if (weight <= 0) return;
      const t: TurnRow = { ...base, id: `${row.bucket_ms}|${group}|${part}`, n: weight, log };
      if (metric !== 'turns') {
        // The value sits in the field metricValue reads for this measure; uncached input is already net of cache.
        const field = metric === 'input' ? 'input' : metric;
        (t as unknown as Record<string, number | null>)[field] = value;
        if (metric === 'input' && value !== null) { t.cached = 0; t.cacheWrite = 0; }
      }
      out.push(t);
    };
    if (metric === 'turns') {
      push('t', turns, false, null);
      push('l', logs, true, null);
      continue;
    }
    const field = METRIC_FIELD[metric];
    const value = single(row) ? row.value : row[field];
    const rTurns = Math.min(turns, single(row) ? n(row.reported_turns) : reportedTurnsOf(row, field));
    const rLogs = Math.min(logs, Math.max(0, (single(row) ? n(row.reported) : reportedOf(row, field)) - rTurns));
    // The whole sum rides on one measured row; which one does not change any total.
    push('tm', rTurns, false, rTurns > 0 ? value : null);
    push('lm', rLogs, true, rTurns > 0 ? 0 : value);
    push('ts', turns - rTurns, false, null);
    push('ls', logs - rLogs, true, null);
  }
  byKey.set(key, out);
  return out;
}

/**
 * Weighted rows for the Harnesses page from a series grouped by harness: one row per bucket and harness carrying its
 * provider turns and complete-total tokens, so turn counts, token sums and per-day balances come out as from the turns.
 */
export function harnessCells(rows: SeriesRow[]): TurnRow[] {
  const out: TurnRow[] = [];
  for (const row of rows) {
    if (!row.first_at || !(n(row.records) > 0)) continue;
    const turns = n(row.turns);
    out.push({
      id: `${row.bucket_ms}|${row.group}`, source_id: '', thread_id: '', run_id: '', instance_id: '', project_id: '', occurred_at: row.first_at, at: Date.parse(row.first_at), quality: 'partial',
      provider: row.group === 'not-recorded' ? null : row.group, model: null, resolved: null, status: null, duration: null,
      cacheWrite: null, input: null, cached: null, output: null, reasoning: null, total: single(row) ? row.value : row.total_tokens ?? null,
      usage: 'rollup', scope: null, hasSubagents: null, n: turns || n(row.records), log: turns === 0,
    });
  }
  return out;
}

/** Tokens by type for the rows in a window: complete parts, so they add up to the total, and the coverage beside them. */
export function rollupTypeSummary(rows: UsageTotals[]) {
  let turns = 0, withUsage = 0, partsOnly = 0, cacheWriteTurns = 0, completeTurns = 0;
  const sums: Partial<Record<TokenField, number | null>> = {};
  const reported: Partial<Record<TokenField, number>> = {};
  for (const r of rows) {
    turns += n(r.turns);
    withUsage += n(r.turns_with_usage);
    partsOnly += n(r.parts_only_records);
    cacheWriteTurns += reportedTurnsOf(r, 'cache_write_tokens');
    completeTurns += reportedTurnsOf(r, 'total_tokens');
    for (const f of TOKEN_FIELDS) {
      const v = r.complete_parts?.[f];
      if (typeof v === 'number') sums[f] = (sums[f] ?? 0) + v;
      reported[f] = (reported[f] ?? 0) + reportedTurnsOf(r, f);
    }
  }
  const sum = (f: TokenField) => (typeof sums[f] === 'number' ? (sums[f] as number) : null);
  // A part is a lower bound when fewer turns reported it than reported a complete total.
  const short = (f: TokenField) => (reported[f] ?? 0) < completeTurns;
  return {
    summary: {
      total: sum('total_tokens'), input: sum('input_tokens'), cached: sum('cached_input_tokens'), cacheWrite: sum('cache_write_tokens'), cacheWriteTurns,
      output: sum('output_tokens'), reasoning: sum('reasoning_tokens'), turns, withUsage, complete: completeTurns, noUsage: [] as string[],
      short: { input: short('input_tokens'), cached: short('cached_input_tokens'), cacheWrite: short('cache_write_tokens'), output: short('output_tokens'), reasoning: short('reasoning_tokens') },
    },
    partsOnly,
  };
}

/* ----- Asking for a series ----- */

const MIN = 60_000;
const DAY = 86_400_000;
export { zoneOffset } from './zone';

export interface OffsetSlice { since: number | null; until: number | null; offset: number }
/**
 * The window cut where the zone's clock changes, so each piece has one offset and its days can start at local midnight.
 * An open start reaches back to `lookback` before the first change it can see; anything older shares that offset.
 */
export function offsetSlices(since: number | null, until: number | null, tz: string, now = Date.now(), lookback = 3 * 365 * DAY, from?: number | null): OffsetSlice[] {
  // Whole minutes, so the search below lands exactly on each change. An open start searches from the first record
  // (less a day) when it is known, so there are no empty pieces before the history began.
  const lo = since ?? Math.floor(((from ?? null) !== null ? (from as number) - DAY : now - lookback) / MIN) * MIN;
  const hi = until ?? Math.floor((now + DAY) / MIN) * MIN;
  const cuts: number[] = [];
  let prevT = lo;
  let prev = zoneOffset(lo, tz);
  // Clock changes are months apart, so a weekly walk finds each one and a search pins it to the minute.
  for (let t = Math.min(hi, lo + 7 * DAY); ; t = Math.min(hi, t + 7 * DAY)) {
    const o = zoneOffset(t, tz);
    if (o !== prev) {
      let a = prevT, b = t;
      while (b - a > MIN) { const mid = Math.floor((a + b) / 2 / MIN) * MIN; if (mid <= a) break; if (zoneOffset(mid, tz) === prev) a = mid; else b = mid; }
      cuts.push(b);
      prev = o;
    }
    prevT = t;
    if (t >= hi) break;
  }
  const slices: OffsetSlice[] = [];
  let start: number | null = since;
  for (const cut of cuts) {
    slices.push({ since: start, until: cut - 1, offset: zoneOffset(cut - 1, tz) });
    start = cut;
  }
  slices.push({ since: start, until, offset: zoneOffset(start ?? lo, tz) });
  return slices;
}

/** Days and weeks are folded from local days; anything finer from fixed buckets that nest inside the local ones. */
export const dayClass = (res: Resolution) => res === '1d' || res === '1w';

/**
 * The requests for one window and resolution, each with its own query string. Days come in pieces with one clock
 * offset each, anchored at local midnight. Finer buckets are anchored at UTC and are as fine as the zone's offsets allow
 * (every offset in use must be a whole number of buckets, so a bucket never straddles two local ones).
 */
export function seriesRequests(f: Filters, by: GroupBy, res: Resolution, tz: string, now = Date.now(), metric: SeriesMetric | 'all' = 'all', historyStart?: number | null): URLSearchParams[] {
  const since = f.since ? Date.parse(f.since) : null;
  const until = f.until ? Date.parse(f.until) : null;
  const scope = { project: f.project, model: f.model, provider: f.provider, harness: f.harness, instance: f.instance, status: f.status };
  const iso = (ms: number | null) => (ms === null ? undefined : new Date(ms).toISOString());
  const slices = offsetSlices(since, until, tz, now, undefined, historyStart);
  if (dayClass(res)) {
    return slices.map((s) => apiParams('usage/series', { ...scope, since: iso(s.since), until: iso(s.until) }, {
      group_by: by, bucket_minutes: 1440, bucket_offset_minutes: s.offset ? -s.offset : undefined, series_metric: metric,
    }));
  }
  let size = res === '5m' ? 5 : res === '15m' ? 15 : 60;
  while (slices.some((s) => s.offset % size !== 0)) size = size === 60 ? 15 : 5;
  return [apiParams('usage/series', { ...scope, since: f.since, until: f.until }, { group_by: by, bucket_minutes: size, series_metric: metric })];
}

export interface SeriesLoad {
  rows: SeriesRow[] | undefined;
  /** The rows are an earlier request's, kept while this one loads. */
  placeholder: boolean;
  isPending: boolean; isError: boolean; isFetching: boolean; error: unknown;
  refetch: () => void;
}

/** Windows reaching now keep up by themselves; a closed piece of the past cannot change. */
const liveFor = (p: URLSearchParams) => (p.has('until') ? false : 60_000);

type SeriesResult = { data?: SeriesRow[]; isError: boolean; isPlaceholderData: boolean; isFetching: boolean; error: unknown; refetch: () => unknown };
/** At module level, so TanStack Query keeps its answer (and the same rows array) until a result changes. */
const combineSeries = (results: SeriesResult[]): SeriesLoad => {
  const failed = results.find((r) => r.isError && r.data === undefined);
  const ready = results.length > 0 && results.every((r) => r.data !== undefined);
  return {
    rows: ready ? (results.length === 1 ? results[0].data! : results.flatMap((r) => r.data!)) : undefined,
    placeholder: results.some((r) => r.isPlaceholderData),
    isPending: !ready && !failed,
    isError: !!failed,
    isFetching: results.some((r) => r.isFetching),
    error: failed?.error ?? null,
    refetch: () => results.forEach((r) => { void r.refetch(); }),
  };
};

/** One series, from however many requests it takes, as one list. Ready only once every piece is in. */
export function useSeries(requests: URLSearchParams[] | null, enabled = true): SeriesLoad {
  return useQueries({
    queries: (requests ?? []).map((p) => ({
      queryKey: ['usage/series', p.toString()],
      enabled,
      retry: 1,
      placeholderData: keepPreviousData,
      refetchInterval: liveFor(p),
      queryFn: async ({ signal }: { signal: AbortSignal }) => (await getJson<Envelope<SeriesRow>>('usage/series', p, signal)).data ?? [],
    })),
    combine: combineSeries,
  });
}

/* ----- Harness and thread totals ----- */

/** Totals per harness for each scope, summed: one request per scope, ready once all are in. */
export function useHarnessUsage(scopes: Filters[], enabled = true) {
  return useQueries({
    queries: scopes.map((f) => {
      const params = apiParams('usage/harnesses', f);
      return {
        queryKey: ['usage/harnesses', params.toString()], enabled, retry: 1, placeholderData: keepPreviousData,
        refetchInterval: f.until ? (false as const) : 60_000,
        queryFn: async ({ signal }: { signal: AbortSignal }) => (await getJson<Envelope<HarnessUsage>>('usage/harnesses', params, signal)).data ?? [],
      };
    }),
  });
}

export type ThreadActivityMap = Map<string, { last: string; turns: number; tokens: number | null; missing: boolean }>;
const combineThreads = (results: { data?: ThreadUsage[]; isError: boolean; isPlaceholderData: boolean }[]) => {
  const failed = results.find((r) => r.isError && r.data === undefined);
  const ready = results.length > 0 && results.every((r) => r.data !== undefined);
  if (!ready) return { data: undefined, isError: !!failed, isPending: !failed, isPlaceholder: false };
  const merged = new Map<string, { last: string; turns: number; tokens: number | null; missing: boolean }>();
  for (const r of results) for (const row of r.data!) {
    const key = sourceKey(row.instance_id, row.thread_id);
    const e = merged.get(key) ?? { last: row.last_at ?? '', turns: 0, tokens: null, missing: false };
    e.turns += n(row.records);
    if ((row.last_at ?? '') > e.last) e.last = row.last_at ?? e.last;
    if (typeof row.total_tokens === 'number') e.tokens = (e.tokens ?? 0) + row.total_tokens;
    if (reportedOf(row, 'total_tokens') < n(row.records)) e.missing = true;
    merged.set(key, e);
  }
  return { data: merged, isError: false, isPending: false, isPlaceholder: results.some((r) => r.isPlaceholderData) };
}

/** What each thread did inside a window, for every scope given, added up per thread. */
export function useThreadUsage(scopes: Filters[], enabled = true, limit = 20_000) {
  return useQueries({
    queries: scopes.map((f) => {
      const params = apiParams('usage/threads', f, { limit });
      return {
        queryKey: ['usage/threads', params.toString()], enabled, retry: 1, placeholderData: keepPreviousData,
        refetchInterval: f.until ? (false as const) : 60_000,
        queryFn: async ({ signal }: { signal: AbortSignal }) => (await getJson<Envelope<ThreadUsage>>('usage/threads', params, signal)).data ?? [],
      };
    }),
    combine: combineThreads,
  });
}

const combineThreadTurns = (results: { data?: TurnRow[]; isError: boolean }[]) => ({ rows: results.flatMap((r) => r.data ?? []), done: results.every((r) => r.data !== undefined || r.isError) });

/**
 * Becomes true a moment after `ready` does, once the browser has painted what `ready` allowed. Reads that only feed
 * what is further down the page wait for it, so they never compete with the headline for the line or the main thread.
 */
export function useAfterPaint(ready: boolean, ms = 350): boolean {
  const [go, setGo] = useState(false);
  useEffect(() => {
    if (!ready || go) return;
    let timer = 0;
    const raf = typeof requestAnimationFrame === 'function' ? requestAnimationFrame(() => { timer = window.setTimeout(() => setGo(true), ms); }) : (timer = window.setTimeout(() => setGo(true), ms), 0);
    return () => { if (raf) cancelAnimationFrame(raf); window.clearTimeout(timer); };
  }, [ready, go, ms]);
  return go;
}

/**
 * Becomes true once `ready` is and the element the returned ref is put on comes within `margin` pixels of the viewport, or
 * after `idleMs` of quiet if nobody scrolls. Panels further down the page read their data only then, so opening a page
 * spends its first seconds on what is on screen.
 */
export function useWhenNear(ready: boolean, idleMs = 2_500, margin = 300): [(el: Element | null) => void, boolean] {
  const [el, setEl] = useState<Element | null>(null);
  const [go, setGo] = useState(false);
  useEffect(() => {
    if (!ready || go) return;
    const timer = window.setTimeout(() => setGo(true), idleMs);
    let io: IntersectionObserver | null = null;
    if (el && typeof IntersectionObserver === 'function') {
      io = new IntersectionObserver((entries) => { if (entries.some((e) => e.isIntersecting)) setGo(true); }, { rootMargin: `${margin}px 0px` });
      io.observe(el);
    } else if (!el) setGo(true);
    return () => { window.clearTimeout(timer); io?.disconnect(); };
  }, [ready, go, el, idleMs, margin]);
  return [setEl, go];
}

/** The first hour anything was recorded in, from the hourly activity, or null until it is known (or there is none). */
export const firstHour = (rows: { hour: string }[] | undefined): number | null => {
  const t = rows?.length ? Date.parse(rows[0].hour) : NaN;
  return Number.isFinite(t) ? t : null;
};

/** Each listed thread's own provider turns, lean, for the small per-thread lines. Read only for the threads on screen. */
export function useThreadTurns(threads: { instance_id: string; thread_id: string }[], enabled = true) {
  return useQueries({
    queries: threads.map((t) => {
      const params = apiParams('model-turns', { instance: t.instance_id }, { id: t.thread_id, shape: 'lean', limit: 5_000 });
      return {
        queryKey: ['thread-turns', params.toString()], enabled, retry: 1, staleTime: 60_000,
        queryFn: async ({ signal }: { signal: AbortSignal }) => (await getEntities<Entity>('model-turns', params, signal)).map(toTurn).filter((r) => r.thread_id === t.thread_id),
      };
    }),
    combine: combineThreadTurns,
  });
}
