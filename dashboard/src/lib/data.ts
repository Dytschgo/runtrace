import { sourceKey } from './entities';
import { hasTurnUsage } from './entities';
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { keepPreviousData, useQueries, useQuery, useQueryClient } from '@tanstack/react-query';
import { tokensByKey, type ThreadTokens, type ToolCoverage, type ToolStat, type ToolSummary } from './analytics';
import { ApiError, getEntities, getJson, scanHourly, scanPages } from './api';
import type { CollectorHealth } from './collection';
import { costPollInterval, parseCostProgress, progressSignature, type CostProgress } from './costProgress';
import { toAgent, toThread, toTool, toTurn, turnMs, type TurnRow } from './entities';
import { apiParams, resolveFilters, type Filters, DEFAULT_RANGE } from './filters';
import { fromQueries, type Load, type LoadState } from './load';
import { assignModelColors } from './modelColors';
import type { Entity, Envelope, HourRow, KindCount, ModelRow, QualityRow, StorageResponse, UsageRow } from './types';
import { useUrl } from './url';

const clockListeners = new Set<() => void>();
let clockTimer = 0;
const readMinute = () => Math.floor(Date.now() / 60_000) * 60_000;

/** The current minute, as state. Without it a rolling window only moves when something else happens to render. */
export function useMinute() {
  return useSyncExternalStore((cb) => {
    clockListeners.add(cb);
    if (!clockTimer) clockTimer = window.setInterval(() => clockListeners.forEach((l) => l()), 5_000);
    return () => {
      clockListeners.delete(cb);
      if (!clockListeners.size) { window.clearInterval(clockTimer); clockTimer = 0; }
    };
  }, readMinute);
}

export function useFilters(): Filters {
  const { params, page } = useUrl();
  const minute = useMinute();
  // Every page opens on the same default window, so moving between pages never changes what is counted. Search looks through everything.
  return useMemo(() => resolveFilters(params, minute, page === 'Search' ? undefined : DEFAULT_RANGE), [params, minute, page]);
}

/** Windows reaching now keep up by themselves. A closed window in the past cannot change. */
const liveEvery = (f: Filters) => (f.until ? false : 60_000);

export const toCounts = (rows: KindCount[] | undefined) => {
  const m: Record<string, number> = {};
  for (const r of rows ?? []) m[r.kind] = r.count;
  return m;
};

const overviewKey = (f: Filters) => ['overview', apiParams('overview', f).toString()];
const fetchOverview = async (f: Filters, signal?: AbortSignal) =>
  toCounts((await getJson<Envelope<KindCount>>('overview', apiParams('overview', f), signal)).data);

export function useOverview(f: Filters, enabled = true) {
  return useQuery({ queryKey: overviewKey(f), enabled, placeholderData: keepPreviousData, refetchInterval: liveEvery(f), queryFn: ({ signal }) => fetchOverview(f, signal) });
}
export function useOverviews(list: Filters[], enabled = true) {
  return useQueries({ queries: list.map((f) => ({ queryKey: overviewKey(f), enabled, queryFn: ({ signal }: { signal: AbortSignal }) => fetchOverview(f, signal) })) });
}

export function useHourly(f: Filters) {
  return useQuery({
    queryKey: ['hourly', apiParams('activity/hourly', f).toString()],
    placeholderData: keepPreviousData,
    refetchInterval: liveEvery(f),
    queryFn: ({ signal }) => scanHourly<HourRow>(apiParams('activity/hourly', f), signal),
  });
}

export function useModels(f: Filters, enabled = true) {
  return useQuery({
    enabled,
    queryKey: ['models', apiParams('models', f).toString()],
    placeholderData: keepPreviousData,
    refetchInterval: liveEvery(f),
    queryFn: async ({ signal }) => (await getJson<Envelope<ModelRow>>('models', apiParams('models', f), signal)).data ?? [],
  });
}

const MODEL_ORDER_KEY = 'runtrace.modelOrder';
const rememberedModels = (): string[] => {
  try {
    const list = JSON.parse(localStorage.getItem(MODEL_ORDER_KEY) ?? '[]');
    return Array.isArray(list) ? list.filter((m) => typeof m === 'string') : [];
  } catch { return []; }
};

/**
 * Model colours, busiest first. They follow all-time rank, so filtering never repaints a model.
 * The last known order is remembered, so the first paint has its colours before the slow all-time totals arrive.
 */
export function useModelSlots(enabled = true) {
  const { data } = useModels({}, enabled);
  return useMemo(() => {
    if (!data) return assignModelColors(rememberedModels());
    const ranked = [...data].sort((a, b) => (b.total_tokens ?? -1) - (a.total_tokens ?? -1) || b.observed_runs - a.observed_runs);
    const order = ranked.flatMap((m) => (m.model ? [m.model] : []));
    try { localStorage.setItem(MODEL_ORDER_KEY, JSON.stringify(order)); } catch { /* Only a head start, so it can be lost. */ }
    return assignModelColors(order);
  }, [data]);
}

const addUp = (rows: Record<string, unknown>[], key: string) => {
  const merged = new Map<string, Record<string, unknown>>();
  for (const row of rows) {
    const id = String(row[key]);
    const into = merged.get(id);
    if (!into) { merged.set(id, { ...row }); continue; }
    for (const [k, v] of Object.entries(row)) if (typeof v === 'number') into[k] = (typeof into[k] === 'number' ? (into[k] as number) : 0) + v;
  }
  return [...merged.values()];
};

/** The API takes one model or project at a time, so a selection of several asks for each and adds the answers up. */
/** Hours for several scopes added together. Ready only when every scope has loaded, so a partial sum is never shown. */
export function useHourlyMany(list: Filters[]): Load<HourRow[]> {
  return useQueries({
    queries: list.map((f) => ({ queryKey: ['hourly', apiParams('activity/hourly', f).toString()], queryFn: ({ signal }: { signal: AbortSignal }) => scanHourly<HourRow>(apiParams('activity/hourly', f), signal) })),
    combine: (results) => fromQueries(results, (lists) => addUp(lists.flat() as unknown as Record<string, unknown>[], 'hour') as unknown as HourRow[]),
  });
}
/** Tool counts for several scopes added together. Ready only when every scope has loaded. */
export function useToolAggregatesMany(list: Filters[]): Load<ToolStat[]> {
  return useQueries({
    queries: list.map((f) => ({ queryKey: ['usage/tools', apiParams('usage/tools', f).toString()], retry: false, queryFn: async ({ signal }: { signal: AbortSignal }) => (await getJson<Envelope<ToolStat>>('usage/tools', apiParams('usage/tools', f), signal)).data ?? [] })),
    combine: (results) => fromQueries(results, (lists) => (addUp(lists.flat() as unknown as Record<string, unknown>[], 'name') as unknown as ToolStat[]).sort((a, b) => b.calls - a.calls)),
  });
}

export function useProjects(f: Filters = {}) {
  const params = apiParams('projects', f, { limit: 500 });
  return useQuery({
    queryKey: ['projects', params.toString()],
    refetchInterval: 120_000,
    queryFn: async ({ signal }) => (await getJson<Envelope<Entity>>('projects', params, signal)).data ?? [],
  });
}

/** Rows per page for preview scans. Each read costs about the same at any size, so fewer, bigger pages are much faster. */
export const BIG_PAGE = 5_000;
const THREAD_MAX = 20_000;
export function useThreads(f: Pick<Filters, 'project' | 'instance' | 'status'>, enabled = true) {
  const params = apiParams('threads', f);
  return useQuery({
    queryKey: ['threads', params.toString()],
    enabled,
    refetchInterval: 120_000,
    queryFn: ({ signal }) => scanPages('threads', params, toThread, THREAD_MAX, signal, BIG_PAGE),
  });
}

const AGENT_MAX = 20_000;
export function useAgents(f: Pick<Filters, 'project' | 'instance' | 'status'>, enabled = true) {
  const params = apiParams('agents', f);
  return useQuery({
    enabled,
    queryKey: ['agents', params.toString()],
    queryFn: ({ signal }) => scanPages('agents', params, toAgent, AGENT_MAX, signal, BIG_PAGE),
  });
}

const TURN_MAX = 50_000;
/** Turns come lean: only the fields a chart or list reads, with the provider already worked out. About half the bytes of the stored record. */
const LEAN = { shape: 'lean' } as const;

// A failed history scan cannot replace a successful recent window with a shorter prefix.
async function readTurns(params: URLSearchParams, signal: AbortSignal) {
  const result = await scanPages('model-turns', params, toTurn, TURN_MAX, signal, BIG_PAGE);
  if (result.failed) throw new ApiError('server', 'Could not read the rest of the model turns.');
  return result;
}

/** Provider turns hold no content and come lean, so they are cheap to read whole. */
export function useModelTurns(f: Filters, enabled = true) {
  const params = apiParams('model-turns', f, LEAN);
  return useQuery({
    queryKey: ['model-turns', params.toString()],
    enabled,
    queryFn: ({ signal }) => readTurns(params, signal),
  });
}

const TAIL = 200;
const RECENT_DAYS = 15;
/**
 * Every turn in scope, kept current. The last two weeks come first, which covers the default window and what it compares with,
 * and the whole history follows in the background. After that only the newest page is read, so a page left open stays true
 * without re-reading thousands of rows, and the headline, list and chart all move together.
 * New turns build up between polls, and a full page with nothing already known means some were missed, so history is read again.
 */
export function useLiveTurns(f: Pick<Filters, 'project' | 'instance' | 'status'>, enabled = true, holdHistory = false) {
  const [coversFrom] = useState(() => Math.floor((Date.now() - RECENT_DAYS * 86_400_000) / 3_600_000) * 3_600_000);
  const recentParams = apiParams('model-turns', { project: f.project, instance: f.instance, status: f.status, since: new Date(coversFrom).toISOString() }, LEAN);
  const recent = useQuery({
    queryKey: ['turns-recent', recentParams.toString()],
    enabled,
    queryFn: ({ signal }) => readTurns(recentParams, signal),
  });
  // The whole history can wait while what is on screen loads, as long as the recent turns cover the window.
  const all = useModelTurns({ project: f.project, instance: f.instance, status: f.status }, enabled && !recent.isPending && !holdHistory);
  const queryClient = useQueryClient();
  const params = apiParams('model-turns', { project: f.project, instance: f.instance, status: f.status }, { limit: TAIL, ...LEAN });
  const tailKey = ['turn-tail', params.toString()];
  const tail = useQuery({
    queryKey: tailKey,
    enabled: !!(all.data || recent.data),
    refetchInterval: 60_000,
    queryFn: async ({ signal }) => {
      const fresh = (await getEntities<Entity>('model-turns', params, signal)).map(toTurn);
      const inHistory = new Set((all.data?.rows ?? recent.data?.rows ?? []).map((t) => t.id));
      const kept = (queryClient.getQueryData<TurnRow[]>(tailKey) ?? []).filter((t) => !inHistory.has(t.id));
      const known = new Set([...inHistory, ...kept.map((t) => t.id)]);
      // A gap can only be judged against rows already read: with the history still on its way (or the recent days
      // empty) the newest page overlaps nothing yet, and asking for the history again would read it twice.
      if (fresh.length >= TAIL && inHistory.size > 0 && !fresh.some((t) => known.has(t.id))) {
        if (all.data) void all.refetch();
        else void recent.refetch();
      }
      const merged = new Map(kept.map((t) => [t.id, t]));
      for (const t of fresh) merged.set(t.id, t);
      return [...merged.values()];
    },
  });
  const rows = useMemo(() => {
    const base = all.data?.rows ?? recent.data?.rows ?? [];
    if (!tail.data?.length) return base;
    const merged = new Map(base.map((t) => [t.id, t]));
    for (const t of tail.data) merged.set(t.id, t);
    return [...merged.values()];
  }, [all.data, recent.data, tail.data]);
  /**
   * Whether the turns read so far cover a window that starts at `since` (milliseconds; -Infinity for all history). The one
   * place that answers it, so every page agrees:
   *   ready    the loaded history covers the requested window
   *   failed   a failed or capped history read leaves some of the window uncovered
   *   loading  otherwise, including while the whole history is held back for what is on screen
   */
  const coverage = useCallback((since: number): LoadState => {
    const data = all.data ?? recent.data;
    if (all.data?.complete) return 'ready';
    if (data && !data.complete) {
      const oldest = data.rows.at(-1);
      // A cap can split turns at the same timestamp, so the boundary itself is incomplete.
      if (oldest && since > turnMs(oldest)) return 'ready';
    }
    if (all.data) return 'failed';
    if (since >= coversFrom) {
      if (recent.data?.complete) return 'ready';
      return all.isError && (recent.isError || recent.data) ? 'failed' : 'loading';
    }
    return all.isError ? 'failed' : 'loading';
  }, [all.data, all.isError, recent.data, recent.isError, coversFrom]);
  return { all, recent, rows, coversFrom, coverage };
}

/** Token totals per thread, adding only turns that reported usage. */
export function useThreadTokens(f: Pick<Filters, 'project' | 'instance' | 'status'>, enabled = true): Map<string, ThreadTokens> {
  const turns = useModelTurns({ project: f.project, instance: f.instance, status: f.status }, enabled);
  return useMemo(() => tokensByKey(turns.data?.rows ?? [], (t) => sourceKey(t.instance_id, t.thread_id), (t) => t.total, hasTurnUsage), [turns.data]);
}

export function useUsage(dimension: 'projects' | 'machines', f: Filters, enabled = true) {
  const route = `usage/${dimension}`;
  const params = apiParams(route, f);
  return useQuery({
    enabled,
    queryKey: [route, params.toString()],
    retry: false,
    queryFn: async ({ signal }) => (await getJson<Envelope<UsageRow>>(route, params, signal)).data ?? [],
  });
}

export const TOOL_SAMPLE = 1000;
export const TOOL_ALL = 200_000;
const AUTO_FULL_SCAN = 10_000;
export function useToolScan(f: Filters, max = TOOL_SAMPLE, enabled = true, onProgress?: (rows: number) => void) {
  const params = apiParams('tool-calls', f);
  return useQuery({
    queryKey: ['tools', params.toString(), max],
    enabled,
    // The sample is one page, so it is one read rather than two in a row.
    queryFn: ({ signal }) => scanPages('tool-calls', params, toTool, max, signal, TOOL_SAMPLE, onProgress),
  });
}

/** Aggregate metadata across all matching stored calls without fetching their content. */
export function useToolAggregates(f: Filters, enabled = true) {
  const params = apiParams('usage/tools', f);
  return useQuery({
    enabled,
    queryKey: ['usage/tools', params.toString()], retry: false,
    placeholderData: keepPreviousData,
    // Refreshed with the daily chart, so the headline, categories and chart never drift apart in a window reaching now.
    refetchInterval: liveEvery(f),
    queryFn: async ({ signal }) => (await getJson<Envelope<ToolStat>>('usage/tools', params, signal)).data ?? [],
  });
}

/**
 * Shows the newest calls at once, then swaps in the full history when it arrives. Above the
 * automatic limit, reading everything waits for the person to ask, because each row carries its content.
 */
/**
 * States: the sample is shown; it is complete, or more exist. Then the full read waits for the total, starts by itself
 * (up to the automatic limit) or waits for "Analyze all"; it reads with progress, and either replaces the sample or fails.
 * A failed full read keeps the larger available prefix on screen and can be retried.
 */
export function useToolAnalysis(f: Filters, forceAll = false) {
  const sample = useToolScan(f);
  const incomplete = sample.data?.complete === false;
  const total = useOverview(f, incomplete).data?.tool;
  const wantsFull = incomplete && (forceAll || (total !== undefined && total <= AUTO_FULL_SCAN));
  // Progress belongs to one filter, so a new read starts from zero rather than the last read's count.
  const scope = apiParams('tool-calls', f).toString();
  const [progress, setProgress] = useState<{ scope: string; rows: number }>({ scope, rows: 0 });
  const full = useToolScan(f, TOOL_ALL, wantsFull, (rows) => setProgress({ scope, rows }));
  const failed = wantsFull && !full.isFetching && (full.isError || full.data?.failed === true);
  const sampleHasMore = full.data?.failed && sample.data && full.data.scanned < sample.data.scanned;
  return {
    query: full.data && !sampleHasMore ? full : sample,
    reading: wantsFull && full.isFetching,
    progress: progress.scope === scope ? progress.rows : 0,
    total,
    failed,
    retryFull: () => { void full.refetch(); },
  };
}

/** One page of the record feed, of every kind or of one kind, filtered by the service so each page is full. */
export function useTimelinePage(f: Filters, limit: number, offset: number, kind?: string) {
  const params = apiParams('timeline', f, { limit, offset, include_content: 'false', kind });
  return useQuery({
    queryKey: ['timeline', params.toString()],
    queryFn: ({ signal }) => getEntities<Entity>('timeline', params, signal),
  });
}

export function useLatestRecord(f: Filters = {}) {
  const params = apiParams('timeline', f, { limit: 1, include_content: 'false' });
  return useQuery({
    queryKey: ['latest', params.toString()],
    refetchInterval: 60_000,
    queryFn: async ({ signal }) => (await getEntities<Entity>('timeline', params, signal))[0] ?? null,
  });
}

/** Field coverage of every tool call, and redaction categories of every tool call and sub-agent, counted by the service. */
export interface FieldReport { tools: ToolCoverage | null; redactions: { category: string; records: number }[] }
export function useFieldReport(f: Filters = {}) {
  const params = apiParams('data-quality/fields', f);
  return useQuery({
    queryKey: ['data-quality/fields', params.toString()],
    queryFn: async ({ signal }) => {
      const r = await getJson<Partial<FieldReport>>('data-quality/fields', params, signal);
      return { tools: r.tools ?? null, redactions: r.redactions ?? [] } satisfies FieldReport;
    },
  });
}

export function useQuality(f: Filters = {}) {
  const params = apiParams('data-quality', f);
  return useQuery({
    queryKey: ['data-quality', params.toString()],
    queryFn: ({ signal }) => getJson<QualityReport>('data-quality', params, signal),
    select: (report) => report.data ?? [],
  });
}

interface QualityCheckpoint { instance_id: string; project_id?: string; source_updated_at: string; last_successful_sync_at: string }
interface QualityReport extends Envelope<QualityRow> {
  scope_reason?: string;
  checkpoints?: QualityCheckpoint[];
  project_checkpoints?: QualityCheckpoint[];
  missing_thread_relationships?: number;
  sync_progress?: { project_id?: string; project_position?: number; projects_discovered?: number; projects_completed_this_pass?: number; committed_changes_in_project?: number; state?: string }[];
  import_reports?: { project_errors?: { project_id: string; error_category: string }[]; skipped_incomplete_or_purged?: number; unchanged_source_rows_skipped?: number }[];
}
export function useQualityReport(f: Filters = {}) {
  const params = apiParams('data-quality', f);
  return useQuery({ queryKey: ['data-quality', params.toString()], refetchInterval: 15_000, queryFn: ({ signal }) => getJson<QualityReport>('data-quality', params, signal) });
}
export function useCollectorReadiness() {
  return useQuery({ queryKey: ['collector-ready'], refetchInterval: 15_000, retry: false,
    queryFn: async ({ signal }) => {
      const response = await fetch('/health/ready', { signal });
      if (response.status === 503) {
        const failure = await response.json().catch(() => null);
        if (failure?.database_wake_failed_at) throw new Error('database_unavailable');
      }
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      return await response.json() as { ready?: boolean; poll_seconds?: number; collector?: CollectorHealth; sync?: { peers?: unknown } };
    },
  });
}

export function useStorage(f: Filters = {}) {
  const params = apiParams('storage', f);
  return useQuery({ queryKey: ['storage', params.toString()], retry: false, queryFn: ({ signal }) => getJson<StorageResponse>('storage', params, signal) });
}

export type QuotaRoute = 'quota/current' | 'quota/live' | 'quota/windows' | 'quota/resets' | 'quota/notifications';
/** Quota readings over a span, for drawing how each window filled. Refreshed with every sync. */
export function useQuotaSamples(since: string) {
  const f = useFilters();
  const params = apiParams('quota/samples', { instance: f.instance, status: f.status, since });
  return useQuery({ queryKey: ['quota/samples', params.toString()], placeholderData: keepPreviousData, refetchInterval: 60_000, queryFn: ({ signal }) => getJson<Envelope<Record<string, unknown>>>('quota/samples', params, signal) });
}

export function useQuota(route: QuotaRoute, enabled = true) {
  const f = useFilters();
  const params = apiParams(route, { instance: f.instance, status: f.status });
  return useQuery({ queryKey: [route, params.toString()], enabled, refetchInterval: 60_000, queryFn: ({ signal }) => getJson<Envelope<Record<string, unknown>>>(route, params, signal) });
}

export function useHealth() {
  return useQuery({
    queryKey: ['health'],
    refetchInterval: 30_000,
    retry: false,
    queryFn: async ({ signal }) => {
      const res = await fetch('/health/live', { signal });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      return (await res.json()) as { status: string };
    },
  });
}

/** Every tool call in the window, summarised by the service, so headline rates never come from the loaded sample. */
export function useToolSummary(f: Filters, enabled = true) {
  const params = apiParams('usage/tools', f);
  return useQuery({
    enabled,
    queryKey: ['usage/tool-summary', params.toString()], retry: false,
    placeholderData: keepPreviousData,
    refetchInterval: liveEvery(f),
    queryFn: async ({ signal }) => (await getJson<Envelope<ToolSummary>>('usage/tool-summary', params, signal)).data?.[0] ?? null,
  });
}

export interface ToolHour { hour: string; completed: number; cancelled: number; failed: number; running: number; unknown: number }

/** Tool calls per hour by status across the whole window, for the daily chart. Older services answer 404, and the page then draws the loaded calls. */
export function useToolHours(f: Filters, enabled = true) {
  const params = apiParams('usage/tool-hours', f);
  return useQuery({
    enabled, retry: false,
    queryKey: ['usage/tool-hours', params.toString()],
    placeholderData: keepPreviousData,
    refetchInterval: liveEvery(f),
    queryFn: ({ signal }) => scanHourly<ToolHour>(params, signal, 'usage/tool-hours'),
  });
}

/** The overview's provider-turn row: cost totals, their parts and how many turns each pricing status covers. */
export function useCostOverview(f: Filters) {
  const params = apiParams('overview', f);
  return useQuery({
    queryKey: ['overview-raw', params.toString()],
    refetchInterval: liveEvery(f),
    queryFn: async ({ signal }) => (await getJson<Envelope<KindCount & Record<string, unknown>>>('overview', params, signal)).data?.find((r) => r.kind === 'model_turn') ?? null,
  });
}

/** Coverage includes legacy session blocks. Each status reports how many to exclude from provider turns. */
export function useCostCoverage(f: Filters) {
  const params = apiParams('cost/coverage', f);
  return useQuery({
    queryKey: ['cost/coverage', params.toString()],
    refetchInterval: liveEvery(f),
    queryFn: async ({ signal }) => (await getJson<Envelope<{ cost_status: string; count: number; session_log_blocks?: number }>>('cost/coverage', params, signal)).data ?? [],
  });
}

export interface PriceRate { model: string; provider: string; effective_from: string; retrieved_at?: string; source?: string; usd_per_million: Record<string, number>; long_context?: { min_input_tokens: number; usd_per_million: Record<string, number> } }
export interface PriceCatalog { version?: string; currency?: string; rates?: PriceRate[]; billing?: Record<string, unknown> }
/** The versioned price catalog the service values turns with. It changes only with a release, so it is read once. */
export function usePrices(enabled = true) {
  return useQuery({ queryKey: ['cost/prices'], enabled, staleTime: Infinity, queryFn: ({ signal }) => getJson<PriceCatalog>('cost/prices', undefined, signal) });
}

/** What one thread cost: its turns, tool calls and runs with attempts, newest first, and a summary of the whole thread. */
export function useThreadCost(id: string, f: Pick<Filters, 'instance'>, enabled = true) {
  const params = apiParams('cost/thread', f, { limit: 500 });
  return useQuery({
    queryKey: ['thread-cost', id, params.toString()],
    enabled,
    queryFn: ({ signal }) => getJson<import('./cost').ThreadCost>(`threads/${encodeURIComponent(id)}/cost`, params, signal),
  });
}

/** Two runs side by side, worked out by the service. */
export function useCompareRuns(first: import('./compare').RunId, second: import('./compare').RunId | null) {
  const params = new URLSearchParams({ id: first.id, other: second?.id ?? '' });
  if (first.instance) params.set('instance', first.instance);
  if (second?.instance) params.set('other_instance', second.instance);
  return useQuery({
    queryKey: ['compare/threads', params.toString()],
    enabled: !!second,
    queryFn: ({ signal }) => getJson<import('./compare').Comparison>('compare/threads', params, signal),
  });
}

/** True a moment after the page has loaded and gone quiet, so a request that is not needed for the first paint waits for it. */
export function useAfterLoad(delayMs = 1_500): boolean {
  const [go, setGo] = useState(false);
  useEffect(() => {
    if (go) return;
    let timer = 0;
    const start = () => { timer = window.setTimeout(() => setGo(true), delayMs); };
    if (document.readyState === 'complete') start();
    else addEventListener('load', start, { once: true });
    return () => { removeEventListener('load', start); window.clearTimeout(timer); };
  }, [go, delayMs]);
  return go;
}

/**
 * Progress of the service's scan for exact per-request costs. Read after the page has loaded, every 15 s while it runs and
 * not at all once it is done, while the tab is hidden, or when the service has no such route (an older service answers
 * 400, 404 or 405, or a page that is not JSON); those read as null. `lastMoved` is when the committed files last changed.
 */
export function useCostProgress(enabled: boolean) {
  const loaded = useAfterLoad();
  const query = useQuery<CostProgress | null>({
    queryKey: ['cost/progress'],
    enabled: enabled && loaded,
    retry: false,
    staleTime: 10_000,
    refetchOnWindowFocus: true,
    refetchInterval: (q) => costPollInterval(q.state.data),
    queryFn: async ({ signal }) => {
      const res = await fetch('/api/v1/cost/progress', { signal, headers: { Accept: 'application/json' } });
      if (res.status === 400 || res.status === 404 || res.status === 405) return null;
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      try { return parseCostProgress(await res.json()); } catch { return null; }
    },
  });
  const moved = useRef<{ sig: string; at: number }>({ sig: '', at: 0 });
  const sig = progressSignature(query.data);
  if (sig && moved.current.sig !== sig) moved.current = { sig, at: query.dataUpdatedAt || Date.now() };
  return { progress: query.data ?? null, lastMoved: sig ? moved.current.at : undefined, query };
}
