import type { LocalParts } from './format';

/**
 * Local calendar parts by arithmetic. Intl.DateTimeFormat is exact but slow when a chart buckets thousands of instants,
 * so each zone's clock changes are found once (a weekly walk, pinned to the minute) and every instant between two
 * changes is shifted by that stretch's offset.
 */

const MIN = 60_000;
const DAY = 86_400_000;
const WEEK = 7 * DAY;
const offsetFormats = new Map<string, Intl.DateTimeFormat>();

/** Minutes the zone is ahead of UTC at an instant, read from Intl. */
export function zoneOffset(ms: number, tz: string): number {
  let f = offsetFormats.get(tz);
  if (!f) {
    f = new Intl.DateTimeFormat('en-US', { timeZone: tz, hourCycle: 'h23', year: 'numeric', month: 'numeric', day: 'numeric', hour: 'numeric', minute: 'numeric', second: 'numeric' });
    offsetFormats.set(tz, f);
  }
  const p: Record<string, number> = {};
  for (const part of f.formatToParts(new Date(ms))) if (part.type !== 'literal') p[part.type] = Number(part.value);
  const local = Date.UTC(p.year, p.month - 1, p.day, p.hour % 24, p.minute, p.second);
  return Math.round((local - Math.floor(ms / 1000) * 1000) / MIN);
}

/** The instants in [lo, hi] where the offset changes, each with the offset from then on, found to the minute. */
export function offsetChanges(lo: number, hi: number, tz: string): { at: number; offset: number }[] {
  const out: { at: number; offset: number }[] = [];
  let prevT = lo;
  let prev = zoneOffset(lo, tz);
  for (let t = Math.min(hi, lo + WEEK); ; t = Math.min(hi, t + WEEK)) {
    const o = zoneOffset(t, tz);
    if (o !== prev) {
      let a = prevT, b = t;
      while (b - a > MIN) { const mid = Math.floor((a + b) / 2 / MIN) * MIN; if (mid <= a) break; if (zoneOffset(mid, tz) === prev) a = mid; else b = mid; }
      out.push({ at: b, offset: o });
      prev = o;
    }
    prevT = t;
    if (t >= hi) break;
  }
  return out;
}

interface Table { from: number; to: number; base: number; changes: { at: number; offset: number }[] }
const tables = new Map<string, Table>();
const SPAN = 400 * DAY;

/** The zone's offset at an instant from the cached table, built (or widened) around the instant on first need. */
export function offsetAt(ms: number, tz: string): number {
  let t = tables.get(tz);
  if (!t || ms < t.from || ms >= t.to) {
    const from = Math.floor(((t ? Math.min(t.from, ms - SPAN) : ms - SPAN)) / MIN) * MIN;
    const to = Math.floor(((t ? Math.max(t.to, ms + SPAN) : ms + SPAN)) / MIN) * MIN;
    t = { from, to, base: zoneOffset(from, tz), changes: offsetChanges(from, to, tz) };
    tables.set(tz, t);
  }
  let offset = t.base;
  // A handful of changes a year, so a straight scan is as quick as a search.
  for (const c of t.changes) { if (c.at > ms) break; offset = c.offset; }
  return offset;
}

const pad = (n: number) => String(n).padStart(2, '0');
/** Calendar date, hour and Monday-first weekday of an instant in a zone, as localParts gives them. */
export function fastParts(ms: number, tz: string): LocalParts {
  const d = new Date(ms + offsetAt(ms, tz) * MIN);
  return { date: `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())}`, hour: d.getUTCHours(), weekday: (d.getUTCDay() + 6) % 7 };
}
