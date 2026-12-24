import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderHook, waitFor, act } from '@testing-library/react';
import type { ReactNode } from 'react';
import { expect, it, vi } from 'vitest';
import { useLiveTurns, useToolAnalysis } from './data';

it.each([1000, 500])('keeps at least the sample and retries a failed %i-row history', async (prefix) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let broken = true;
  let sampleRead = false;
  vi.stubGlobal('fetch', async (url: string) => {
    const u = new URL(url, 'http://local');
    if (u.pathname.endsWith('/overview')) return Response.json({ data: [{ kind: 'tool', count: 1300 }] });
    const offset = Number(u.searchParams.get('offset'));
    const limit = Number(u.searchParams.get('limit'));
    if (sampleRead && !offset && broken && limit > prefix) return new Response('{}', { status: 400 });
    sampleRead = true;
    if (offset && broken) return new Response('{}', { status: 500 });
    const length = Math.max(0, Math.min(1300 - offset, limit));
    return Response.json({ data: Array.from({ length }, (_, i) => ({
      id: String(offset + i), kind: 'tool', instance_id: 'east', data: { tool_name: 'Read' },
    })) });
  });
  try {
    const { result } = renderHook(() => useToolAnalysis({}, true), {
      wrapper: ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
    });
    await waitFor(() => expect(result.current.failed).toBe(true));
    expect(result.current.progress).toBe(prefix);
    expect(result.current.query.data?.failed).toBe(prefix === 1000 ? true : undefined);
    expect(result.current.query.data?.scanned).toBe(1000);
    broken = false;
    act(() => result.current.retryFull());
    await waitFor(() => expect(result.current.query.data?.complete).toBe(true));
    expect(result.current.query.data?.scanned).toBe(1300);
    expect(result.current.failed).toBe(false);
  } finally {
    client.clear();
    vi.unstubAllGlobals();
  }
});

it('only reports coverage strictly inside a capped turn history', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const newest = Date.now();
  const at = (index: number) => newest - index * 60_000;
  vi.stubGlobal('fetch', async (url: string) => {
    const p = new URL(url, 'http://local').searchParams;
    const offset = Number(p.get('offset'));
    if (!p.has('offset')) return Response.json({ data: [] });
    const since = p.get('since');
    const total = since ? Math.floor((newest - Date.parse(since)) / 60_000) + 1 : 50_001;
    const length = Math.max(0, Math.min(Number(p.get('limit')), total - offset));
    return Response.json({ data: Array.from({ length }, (_, i) => ({
      id: String(offset + i), kind: 'model_turn', occurred_at: new Date(at(offset + i)).toISOString(),
    })) });
  });
  try {
    const { result } = renderHook(() => useLiveTurns({}), {
      wrapper: ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
    });
    await waitFor(() => expect(result.current.all.data?.complete).toBe(false), { timeout: 5000 });
    expect(result.current.rows).toHaveLength(50_000);
    expect(result.current.coverage(result.current.coversFrom)).toBe('ready');
    expect(result.current.coverage(at(49_999) + 1)).toBe('ready');
    expect(result.current.coverage(at(49_999))).toBe('failed');
    expect(result.current.coverage(-Infinity)).toBe('failed');
  } finally {
    client.clear();
    vi.unstubAllGlobals();
  }
});

it('keeps recent turns when the next history page is unreadable', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  vi.stubGlobal('fetch', async (url: string) => {
    const p = new URL(url, 'http://local').searchParams;
    const offset = Number(p.get('offset'));
    if (!p.has('offset')) return Response.json({ data: [] });
    if (!p.has('since') && offset) return new Response('<html>');
    const length = Math.max(0, Math.min(Number(p.get('limit')), 5001 - offset));
    return Response.json({ data: Array.from({ length }, (_, i) => ({
      id: String(offset + i), instance_id: 'east', kind: 'model_turn', data: { total_tokens: 1 },
    })) });
  });
  try {
    const { result } = renderHook(() => useLiveTurns({}), {
      wrapper: ({ children }: { children: ReactNode }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
    });
    await waitFor(() => expect(result.current.all.isFetched).toBe(true), { timeout: 5000 });
    expect(result.current.rows).toHaveLength(5001);
    expect(result.current.coverage(result.current.coversFrom)).toBe('ready');
    expect(result.current.coverage(-Infinity)).toBe('failed');
  } finally {
    client.clear();
    vi.unstubAllGlobals();
  }
});
