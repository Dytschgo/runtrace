import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { renderHook, waitFor, act } from '@testing-library/react';
import type { ReactNode } from 'react';
import { expect, it, vi } from 'vitest';
import { useToolAnalysis } from './data';

it('offers a real retry when a full scan returned only its first page', async () => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let broken = true;
  vi.stubGlobal('fetch', async (url: string) => {
    const u = new URL(url, 'http://local');
    if (u.pathname.endsWith('/overview')) return Response.json({ data: [{ kind: 'tool', count: 1300 }] });
    const offset = Number(u.searchParams.get('offset'));
    const limit = Number(u.searchParams.get('limit'));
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
    await waitFor(() => expect(result.current.query.data?.failed).toBe(true));
    expect(result.current.failed).toBe(true);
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
