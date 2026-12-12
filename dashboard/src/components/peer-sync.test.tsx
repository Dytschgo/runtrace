import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import Settings from '../pages/Settings';
import { Shell } from './Shell';

afterEach(() => { vi.unstubAllGlobals(); sessionStorage.clear(); });

function renderSettings(readiness: unknown, search = '?page=Settings') {
  history.replaceState({}, '', `/${search}`);
  vi.stubGlobal('scrollTo', vi.fn());
  const fetcher = vi.fn(async (input: RequestInfo | URL) => {
    const path = String(input);
    return new Response(JSON.stringify(path === '/health/ready' ? readiness : { data: [], status: 'ok' }), {
      headers: { 'Content-Type': 'application/json' },
    });
  });
  vi.stubGlobal('fetch', fetcher);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: 60_000 } } });
  render(<QueryClientProvider client={client}><Shell><Settings /></Shell></QueryClientProvider>);
  return { fetcher, client };
}

const lastSuccess = '2026-12-10T08:00:00Z';
const completed = '2026-12-12T09:30:00Z';
const privateFields = {
  url: 'https://private-peer.example:4310',
  error: 'Authorization failed with secret-token-123',
  credentials: 'private-password',
  records: [{ content: 'private record content' }],
};

function fact(article: HTMLElement, label: string) {
  return within(article).getByText(label, { selector: 'dt' }).nextElementSibling!;
}

describe('peer sync in Settings and Shell', () => {
  it('shares one readiness request and preserves service readiness without configured peers', async () => {
    const { fetcher } = renderSettings({ ready: true, collector: { state: 'disabled' } });
    const service = screen.getByRole('heading', { name: 'Service' }).closest('section')!;
    await waitFor(() => expect(within(service).getAllByText('Healthy')).toHaveLength(2));
    expect(fetcher.mock.calls.filter(([path]) => path === '/health/ready')).toHaveLength(1);
    expect(screen.queryByRole('heading', { name: 'Peer sync' })).not.toBeInTheDocument();
  });

  it('shows every configured peer with timestamps, progress and safe actionable failure details', async () => {
    const { fetcher } = renderSettings({
      ready: true,
      collector: { state: 'paused' },
      sync: { peers: {
        'build-node': { state: 'synced', at: completed, last_synced_at: lastSuccess, ...privateFields, records: 625 },
        'work-node': { state: 'pulling', pages: 3, changed: 42, last_synced_at: lastSuccess, ...privateFields },
        'archive-node': { state: 'incomplete', pages: 4, changed: 0, missing_kinds: ['model_turn'], last_synced_at: lastSuccess, ...privateFields },
        'travel-node': { state: 'unreachable', retry_seconds: 120, last_synced_at: lastSuccess, ...privateFields },
      } },
    }, '?page=Activity&instance=machine-a&run_status=failed&range=all');

    const panel = await screen.findByRole('region', { name: 'Configured peer sync status' });
    expect(within(panel).getAllByRole('article')).toHaveLength(4);
    const synced = within(panel).getByRole('article', { name: 'build-node' });
    expect(fact(synced, 'Status')).toHaveTextContent('Synced');
    expect(fact(synced, 'Records on this hub')).toHaveTextContent(/^625$/);
    expect(fact(synced, 'Last successful sync').querySelector('time')).toHaveAttribute('datetime', '2026-12-10T08:00:00.000Z');
    const pulling = within(panel).getByRole('article', { name: 'work-node' });
    expect(fact(pulling, 'Status')).toHaveTextContent('Pulling');
    expect(fact(pulling, 'Pages read')).toHaveTextContent(/^3$/);
    expect(fact(pulling, 'Records written')).toHaveTextContent(/^42$/);
    expect(pulling).toHaveTextContent('The total number of pages is unknown');
    expect(within(pulling).queryByRole('progressbar')).not.toBeInTheDocument();
    const incomplete = within(panel).getByRole('article', { name: 'archive-node' });
    expect(fact(incomplete, 'Status')).toHaveTextContent('Incomplete');
    expect(fact(incomplete, 'Records written')).toHaveTextContent(/^0$/);
    expect(incomplete).toHaveTextContent('Record counts differ');
    expect(incomplete).not.toHaveTextContent(/missing|fewer|more records/i);
    const unreachable = within(panel).getByRole('article', { name: 'travel-node' });
    expect(fact(unreachable, 'Status')).toHaveTextContent('Unreachable');
    expect(fact(unreachable, 'Reported retry delay')).toHaveTextContent('120 seconds');
    expect(unreachable).toHaveTextContent('retry automatically');
    expect(fact(unreachable, 'Last successful sync').querySelector('time')).toHaveAttribute('datetime', '2026-12-10T08:00:00.000Z');

    const notice = screen.getByRole('status', { name: 'Peer sync needs attention' });
    expect(notice).toHaveTextContent('2 peers are unreachable or incomplete');
    expect(screen.getByText('Collection is paused.')).toBeVisible();
    const link = within(notice).getByRole('link', { name: 'Review peer sync in Settings' });
    const target = new URL(link.getAttribute('href')!, location.origin);
    expect(Object.fromEntries(target.searchParams)).toMatchObject({ page: 'Settings', instance: 'machine-a', run_status: 'failed' });
    fireEvent.click(link);
    expect(new URLSearchParams(location.search).get('page')).toBe('Settings');
    fireEvent.click(screen.getByRole('button', { name: 'Hide this notice' }));
    expect(screen.queryByText('Collection is paused.')).not.toBeInTheDocument();
    expect(notice).toBeVisible();
    expect(fetcher.mock.calls.filter(([path]) => path === '/health/ready')).toHaveLength(1);
    expect(fetcher.mock.calls.every(([path]) => String(path).startsWith('/'))).toBe(true);
    expect(document.body).not.toHaveTextContent(/private-peer|secret-token|private-password|private record|model_turn/);
  });

  it('keeps absent, invalid and future fields explicit without treating them as success or zero', async () => {
    renderSettings({ ready: true, sync: { peers: {
      waiting: null,
      future: { state: 'new-state-with-private-content', last_synced_at: 'invalid-private-timestamp' },
      progress: { state: 'pulling', pages: -1, changed: '0' },
      timestamp: { state: 'synced', at: 'bad-time', last_synced_at: null, ...privateFields },
      retry: { state: 'unreachable', retry_seconds: -30 },
      'https://user:secret@private.example': { state: 'pulling', pages: 0, changed: 0 },
    } } });
    const panel = await screen.findByRole('region', { name: 'Configured peer sync status' });
    expect(within(panel).getAllByRole('article')).toHaveLength(6);
    expect(fact(within(panel).getByRole('article', { name: 'waiting' }), 'Status')).toHaveTextContent('Unknown');
    expect(fact(within(panel).getByRole('article', { name: 'future' }), 'Status')).toHaveTextContent('Unknown');
    const progress = within(panel).getByRole('article', { name: 'progress' });
    expect(fact(progress, 'Pages read')).toHaveTextContent('Unknown');
    expect(fact(progress, 'Records written')).toHaveTextContent('Unknown');
    const timestamp = within(panel).getByRole('article', { name: 'timestamp' });
    expect(fact(timestamp, 'Records on this hub')).toHaveTextContent('Unknown');
    expect(fact(timestamp, 'Last successful sync')).toHaveTextContent('Unknown');
    expect(fact(within(panel).getByRole('article', { name: 'retry' }), 'Reported retry delay')).toHaveTextContent('Unknown');
    const zero = within(panel).getByRole('article', { name: 'Peer 6' });
    expect(fact(zero, 'Pages read')).toHaveTextContent(/^0$/);
    expect(fact(zero, 'Records written')).toHaveTextContent(/^0$/);
    expect(document.body).not.toHaveTextContent(/new-state-with-private|invalid-private-timestamp|https:\/\/user|bad-time/);
  });

  it('does not show a problem notice for synced or pulling peers', async () => {
    renderSettings({ ready: true, sync: { peers: { idle: { state: 'synced', at: completed }, active: { state: 'pulling', pages: 0, changed: 0 } } } });
    await screen.findByRole('region', { name: 'Configured peer sync status' });
    expect(screen.queryByRole('status', { name: 'Peer sync needs attention' })).not.toBeInTheDocument();
  });

  it('marks cached peer observations as stale when readiness refresh fails and preserves local diagnostics', async () => {
    const { fetcher, client } = renderSettings({ ready: true, collector: { state: 'partial' }, sync: { peers: { remote: { state: 'incomplete', last_synced_at: lastSuccess } } } });
    await screen.findByRole('region', { name: 'Configured peer sync status' });
    fetcher.mockImplementation(async () => { throw new Error('private failure details'); });
    await act(async () => { await client.refetchQueries({ queryKey: ['collector-ready'] }); });
    expect(await screen.findByText('Peer status could not be refreshed. Showing the last reported status.')).toBeVisible();
    expect(screen.getByText('Collection status is unavailable.')).toBeVisible();
    expect(screen.getByRole('status', { name: 'Peer sync needs attention' })).toHaveTextContent('refresh failed');
    expect(document.body).not.toHaveTextContent('private failure details');
  });

  it.each([{}, { sync: { peers: {} } }, { sync: { peers: [] } }])('omits the peer panel when peers are not reported: %j', async (response) => {
    renderSettings({ ready: true, ...response });
    const service = screen.getByRole('heading', { name: 'Service' }).closest('section')!;
    await waitFor(() => expect(within(service).getAllByText('Healthy')).toHaveLength(2));
    expect(screen.queryByRole('region', { name: 'Configured peer sync status' })).not.toBeInTheDocument();
    expect(screen.queryByRole('status', { name: 'Peer sync needs attention' })).not.toBeInTheDocument();
  });
});
