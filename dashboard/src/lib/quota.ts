const MINUTE = 60_000;
/** With this much left or less, a window is marked so it is seen before it refuses work. */
export const QUOTA_LOW = 20;
/** What is left of a window, from what was used. Over-quota readings above 100 leave nothing. */
export const leftOf = (used: number) => Math.min(100, Math.max(0, 100 - used));
const HOUR = 60 * MINUTE;

export interface QuotaReading { at: number; used: number; resetAt: number | null }
export const MAX_QUOTA_GAP = 20 * MINUTE;
export interface TrackGap { start_epoch_ms: number; end_epoch_ms: number }
/** Never join a long unobserved interval or carry a reading beyond its reset. */
export function quotaTrack(readings: QuotaReading[], from: number, until: number): { segments: QuotaReading[][]; gaps: TrackGap[] } {
  const sorted = readings.filter((p) => Number.isFinite(p.at) && Number.isFinite(p.used) && p.at <= until).sort((a, b) => a.at - b.at);
  const points = sorted.filter((p) => p.at >= from);
  const previous = sorted.filter((p) => p.at < from).at(-1);
  if (previous && from - previous.at <= MAX_QUOTA_GAP && (previous.resetAt === null || previous.resetAt > from)) points.unshift({ ...previous, at: from });
  if (!points.length) return { segments: [], gaps: [{ start_epoch_ms: from, end_epoch_ms: until }] };
  const segments: QuotaReading[][] = [[points[0]]];
  const gaps: TrackGap[] = [];
  if (points[0].at > from) gaps.push({ start_epoch_ms: from, end_epoch_ms: points[0].at });
  for (let i = 1; i < points.length; i++) {
    const prior = points[i - 1]; const next = points[i];
    const crossedReset = prior.resetAt !== null && prior.resetAt <= next.at && prior.resetAt !== next.resetAt;
    if (next.at - prior.at > MAX_QUOTA_GAP || crossedReset) {
      gaps.push({ start_epoch_ms: prior.at, end_epoch_ms: next.at });
      segments.push([next]);
    } else segments.at(-1)!.push(next);
  }
  const last = points.at(-1)!;
  const observedUntil = Math.min(until, last.resetAt ?? until);
  if (until - last.at > MAX_QUOTA_GAP || observedUntil < until) gaps.push({ start_epoch_ms: last.at, end_epoch_ms: until });
  else if (observedUntil > last.at) segments.at(-1)!.push({ ...last, at: observedUntil });
  return { segments, gaps };
}
/** One point of the service's forecast, as percentages used: the expected figure and a heuristic band around it. */
export interface ForecastPoint { at: number; used: number; lower: number; upper: number }
/**
 * The service's projection of one window (`forecast` on /quota/current and /quota/live). Null when the window has expired
 * or the readings needed to project it are missing, which is said as "no forecast", never as a figure.
 */
export interface Forecast {
  asOf: number;
  current: number;
  at1h: ForecastPoint | null;
  at3h: ForecastPoint | null;
  atReset: ForecastPoint | null;
  /** When the projection crosses the limit before the reset, or null when it does not (or already has). */
  limitHitAt: number | null;
  /** Whether fresh, sustained use backs a warning within two hours and before the reset. */
  supported: boolean;
  /** The crossing at a faster (earliest) and slower (latest) pace; latest is null when the slower pace lasts to the reset. */
  limitBand: { earliest: number; latest: number | null } | null;
  /** The smoothed recent pace carried through the reset, as percent used (capped at 100), or null without a pace. */
  ifPace: number | null;
  samples: number | null;
  historicalWindows: number | null;
}

const point = (v: unknown): ForecastPoint | null => {
  if (!v || typeof v !== 'object') return null;
  const r = v as Record<string, unknown>;
  const at = time(r.at); const used = num(r.used_percentage);
  if (at === null || used === null) return null;
  return { at, used, lower: num(r.lower_used_percentage) ?? used, upper: num(r.upper_used_percentage) ?? used };
};

export function readForecast(v: unknown): Forecast | null {
  if (!v || typeof v !== 'object') return null;
  const r = v as Record<string, unknown>;
  const asOf = time(r.as_of);
  const current = num(r.current_used_percentage);
  if (asOf === null || current === null) return null;
  const coverage = (r.coverage && typeof r.coverage === 'object' ? r.coverage : {}) as Record<string, unknown>;
  return {
    asOf, current,
    at1h: point(r.at_1h), at3h: point(r.at_3h), atReset: point(r.at_reset),
    limitHitAt: time(r.limit_hit_at),
    supported: r.limit_hit_supported === true,
    limitBand: (() => {
      const b = (r.limit_hit_band && typeof r.limit_hit_band === 'object' ? r.limit_hit_band : null) as Record<string, unknown> | null;
      const earliest = b ? time(b.earliest_at) : null;
      return earliest === null ? null : { earliest, latest: b ? time(b.latest_at) : null };
    })(),
    ifPace: num(r.if_pace_continues_at_reset_used_percentage),
    samples: num(coverage.samples),
    historicalWindows: num(coverage.historical_windows),
  };
}

/** A forecast point as what would be left: the band turns round, because more used is less left. */
export const leftBand = (p: ForecastPoint) => ({ left: leftOf(p.used), low: leftOf(p.upper), high: leftOf(p.lower) });

/** A warning the service stands behind: the limit is hit before the reset, still ahead, and backed by sustained use. */
export const warns = (f: Forecast | null, now: number): f is Forecast & { limitHitAt: number } => !!f && f.supported && f.limitHitAt !== null && f.limitHitAt > now;

/**
 * "If you keep going like this", for one running window, as data the Quota page words. A limit time is never a promise:
 * it comes with how far a faster or slower pace would move it, rounded to five minutes. A measurement of the forecast
 * found the one-hour level within five points 60–68% of the time while the exact crossing time was often off.
 */
export type KeepGoing =
  | { kind: 'none' }
  | { kind: 'reached'; used: number }
  | { kind: 'hit'; used: number; at: number; give: number | null; earliest: number | null; latest: number | null; projected: ForecastPoint | null }
  | { kind: 'maybe'; used: number; at: number; projected: ForecastPoint | null }
  | { kind: 'lasts'; used: number; projected: ForecastPoint | null; pace: number | null };

const FIVE = 5 * MINUTE;
export function keepGoing(f: Forecast | null, used: number | null, now: number): KeepGoing {
  if (!f) return { kind: 'none' };
  const current = Math.max(used ?? f.current, f.current);
  if (current >= 100) return { kind: 'reached', used: 100 };
  const projected = f.atReset;
  if (warns(f, now)) {
    const at = f.limitHitAt;
    const earliest = f.limitBand?.earliest ?? null;
    const latest = f.limitBand?.latest ?? null;
    // How far either pace moves the time; open-ended when the slower pace never reaches the limit before the reset.
    const spread = latest === null ? (earliest === null ? null : at - earliest) : Math.max(at - (earliest ?? at), latest - at);
    const give = spread === null ? null : Math.max(FIVE, Math.ceil(spread / FIVE) * FIVE);
    return { kind: 'hit', used: current, at, give: latest === null ? null : give, earliest, latest, projected };
  }
  if (f.limitHitAt !== null && f.limitHitAt > now) return { kind: 'maybe', used: current, at: f.limitHitAt, projected };
  return { kind: 'lasts', used: current, projected, pace: f.ifPace };
}

type Row = Record<string, unknown>;
const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
const time = (v: unknown) => { const t = typeof v === 'string' ? Date.parse(v) : NaN; return Number.isFinite(t) ? t : null; };
const text = (v: unknown) => (typeof v === 'string' && v ? v : null);

/** Windows by their stored names, the way T3 labels them. */
const WINDOW_NAMES: Record<string, string> = { five_hour: '5-hour', seven_day: 'Weekly', weekly: 'Weekly', daily: 'Daily', usage_window: 'Usage window', primary: '5-hour', secondary: 'Weekly' };
export function windowName(w: unknown): string {
  if (typeof w !== 'string' || !w) return 'Window';
  const model = /^seven_day_(.+)$/.exec(w);
  if (model) return `Weekly · ${model[1].charAt(0).toUpperCase()}${model[1].slice(1).replace(/_/g, ' ')}`;
  return WINDOW_NAMES[w] ?? w.replace(/_/g, ' ');
}

/** A window's name: the common ones by their id, others as the harness labels them. */
export const windowLabel = (window: string, label: string | null) => WINDOW_NAMES[window] ?? label ?? windowName(window);

export interface QuotaWindow {
  window: string;
  /** The harness's own name for it, when it gave one. */
  label: string | null;
  used: number | null;
  resetAt: number | null;
  minutes: number | null;
  /** When this figure was read, by T3 or by the agent itself. */
  readAt: number | null;
  /** The service's projection for this window, or null when it has none. */
  forecast: Forecast | null;
}
export interface ResetCredits { available: number | null; nextExpiresAt: number | null; options: { label: string; description: string | null; available: number | null; expiresAt: number | null }[] }
export interface QuotaCard {
  /** The name quota is stored under: claude, codex, grok… */
  key: string;
  /** The harness that spends it, as T3 names it. */
  harness: string;
  plan: string | null;
  /** When T3, or Runtrace for a harness T3 does not check, last asked this harness, if either did. */
  checkedAt: number | null;
  checkedBy: 't3' | 'runtrace' | null;
  windows: QuotaWindow[];
  credits: ResetCredits | null;
}
/** A harness that has no limits to show, and why: it runs locally, its provider sends no figures, or the check failed. */
export interface SilentHarness { harness: string; why: string; kind: 'local' | 'none' | 'failed'; plan: string | null }

/**
 * One card per harness with limits. T3's live answer says which windows a harness has; each window shows the newest figure,
 * T3's or the agent's own reading, whichever came later. A harness T3 does not know keeps the stored readings alone.
 */
export function quotaCards(current: Row[], live: Row[], harnessOf: (key: string) => string): { cards: QuotaCard[]; silent: SilentHarness[] } {
  const stored = new Map<string, Row[]>();
  for (const r of current) {
    const key = String(r.provider ?? 'agent');
    stored.set(key, [...(stored.get(key) ?? []), r]);
  }
  const fromStored = (r: Row): QuotaWindow => ({
    window: String(r.window ?? 'window'),
    label: null,
    used: num(r.used_percentage) ?? (num(r.remaining_percentage) !== null ? 100 - (r.remaining_percentage as number) : null),
    resetAt: time(r.reset_at),
    minutes: num(r.window_minutes),
    readAt: time(r.sampled_at),
    forecast: readForecast(r.forecast),
  });
  const cards: QuotaCard[] = [];
  const silent: SilentHarness[] = [];
  const seen = new Set<string>();
  for (const h of live) {
    const key = text(h.quota_key) ?? String(h.harness);
    const harness = text(h.harness) ?? key;
    const windows = Array.isArray(h.windows) ? (h.windows as Row[]) : [];
    if (!windows.length) {
      const u = (h.unavailable ?? null) as Row | null;
      const why = u?.reason === 'probeFailed' ? `The check failed${text(u.message) ? `: ${text(u.message)}` : ''}`
        : text(u?.message) ?? (h.reports_limits === false ? 'Nothing checks its limits' : u?.reason === 'unsupported' ? 'Its limits cannot be read' : 'Reported no limits');
      const kind = u?.reason === 'local' ? 'local' : u?.reason === 'probeFailed' ? 'failed' : 'none';
      // A harness with stored readings still gets its card; the reason is only for those with nothing at all.
      if (!stored.has(key)) { silent.push({ harness, why, kind, plan: text(h.plan) }); continue; }
    }
    seen.add(key);
    const checkedAt = time(h.checked_at);
    const own = new Map((stored.get(key) ?? []).map((r) => [String(r.window), r]));
    const list = windows.length ? windows.map((w): QuotaWindow => {
      const mine: QuotaWindow = { window: String(w.window), label: text(w.label), used: num(w.used_percentage), resetAt: time(w.reset_at), minutes: num(w.window_minutes), readAt: checkedAt, forecast: readForecast(w.forecast) };
      const theirs = own.get(mine.window);
      const other = theirs ? fromStored(theirs) : null;
      // The figure is the newer reading; the forecast is the newer projection, whichever answer carried it.
      const chosen = other && other.readAt !== null && (mine.readAt === null || other.readAt > mine.readAt) ? { ...other, label: mine.label } : mine;
      const forecasts = [mine.forecast, other?.forecast ?? null].filter((f): f is Forecast => f !== null).sort((a, b) => b.asOf - a.asOf);
      return { ...chosen, forecast: forecasts[0] ?? null };
    }) : [...own.values()].map(fromStored);
    const c = (h.credits ?? null) as Row | null;
    cards.push({
      key, harness,
      plan: text(h.plan) ?? (stored.get(key) ?? []).map((r) => text(r.plan)).find(Boolean) ?? null,
      checkedAt,
      checkedBy: h.checked_by === 'runtrace' ? 'runtrace' : 't3',
      windows: list,
      credits: c ? {
        available: num(c.available),
        nextExpiresAt: time(c.next_expires_at),
        options: (Array.isArray(c.options) ? (c.options as Row[]) : []).map((o) => ({ label: text(o.label) ?? 'Reset', description: text(o.description), available: num(o.available), expiresAt: time(o.expires_at) })),
      } : null,
    });
  }
  for (const [key, rows] of stored) {
    if (seen.has(key)) continue;
    cards.push({ key, harness: harnessOf(key), plan: rows.map((r) => text(r.plan)).find(Boolean) ?? null, checkedAt: null, checkedBy: null, windows: rows.map(fromStored), credits: null });
  }
  return { cards, silent };
}

/** How fresh the last check is: under 10 minutes is live, over an hour means nothing has been asking. */
export function freshness(checkedAt: number | null, now: number): 'live' | 'recent' | 'stale' | 'unknown' {
  if (checkedAt === null) return 'unknown';
  const age = now - checkedAt;
  return age <= 10 * MINUTE ? 'live' : age <= HOUR ? 'recent' : 'stale';
}
