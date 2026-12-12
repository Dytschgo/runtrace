import type { Page, Route } from '@playwright/test';
import { expect, test } from './fixture';

function row(instance: string, kind: string, label: string, second = 0) {
  return {
    id: label, source_id: label, instance_id: instance, project_id: 'project', thread_id: 'shared-thread', run_id: 'shared-run',
    kind, occurred_at: new Date(Date.UTC(2026, 10, 8, 12, 0, second)).toISOString(),
    data: kind === 'tool' ? { tool_name: label } : { content_redacted: label, requested_model: label },
  };
}

async function delayRoute(page: Page, glob: string, handle: (route: Route, pause: Promise<void>) => Promise<unknown>) {
  let release!: () => void;
  const pause = new Promise<void>(done => { release = done; });
  await page.route(glob, async route => { await handle(route, pause); });
  return release;
}

for (const width of [390, 1280]) {
  test.describe(`investigation at ${width}px`, () => {
    test.use({ viewport: { width, height: 900 } });

    test('machine identity stays on prompt, run and expanded work links', async ({ page }) => {
      const data = [
        row('west', 'tool', 'west newer tool', 9), row('east', 'tool', 'east newer tool', 8),
        row('west', 'tool', 'west earlier tool', 7), row('east', 'tool', 'east earlier tool', 6),
        row('west', 'run', 'west own model', 5), row('east', 'run', 'east own model', 4),
        row('east', 'prompt', 'east question', 3),
      ];
      await page.route('**/api/v1/timeline?**', route => route.fulfill({ json: { data } }));
      await page.goto('/?page=Activity&range=all&project=project');
      const prompt = page.getByRole('link', { name: 'east question', exact: true });
      await expect(prompt.locator('xpath=ancestor::li[1]')).toContainText('east own model');
      await page.getByRole('button', { name: '2 tool calls', exact: true }).click();
      await page.locator('.feed-toggle').filter({ hasText: '1 run' }).click();
      const westTool = page.getByRole('link', { name: 'west earlier tool', exact: true });
      for (const [name, machine] of [['east question', 'east'], ['west own model', 'west'],
        ['east earlier tool', 'east'], ['east newer tool', 'east'], ['west earlier tool', 'west'], ['west newer tool', 'west']]) {
        const link = page.getByRole('link', { name, exact: true });
        await expect(link).toBeVisible();
        const href = new URL((await link.getAttribute('href'))!, page.url());
        expect(Object.fromEntries(href.searchParams)).toMatchObject({ page: 'Threads', id: 'shared-thread', instance: machine, project: 'project' });
      }
      await westTool.click();
      await expect.poll(() => new URL(page.url()).searchParams.get('instance')).toBe('west');
    });

    test('kind reset hides old rows while a filtered first page is pending', async ({ page }) => {
      const requests: URLSearchParams[] = [];
      const release = await delayRoute(page, '**/api/v1/timeline?**', async (route, pause) => {
        const p = new URL(route.request().url()).searchParams;
        requests.push(p);
        if (p.has('kind')) await pause;
        const data = p.has('kind') ? [row('east', 'prompt', 'new prompt')] : [row('east', 'answer', 'old answer')];
        await route.fulfill({ json: { data } });
      });
      try {
        await page.goto('/?page=Activity&range=all&project=project&instance=east&limit=25&offset=25');
        await expect(page.getByText('old answer', { exact: true })).toBeVisible();
        await page.getByRole('radio', { name: 'Prompts' }).click();
        await expect(page.getByRole('status', { name: 'Loading events' })).toBeVisible();
        await expect(page.getByText('old answer', { exact: true })).toHaveCount(0);
        expect(new URL(page.url()).searchParams.has('offset')).toBe(false);
        await expect.poll(() => requests.find(p => p.get('kind') === 'prompt')?.get('offset')).toBe('0');
        expect(Object.fromEntries(requests.find(p => p.get('kind') === 'prompt')!)).toMatchObject({ project: 'project', instance: 'east', limit: '25' });
      } finally { release(); }
      await expect(page.getByText('new prompt', { exact: true })).toBeVisible();
    });

    test('empty deep pages offer a way back in All and in a selected kind', async ({ page }) => {
      await page.route('**/api/v1/timeline?**', route => {
        const offset = Number(new URL(route.request().url()).searchParams.get('offset'));
        return route.fulfill({ json: { data: offset ? [] : [row('east', 'prompt', 'first page prompt')] } });
      });
      for (const kind of ['', '&kind=prompt']) {
        await page.goto('/?page=Activity&range=all&limit=25&offset=25' + kind);
        await expect(page.getByText('No records on this page', { exact: true })).toBeVisible();
        await page.getByRole('button', { name: 'Previous page' }).click();
        await expect(page.getByText('first page prompt', { exact: true })).toBeVisible();
      }
    });

    test('search hides results and pagination until the requested page arrives', async ({ page }) => {
      const release = await delayRoute(page, '**/api/v1/search?**', async (route, pause) => {
        const offset = Number(new URL(route.request().url()).searchParams.get('offset'));
        if (offset) await pause;
        await route.fulfill({ json: { data: Array.from({ length: 25 }, (_, i) => row('east', 'prompt', 'rubric match ' + (offset + i))) } });
      });
      try {
        await page.goto('/?page=Search&range=all&q=rubric');
        await expect(page.getByText('1–25', { exact: true })).toBeVisible();
        await page.getByRole('button', { name: 'Next page' }).click();
        await expect(page.getByRole('status', { name: 'Searching' })).toBeVisible();
        await expect(page.locator('ol.results')).toHaveCount(0);
        await expect(page.getByText('26–50', { exact: true })).toHaveCount(0);
        await expect(page.getByRole('navigation', { name: 'Pagination' })).toHaveCount(0);
      } finally { release(); }
      await expect(page.getByText('26–50', { exact: true })).toBeVisible();
      await expect(page.locator('ol.results li').first()).toContainText('match 25');
    });

    test('Tool Analysis retains the sample and retries after a shorter full scan', async ({ page }) => {
      let sampleRead = false;
      let broken = true;
      await page.route('**/api/v1/tool-calls?**', route => {
        const p = new URL(route.request().url()).searchParams;
        const offset = Number(p.get('offset'));
        const limit = Number(p.get('limit'));
        if (sampleRead && broken && !offset && limit > 500) return route.fulfill({ status: 400, json: {} });
        if (offset && broken) return route.fulfill({ status: 500, json: {} });
        sampleRead = true;
        const data = Array.from({ length: Math.max(0, Math.min(limit, 1300 - offset)) },
          (_, i) => row('east', 'tool', 'synthetic-call-' + (offset + i)));
        return route.fulfill({ json: { data } });
      });
      await page.route('**/api/v1/overview**', route => route.fulfill({ json: { data: [{ kind: 'tool', count: 1300 }] } }));
      await page.goto('/?page=Tool%20Calls&range=all&scan=all');
      const note = page.getByText('Could not read the rest.', { exact: false });
      await expect(note).toContainText('Latest 1,000 of 1,300 calls.');
      broken = false;
      await page.getByRole('button', { name: 'Retry', exact: true }).click();
      await expect(page.getByText('All 1,300 calls read', { exact: true })).toBeVisible();
    });
  });
}
