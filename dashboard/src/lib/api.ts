import type { Envelope } from './types';

export type ApiErrorKind = 'offline' | 'invalid' | 'forbidden' | 'server';

export class ApiError extends Error {
  constructor(public kind: ApiErrorKind, message: string, public status?: number) {
    super(message);
    this.name = 'ApiError';
  }
}

declare global { interface Window { __rtEarly?: Record<string, Promise<Response>> } }

/** How long after the page opened an answer read ahead is still fresh enough to use. */
const EARLY_FRESH_MS = 20_000;

/**
 * Early data: index.html asks for the opened page's first reads before the app has loaded (dashboard/early.js). Each
 * answer is taken once, by its exact URL, while the page is new; anything else is fetched as usual.
 */
export function takeEarly(url: string): Promise<Response> | null {
  const early = typeof window === 'undefined' ? undefined : window.__rtEarly;
  const answer = early?.[url];
  if (!answer) return null;
  delete early[url];
  return performance.now() < EARLY_FRESH_MS ? answer : null;
}

export async function getJson<T>(route: string, params?: URLSearchParams, signal?: AbortSignal): Promise<T> {
  const qs = params?.toString();
  const url = `/api/v1/${route}${qs ? `?${qs}` : ''}`;
  let res: Response;
  try {
    res = await (takeEarly(url) ?? fetch(url, { signal, headers: { Accept: 'application/json' } }));
  } catch (e) {
    if ((e as Error).name === 'AbortError') throw e;
    throw new ApiError('offline', 'The local analytics service is not responding.');
  }
  if (!res.ok) {
    if (res.status === 400) throw new ApiError('invalid', 'The API could not answer this query. Check the date range or clear filters. If no filters are set, check the service log.', 400);
    if (res.status === 403) throw new ApiError('forbidden', 'The API only accepts loopback requests from its own origin.', 403);
    throw new ApiError('server', `The analytics service returned an error (HTTP ${res.status}).`, res.status);
  }
  try {
    return (await res.json()) as T;
  } catch (e) {
    if ((e as Error).name === 'AbortError') throw e;
    throw new ApiError('server', 'The analytics service returned something other than JSON.', res.status);
  }
}

/** Requests content options an older backend rejects by name, then retries without them. */
export async function getEntities<E>(route: string, params: URLSearchParams, signal?: AbortSignal): Promise<E[]> {
  try {
    return (await getJson<Envelope<E>>(route, params, signal)).data ?? [];
  } catch (e) {
    if (!(e instanceof ApiError && e.kind === 'invalid' && params.has('include_content'))) throw e;
    const plain = new URLSearchParams(params);
    plain.delete('include_content');
    return (await getJson<Envelope<E>>(route, plain, signal)).data ?? [];
  }
}

export interface ScanResult<R> { rows: R[]; complete: boolean; scanned: number; failed?: boolean }

const SMALLEST_PAGE = 50;

/**
 * How many full pages are asked for at once after the first comes back full. A big page already holds most histories,
 * and each read costs the service about the same at any size, so big pages look ahead less.
 */
const ahead = (pageSize: number) => (pageSize >= 2_000 ? 2 : 4);

/**
 * Reads newest-first pages up to a row limit. `complete` is false when older rows were left unread.
 * Once a page comes back full, the next few are asked for together, which is most of the wait on a long history.
 * A record that lands on two pages because new ones arrived meanwhile is kept once.
 * A failed page is retried smaller, one at a time, because a page of large records can exceed the service's
 * query memory, and the size recovers afterwards. Once rows are in hand, a page that still fails ends the
 * scan as partial rather than discarding them.
 */
export async function scanPages<E, R>(
  route: string, params: URLSearchParams, map: (e: E) => R, max: number, signal?: AbortSignal, pageSize = 500, onProgress?: (rows: number) => void,
): Promise<ScanResult<R>> {
  const rows: R[] = [];
  const ids = new Set<string>();
  const partial = () => ({ rows, scanned: rows.length, complete: false, failed: true });
  let offset = 0;
  const take = (page: E[], limit: number) => {
    const count = Math.min(page.length, limit);
    for (let i = 0; i < count; i++) {
      const e = page[i];
      const id = (e as { id?: unknown }).id;
      if (typeof id === 'string') {
        const seen = ids.size;
        ids.add(id);
        if (ids.size === seen) continue;
      }
      rows.push(map(e));
    }
    offset += count;
  };
  let size = pageSize;
  let width = 1;
  let stalled = false;
  while (rows.length < max) {
    signal?.throwIfAborted();
    const remaining = max - rows.length;
    const count = Math.min(width, Math.ceil(remaining / size));
    const limits = Array.from({ length: count }, (_, i) => Math.min(size, remaining - i * size));
    const batch = await Promise.allSettled(limits.map((limit, i) => {
      const p = new URLSearchParams(params);
      p.set('limit', String(limit));
      p.set('offset', String(offset + i * size));
      return getJson<Envelope<E>>(route, p, signal);
    }));
    signal?.throwIfAborted();

    // Consume only the contiguous prefix. Retry a failed offset before trusting any later page.
    for (let i = 0; i < batch.length; i++) {
      const result = batch[i];
      const limit = limits[i];
      if (result.status === 'rejected') {
        const e = result.reason;
        if (!(e instanceof ApiError) || e.kind === 'offline' || e.kind === 'forbidden') throw e;
        // A successful HTTP response with invalid JSON cannot establish the end of a scan.
        if (limit <= SMALLEST_PAGE || (e.status && e.status < 400)) {
          if (rows.length) return partial();
          throw e;
        }
        // Older services reject limits above 500. Keep that ceiling local to this scan.
        if (offset === 0 && e.status === 400 && limit > 500) {
          pageSize = 500;
          size = pageSize;
        } else {
          size = Math.max(SMALLEST_PAGE, Math.floor(limit / 4));
        }
        width = 1;
        break;
      }
      const page = result.value?.data;
      if (!Array.isArray(page)) {
        if (rows.length) return partial();
        throw new ApiError('server', 'The analytics service returned an invalid page.');
      }
      const before = rows.length;
      take(page, limit);
      onProgress?.(rows.length);
      if (rows.length >= max) break;
      if (page.length < limit) return { rows, complete: true, scanned: rows.length };
      // One full page may overlap during live inserts. Repetition suggests the server ignores offset.
      if (stalled && rows.length === before) return partial();
      stalled = rows.length === before;
      width = size === pageSize ? ahead(size) : 1;
      size = Math.min(pageSize, size * 2);
    }
  }
  return { rows, complete: false, scanned: rows.length };
}

/** The hourly endpoint caps at 500 ascending rows, which would drop the newest hours, so this walks forward until the end. */
export async function scanHourly<T extends { hour: string }>(params: URLSearchParams, signal?: AbortSignal, route = 'activity/hourly'): Promise<T[]> {
  const out: T[] = [];
  let since = params.get('since');
  for (let i = 0; i < 24; i++) {
    const p = new URLSearchParams(params);
    if (since) p.set('since', since);
    const env = await getJson<Envelope<T>>(route, p, signal);
    const page = env.data ?? [];
    out.push(...page);
    if (page.length < 500) break;
    since = new Date(Date.parse(page[page.length - 1].hour) + 3_600_000).toISOString();
  }
  return out;
}

export function toCsv(headers: string[], rows: (string | number | null | undefined)[][]): string {
  // Spreadsheet formula prefixes are neutralised because cells can hold captured text.
  const cell = (v: string | number | null | undefined) => {
    let s = v === null || v === undefined ? '' : String(v);
    if (typeof v === 'string' && /^[=+\-@\t\r]/.test(s)) s = `'${s}`;
    return /[",\n\r]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
  };
  return [headers, ...rows].map((r) => r.map(cell).join(',')).join('\r\n');
}

/**
 * Sends JSON to a route that changes something (the budget routes). A refusal the service explains (4xx with an error
 * message) is passed on in its own words, because the person can fix it.
 */
export async function sendJson<T>(method: 'PUT' | 'POST' | 'DELETE', route: string, body: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(`/api/v1/${route}`, body === undefined ? { method, headers: { Accept: 'application/json' } } : { method, headers: { 'Content-Type': 'application/json', Accept: 'application/json' }, body: JSON.stringify(body) });
  } catch {
    throw new ApiError('offline', 'The local analytics service is not responding.');
  }
  let json: unknown = null;
  try { json = await res.json(); } catch { /* the status says enough */ }
  if (!res.ok) {
    const message = (json as { error?: { message?: string } } | null)?.error?.message ?? (json as { reason?: string } | null)?.reason;
    if (res.status === 403) throw new ApiError('forbidden', 'The service only accepts changes from its own dashboard on this computer.', 403);
    if (res.status >= 400 && res.status < 500) throw new ApiError('invalid', message ?? `The service refused this (HTTP ${res.status}).`, res.status);
    throw new ApiError('server', message ?? `The service could not do this (HTTP ${res.status}).`, res.status);
  }
  return json as T;
}
