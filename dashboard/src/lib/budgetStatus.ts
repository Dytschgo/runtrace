import { fmtUsd } from './cost';
import { fmtInt } from './format';

/** The live budget view from `GET /api/v1/budget/status` (docs/dashboard-contract.md, Spend budgets). */
export type Resource = 'tokens' | 'usd' | 'quota_pct';
export type Period = 'day' | 'thread' | 'session' | 'quota_window';
export type Amounts = Partial<Record<Resource, number | null>>;

export interface Reservation {
  id: string; agent: string; provider: string; model: string | null; threadId: string | null; sessionId: string | null;
  estimate: Amounts; held: Amounts; expiresAt: number | null;
}
export interface Headroom {
  period: Period; resource: Resource; provider: string | null; window: string | null; limit: number;
  headroom: number | null; problem: string | null;
  /** Quota windows only: the current reading, its age and the projection the check used. */
  used: number | null; resetAt: number | null; ageSeconds: number | null; projected: number | null;
}
export interface Decision {
  at: number | null; provider: string; agent: string; sessionId: string | null; threadId: string | null;
  estimate: Amounts; allowed: boolean; reason: string | null;
}
export interface BudgetStatus {
  asOf: number | null; spendAgeSeconds: number | null;
  reservations: Reservation[]; budgets: Headroom[]; quotaWindows: Headroom[]; decisions: Decision[];
}

type Row = Record<string, unknown>;
const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
const text = (v: unknown) => (typeof v === 'string' && v ? v : null);
const time = (v: unknown) => { const t = typeof v === 'string' ? Date.parse(v) : NaN; return Number.isFinite(t) ? t : null; };
const rows = (v: unknown): Row[] => (Array.isArray(v) ? v.filter((r): r is Row => !!r && typeof r === 'object') : []);
const amounts = (v: unknown): Amounts => {
  const r = (v && typeof v === 'object' ? v : {}) as Row;
  const out: Amounts = {};
  for (const k of ['tokens', 'usd', 'quota_pct'] as const) if (num(r[k]) !== null) out[k] = num(r[k]);
  return out;
};
const RESOURCES = new Set<Resource>(['tokens', 'usd', 'quota_pct']);
const PERIODS = new Set<Period>(['day', 'thread', 'session', 'quota_window']);
const headroom = (r: Row): Headroom => ({
  period: PERIODS.has(r.period as Period) ? (r.period as Period) : 'quota_window',
  resource: RESOURCES.has(r.resource as Resource) ? (r.resource as Resource) : 'quota_pct',
  provider: text(r.provider), window: text(r.window), limit: num(r.limit) ?? 0,
  headroom: num(r.headroom), problem: text(r.problem),
  used: num(r.used_percentage), resetAt: time(r.reset_at), ageSeconds: num(r.age_seconds), projected: num(r.budget_projected_used_percentage),
});

/** Every field read defensively, so an older or partial answer shows what it has and never breaks the page. */
export function readStatus(raw: unknown): BudgetStatus {
  const r = (raw && typeof raw === 'object' ? raw : {}) as Row;
  return {
    asOf: time(r.as_of),
    spendAgeSeconds: num(r.spend_data_age_seconds),
    reservations: rows(r.reservations).map((x) => ({
      id: text(x.reservation_id) ?? '', agent: text(x.agent) ?? text(x.provider) ?? 'agent', provider: text(x.provider) ?? 'unknown',
      model: text(x.model), threadId: text(x.thread_id), sessionId: text(x.session_id),
      estimate: amounts(x.estimate), held: amounts(x.held), expiresAt: time(x.expires_at),
    })),
    budgets: rows(r.budgets).map(headroom),
    quotaWindows: rows(r.quota_windows).map(headroom),
    decisions: rows(r.decisions).map((x) => ({
      at: time(x.at), provider: text(x.provider) ?? 'unknown', agent: text(x.agent) ?? text(x.provider) ?? 'agent',
      sessionId: text(x.session_id), threadId: text(x.thread_id), estimate: amounts(x.estimate), allowed: x.allowed === true, reason: text(x.reason),
    })),
  };
}

/** One amount in its own unit. */
export function amountText(resource: Resource, v: number): string {
  if (resource === 'usd') return fmtUsd(v);
  if (resource === 'quota_pct') return `${Math.round(v * 100) / 100} ${Math.abs(v) === 1 ? 'point' : 'points'}`;
  return `${fmtInt(Math.round(v))} tokens`;
}

/** Every unit an estimate or hold names, in a fixed order, or a plain "nothing" when it names none. */
export function amountsText(a: Amounts): string {
  const parts = (['tokens', 'usd', 'quota_pct'] as const).flatMap((k) => (typeof a[k] === 'number' ? [amountText(k, a[k] as number)] : []));
  return parts.length ? parts.join(' · ') : 'no amount';
}

/** How much of a limit is already taken (0 to 1), from the limit and what it leaves; null when headroom is unknown. */
export function takenShare(h: Pick<Headroom, 'limit' | 'headroom'>): number | null {
  if (h.headroom === null || !(h.limit > 0)) return null;
  return Math.min(1, Math.max(0, (h.limit - h.headroom) / h.limit));
}

/** The limit with the least room left in its own terms (share of the limit), for the one line a compact card shows. */
export function tightest(list: Headroom[]): Headroom | null {
  let best: Headroom | null = null;
  let bestShare = -1;
  for (const h of list) {
    const share = takenShare(h);
    if (share !== null && share > bestShare) { best = h; bestShare = share; }
  }
  return best;
}

/**
 * Why the view should not be read as current: the last answer arrived over a minute ago (`answerAgeMs`, measured on this
 * browser's clock so a skewed clock cannot fake it), or the inputs a check needs are older than the budget allows.
 */
export function staleReasons(s: BudgetStatus, answerAgeMs: number, maxQuotaAge = 180, maxSpendAge = 900): string[] {
  const out: string[] = [];
  if (answerAgeMs > 60_000) out.push('This view has not refreshed for over a minute.');
  if (s.spendAgeSeconds !== null && s.spendAgeSeconds > maxSpendAge) out.push('Imported spend is older than the budget allows, so day and thread checks are refused until it refreshes.');
  const old = s.quotaWindows.filter((w) => w.ageSeconds !== null && w.ageSeconds > maxQuotaAge);
  if (old.length) out.push(`${old.length === 1 ? 'One quota reading is' : `${old.length} quota readings are`} older than the budget allows, so checks against ${old.length === 1 ? 'it' : 'them'} are refused.`);
  return out;
}
