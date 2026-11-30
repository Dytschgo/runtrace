/**
 * The service's scan of the agents' local session logs, which supplies exact per-request cost evidence
 * (`GET /api/v1/cost/progress`, documented in docs/dashboard-contract.md). Until it finishes, turns it has not reached
 * are priced from their turn totals and the API marks them as estimates.
 */
export type CostScanState = 'disabled' | 'pending' | 'scanning' | 'complete' | 'paused' | 'retrying' | 'failed';

export interface CostProgress {
  state: CostScanState | string;
  files_done: number;
  files_total: number;
  files_failed: number;
  bytes_done: number;
  bytes_total: number;
  oldest_covered_at: string | null;
  turns_exactly_priced: number;
  eta_seconds: number | null;
}

/** What the notice says. `tone` picks the icon: progress for a scan that is moving, a warning for one that is not. */
export interface CostNotice {
  kind: 'pending' | 'scanning' | 'paused' | 'retrying' | 'stalled' | 'failed';
  tone: 'progress' | 'warning';
  title: string;
  detail: string;
  facts: string[];
}

/** No change in committed files or bytes for this long while scanning reads as stalled. */
export const STALL_MS = 5 * 60_000;
/** Polling while the scan is running; it stops once the scan is done or the route is missing. */
export const POLL_MS = 15_000;
/** A scan that cannot move by itself is checked rarely, in case the service is restarted. */
export const IDLE_POLL_MS = 60_000;

const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : 0);

/** Reads an answer defensively; anything that is not a progress object (an older service's fallback page) is null. */
export function parseCostProgress(body: unknown): CostProgress | null {
  if (!body || typeof body !== 'object' || Array.isArray(body)) return null;
  const b = body as Record<string, unknown>;
  if (typeof b.state !== 'string') return null;
  const eta = b.eta_seconds;
  return {
    state: b.state,
    files_done: num(b.files_done),
    files_total: num(b.files_total),
    files_failed: num(b.files_failed),
    bytes_done: num(b.bytes_done),
    bytes_total: num(b.bytes_total),
    oldest_covered_at: typeof b.oldest_covered_at === 'string' && Number.isFinite(Date.parse(b.oldest_covered_at)) ? b.oldest_covered_at : null,
    turns_exactly_priced: num(b.turns_exactly_priced),
    eta_seconds: typeof eta === 'number' && Number.isFinite(eta) && eta >= 0 ? eta : null,
  };
}

/** How often to ask again for a given answer. `false` stops polling. */
export function costPollInterval(p: CostProgress | null | undefined): number | false {
  if (!p) return false; // A missing route, or no answer yet that could be read.
  switch (p.state) {
    case 'complete': case 'disabled': return false;
    case 'failed': return IDLE_POLL_MS;
    default: return POLL_MS;
  }
}

/** "about 3 min", "under a minute", "about 2 h 10 min". */
export function fmtEta(seconds: number): string {
  if (seconds < 60) return 'under a minute';
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `about ${minutes} min`;
  const h = Math.floor(minutes / 60);
  const m = Math.round((minutes - h * 60) / 10) * 10;
  if (h >= 24) return `about ${Math.round(h / 24)} ${Math.round(h / 24) === 1 ? 'day' : 'days'}`;
  return m && m < 60 ? `about ${h} h ${m} min` : `about ${m === 60 ? h + 1 : h} h`;
}

/** "12 Nov", with the year when it is not this year's. */
export function fmtCoveredDay(iso: string, tz: string, now: number): string {
  const d = new Date(iso);
  const year = (t: Date | number) => new Intl.DateTimeFormat('en-GB', { timeZone: tz, year: 'numeric' }).format(t);
  const sameYear = year(d) === year(now);
  return new Intl.DateTimeFormat('en-GB', { timeZone: tz, day: 'numeric', month: 'short', ...(sameYear ? {} : { year: 'numeric' }) }).format(d);
}

const int = (n: number) => Math.round(n).toLocaleString('en-US');

function factsOf(p: CostProgress): string[] {
  const facts: string[] = [];
  if (p.files_total > 0) facts.push(`${int(p.files_done)} of ${int(p.files_total)} log files read`);
  facts.push(`${int(p.turns_exactly_priced)} ${p.turns_exactly_priced === 1 ? 'turn' : 'turns'} exactly priced`);
  if (p.files_failed > 0) facts.push(`${int(p.files_failed)} ${p.files_failed === 1 ? 'file' : 'files'} could not be read`);
  return facts;
}

/**
 * The notice for one answer, or null when there is nothing to say: the scan is complete, switched off with collection
 * (the collection notice says so), or the service does not have the route. `lastMoved` is when the committed files
 * and bytes last changed.
 */
export function costNotice(p: CostProgress | null | undefined, tz: string, now: number, lastMoved?: number): CostNotice | null {
  if (!p) return null;
  const facts = factsOf(p);
  const covered = p.oldest_covered_at ? fmtCoveredDay(p.oldest_covered_at, tz, now) : null;
  const exact = covered ? `exact back to ${covered}` : null;
  const older = covered ? `Costs before ${covered} are shown as estimated until their logs are read.` : 'Costs are shown as estimated until their logs are read.';
  switch (p.state) {
    case 'complete': case 'disabled': return null;
    case 'pending':
      return { kind: 'pending', tone: 'progress', title: 'Cost history: waiting to start…', detail: 'Exact per-request costs are read from the agents’ local logs after the first collection.', facts };
    case 'paused':
      return { kind: 'paused', tone: 'warning', title: `Cost history: ${exact ? `${exact}, paused` : 'paused'}.`, detail: `Capture is paused. ${older}`, facts };
    case 'retrying':
      return { kind: 'retrying', tone: 'warning', title: `Cost history: ${exact ? `${exact}; ` : ''}the last read failed, retrying.`, detail: older, facts };
    case 'failed':
      return { kind: 'failed', tone: 'warning', title: 'Cost history: the scan could not start.', detail: `It will try again when the service restarts. ${older}`, facts };
    case 'scanning': {
      if (lastMoved !== undefined && now - lastMoved >= STALL_MS) {
        const mins = Math.floor((now - lastMoved) / 60_000);
        return { kind: 'stalled', tone: 'warning', title: `Cost history: ${exact ? `${exact}; ` : ''}no progress for ${mins} min.`, detail: `The scan has stopped moving. ${older}`, facts };
      }
      const eta = p.eta_seconds !== null ? ` (ETA ${fmtEta(p.eta_seconds)})` : '';
      return { kind: 'scanning', tone: 'progress', title: `Cost history: ${exact ? `${exact}, ` : ''}filling in…${eta}`, detail: older, facts };
    }
    default:
      return { kind: 'retrying', tone: 'warning', title: 'Cost history: status not recognized.', detail: older, facts };
  }
}

/** What counts as movement: committed files and bytes. A state change also restarts the clock. */
export function progressSignature(p: CostProgress | null | undefined): string {
  return p ? `${p.state}|${p.files_done}|${p.bytes_done}|${p.files_total}` : '';
}

/**
 * Whether a turn the API already marks as estimated is older than what the scan has covered while it is still running,
 * so it may yet be priced exactly. Uses only the API's own status; nothing is relabelled.
 */
export function awaitingEvidence(p: CostProgress | null | undefined, at: string, status: string): boolean {
  if (!p || (p.state === 'complete' || p.state === 'disabled')) return false;
  if (!status.startsWith('estimated')) return false;
  const t = Date.parse(at);
  if (!Number.isFinite(t)) return false;
  const covered = p.oldest_covered_at ? Date.parse(p.oldest_covered_at) : NaN;
  return !Number.isFinite(covered) || t < covered;
}
