import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Entity } from '../lib/types';
import ActivityPage from './ActivityPage';
import SearchPage from './SearchPage';

afterEach(() => { vi.unstubAllGlobals(); });

function record(instance: string, kind: string, label: string, second = 0): Entity {
  return {
    id: label, source_id: label, instance_id: instance, project_id: 'project', thread_id: 'thread', run_id: 'shared',
    kind, occurred_at: new Date(Date.UTC(2026, 0, 1, 0, 0, second)).toISOString(),
    data: kind === 'tool' ? { tool_name: label } : { content_redacted: label, requested_model: label },
  };
}

function openPage(page: 'Activity' | 'Search', search: string, rows: (params: URLSearchParams) => Entity[] | Promise<Entity[]>) {
  history.replaceState({}, '', '?page=' + page + '&range=all&' + search);
  vi.stubGlobal('fetch', async (url: string) => {
    const { pathname, searchParams } = new URL(url, location.origin);
    const data = /\/(timeline|search)$/.test(pathname) ? await rows(searchParams) : [];
    return Response.json({ data });
  });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  render(<QueryClientProvider client={client}>{page === 'Activity' ? <ActivityPage /> : <SearchPage />}</QueryClientProvider>);
}

function pendingPage() {
  let resolve!: (rows: Entity[]) => void;
  const promise = new Promise<Entity[]>(done => { resolve = done; });
  return { promise, resolve };
}

describe('Activity feed', () => {
  it('keeps work on different instances separate and scopes every expanded thread link', async () => {
    openPage('Activity', 'project=project', () => [
      record('b', 'tool', 'b2', 4), record('a', 'tool', 'a2', 3),
      record('b', 'tool', 'b1', 2), record('a', 'tool', 'a1', 1),
    ]);
    const groups = await screen.findAllByRole('button', { name: '2 tool calls' });
    expect(groups).toHaveLength(2);
    fireEvent.click(groups[0]);
    expect(screen.queryByText('a1')).toBeNull();
    fireEvent.click(groups[1]);
    const links = screen.getAllByRole('link');
    expect(links.map(link => link.textContent)).toEqual(['b1', 'b2', 'a1', 'a2']);
    for (const link of links) {
      const params = new URL((link as HTMLAnchorElement).href).searchParams;
      expect(Object.fromEntries(params)).toMatchObject({
        page: 'Threads', id: 'thread', instance: link.textContent![0], project: 'project',
      });
    }
  });

  it('folds only the matching instance’s run into a prompt', async () => {
    openPage('Activity', '', () => [
      record('a', 'run', 'own model', 3), record('b', 'run', 'other model', 2), record('a', 'prompt', 'question', 1),
    ]);
    const prompt = await screen.findByRole('link', { name: 'question' });
    expect(prompt.closest('li')).toHaveTextContent('own model');
    expect(screen.getByRole('link', { name: 'other model' })).toHaveAttribute('href', expect.stringContaining('instance=b'));
    expect(prompt).toHaveAttribute('href', expect.stringContaining('instance=a'));
  });

  it('starts a new kind at the first page, preserving filters and hiding page two while waiting', async () => {
    const next = pendingPage();
    const requests: URLSearchParams[] = [];
    openPage('Activity', 'offset=25&limit=25&project=p&instance=a&model=m&run_status=completed', p => {
      requests.push(p);
      return p.has('kind') ? next.promise : [record('a', 'answer', 'old answer')];
    });
    await screen.findByText('old answer');
    fireEvent.click(screen.getByRole('radio', { name: 'Prompts' }));
    expect(screen.queryByText('old answer')).toBeNull();
    expect(screen.getByRole('status', { name: 'Loading events' })).toBeInTheDocument();
    expect(new URLSearchParams(location.search).has('offset')).toBe(false);
    expect(Object.fromEntries(requests[1])).toMatchObject({
      offset: '0', limit: '25', kind: 'prompt', project: 'p', instance: 'a', model: 'm', run_status: 'completed',
    });
    next.resolve([record('a', 'prompt', 'new prompt')]);
    expect(await screen.findByText('new prompt')).toBeInTheDocument();
  });

  it.each(['all', 'prompt'])('can leave an empty second page of %s records', async kind => {
    openPage('Activity', 'offset=25&kind=' + kind, p => Number(p.get('offset')) ? [] : [record('a', 'prompt', 'first')]);
    const previous = await screen.findByRole('button', { name: 'Previous page' });
    expect(previous).toBeEnabled();
    fireEvent.click(previous);
    expect(await screen.findByText('first')).toBeInTheDocument();
  });
});

describe('Search results', () => {
  it.each([['Next page', 0, 25], ['Previous page', 25, 0]] as const)('waits for %s before showing its range or allowing another step', async (button, from, to) => {
    const next = pendingPage();
    const results = (start: number) => Array.from({ length: 25 }, (_, i) => record('a', 'prompt', 'match ' + (start + i)));
    const range = (start: number) => (start + 1) + '–' + (start + 25);
    openPage('Search', 'q=match&offset=' + from, p => Number(p.get('offset')) === from ? results(from) : next.promise);
    await screen.findByText(range(from));
    fireEvent.click(screen.getByRole('button', { name: button }));
    expect(screen.queryByText(range(to))).toBeNull();
    expect(screen.queryByRole('list')).toBeNull();
    expect(screen.queryByRole('navigation', { name: 'Pagination' })).toBeNull();
    expect(screen.getByRole('status', { name: 'Searching' })).toBeInTheDocument();
    next.resolve(results(to));
    await screen.findByText(range(to));
    expect(within(screen.getByRole('list')).getAllByRole('listitem')[0]).toHaveTextContent('match ' + to);
    fireEvent.click(screen.getByRole('button', { name: from === 0 ? 'Previous page' : 'Next page' }));
    expect(screen.getByText(range(from))).toBeInTheDocument();
  });
});
