import { afterEach, describe, expect, it, vi } from 'vitest';
import { scanPages } from './api';

afterEach(() => { vi.unstubAllGlobals(); });

const ids = (count: number) => Array.from({ length: count }, (_, i) => i);
const page = (start: number, count: number) =>
  Response.json({ data: Array.from({ length: count }, (_, i) => ({ id: String(start + i) })) });

function service(reply: (offset: number, limit: number) => Response) {
  const calls: { offset: number; limit: number }[] = [];
  const progress: number[] = [];
  let active = 0;
  let peak = 0;
  vi.stubGlobal('fetch', async (url: string) => {
    const p = new URL(url, location.origin).searchParams;
    const offset = Number(p.get('offset')), limit = Number(p.get('limit'));
    calls.push({ offset, limit });
    peak = Math.max(peak, ++active);
    await Promise.resolve();
    active--;
    return reply(offset, limit);
  });
  const scan = (max = 20_000, size = 500, signal?: AbortSignal) =>
    scanPages('threads', new URLSearchParams(), (r: { id: string }) => Number(r.id), max, signal, size, n => progress.push(n));
  return { calls, progress, scan, peak: () => peak };
}

describe('scanPages', () => {
  it('learns the legacy limit for one scan and still reads modern pages concurrently', async () => {
    const legacy = service((offset, limit) => limit > 500
      ? new Response(null, { status: 400 }) : page(offset, Math.min(limit, 10_100 - offset)));
    const first = await legacy.scan(20_000, 5_000);
    expect(first.complete).toBe(true);
    expect(first.rows).toEqual(ids(10_100));
    expect(legacy.calls.length).toBeLessThanOrEqual(26);
    expect(legacy.calls.filter(c => c.limit > 500).length).toBeLessThanOrEqual(2);

    const modern = service((offset, limit) => page(offset, Math.min(limit, 8_781 - offset)));
    const second = await modern.scan(20_000, 5_000);
    expect(second.complete).toBe(true);
    expect(second.rows).toEqual(ids(8_781));
    expect(modern.calls.length).toBeLessThanOrEqual(3);
    expect(modern.peak()).toBeGreaterThan(1);
  });

  it.each([1_250, 2_200])('bounds requests and progress when %i rows exceed the cap', async total => {
    const { scan, calls, progress } = service((offset, limit) => page(offset, Math.min(limit, total - offset)));
    const result = await scan(1_200);
    expect(result).toMatchObject({ complete: false, scanned: 1_200 });
    expect(result.rows).toEqual(ids(1_200));
    expect(calls.map(c => c.limit)).toEqual([500, 500, 200]);
    expect(Math.max(...progress)).toBe(1_200);
    expect(progress.at(-1)).toBe(1_200);
  });

  it.each([400, 500])('retries a transient HTTP %i at the failed offset with a smaller page', async status => {
    let failed = false;
    const { scan, calls } = service((offset, limit) => {
      if (!failed && offset === 500) {
        failed = true;
        return new Response(null, { status });
      }
      return page(offset, Math.min(limit, 2_100 - offset));
    });
    const result = await scan();
    expect(result.complete).toBe(true);
    expect(result.rows).toEqual(ids(2_100));
    const retry = calls.filter(c => c.offset === 500)[1];
    expect(retry.limit).toBeLessThan(500);
    expect(calls.at(-1)?.limit).toBe(500);
  });

  it('accepts one full overlapping page and resumes in order', async () => {
    const { scan } = service((offset, limit) => {
      const start = Math.max(0, offset - limit);
      return page(start, Math.min(limit, 1_300 - start));
    });
    const result = await scan();
    expect(result.complete).toBe(true);
    expect(result.rows).toEqual(ids(1_300));
  });

  it('stops when the service keeps returning the same full page', async () => {
    let requests = 0;
    const { scan } = service((_, limit) => {
      if (++requests > 9) throw new Error('request guard');
      return page(0, limit);
    });
    const result = await scan();
    expect(result).toMatchObject({ complete: false, failed: true, scanned: 500 });
    expect(result.rows).toEqual(ids(500));
    expect(requests).toBeLessThanOrEqual(9);
  });

  it.each([{}, { data: null }, { data: 'bad' }])('rejects a malformed first envelope %j', async body => {
    const { scan } = service(() => Response.json(body));
    await expect(scan()).rejects.toMatchObject({ kind: 'server' });
  });

  it('does not turn an invalid JSON response into a successful scan on retry', async () => {
    let first = true;
    const { scan } = service(() => {
      if (!first) return page(0, 0);
      first = false;
      return new Response('<html>');
    });
    await expect(scan()).rejects.toMatchObject({ kind: 'server' });
  });

  it('keeps only the valid prefix when a concurrent page has no data', async () => {
    const { scan, progress } = service((offset, limit) => offset === 1_000 ? Response.json({}) : page(offset, limit));
    const result = await scan();
    expect(result).toMatchObject({ complete: false, failed: true, scanned: 1_000 });
    expect(result.rows).toEqual(ids(1_000));
    expect(progress.at(-1)).toBe(1_000);
  });

  it('propagates cancellation during a batch even if the transport resolves', async () => {
    const controller = new AbortController();
    const { scan, progress } = service((offset, limit) => {
      if (offset === 500) controller.abort();
      return page(offset, limit);
    });
    await expect(scan(2_000, 500, controller.signal)).rejects.toMatchObject({ name: 'AbortError' });
    expect(progress).toEqual([500]);
  });

  it('propagates an offline error without retrying a speculative request', async () => {
    const { scan, calls } = service((offset, limit) => {
      if (offset) throw new TypeError('offline');
      return page(0, limit);
    });
    await expect(scan()).rejects.toMatchObject({ kind: 'offline' });
    expect(calls.filter(c => c.offset === 500)).toHaveLength(1);
  });
});

it.each([null, {}, { id: '' }, { id: 17 }, 'bad'])('rejects an invalid record %j without losing earlier pages', async row => {
  const malformed = () => Response.json({ data: [row] });
  await expect(service(malformed).scan()).rejects.toMatchObject({ kind: 'server' });
  const result = await service((offset, limit) => offset ? malformed() : page(0, limit)).scan();
  expect(result).toMatchObject({ complete: false, failed: true, scanned: 500 });
  expect(result.rows).toEqual(ids(500));
});

it('never silently drops an oversized response and reports a complete scan', async () => {
  const { scan } = service((offset, limit) => page(offset, offset ? 0 : limit + 1));
  await expect(scan()).rejects.toMatchObject({ kind: 'server' });
});
