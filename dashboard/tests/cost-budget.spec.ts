import AxeBuilder from '@axe-core/playwright';
import { expect, fixtureOnly, NOW, test } from './fixture';
import { PAGES } from '../src/lib/url';

// Cost, why a thread was expensive, budgets, forecasts without data, and the early reads index.html makes.
const envelope = (data: unknown[]) => ({ data, capture_quality: 'partial', limit: 100, offset: 0, timezone: 'UTC', null_semantics: 'null means unavailable, never zero' });

for (const width of [1280, 390]) test(`the cost page shows totals, coverage and the price catalog at ${width}px`, async ({ page }, testInfo) => {
  fixtureOnly();
  await page.setViewportSize({ width, height: 900 });
  await page.goto('/?page=Cost&range=all');
  await expect(page.getByRole('heading', { name: 'Cost', level: 1 })).toBeVisible();
  const total = page.locator('.stat', { hasText: 'Estimated cost' }).locator('.stat-value');
  // The fixture has unpriced turns, so the total is a lower bound.
  await expect(total).toContainText('$');
  await expect(total.locator('.lower-bound')).toHaveCount(1);
  await expect(page.locator('.cost-status')).toContainText('Unpriced model');
  await expect(page.locator('.cost-status')).toContainText('Priced');
  await expect(page.getByRole('img', { name: /^Cost by token type: Input \d+%/ })).toBeVisible();
  await page.locator('summary', { hasText: 'Price catalog' }).click();
  await expect(page.getByRole('region', { name: 'Price catalog' })).toContainText('claude-opus-5-5');
  await expect(page.locator('.cost-sources a').first()).toHaveAttribute('href', /^https:\/\//);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  expect((await new AxeBuilder({ page }).analyze()).violations).toEqual([]);
  await page.screenshot({ path: testInfo.outputPath(`cost-${width}.png`), fullPage: true });
});

test('the most expensive thread explains its cost in two sentences', async ({ page }) => {
  fixtureOnly();
  await page.goto('/?page=Cost&range=all');
  const first = page.locator('.panel', { has: page.getByRole('heading', { name: 'Most expensive threads' }) }).locator('a.row-link').first();
  await first.click();
  const panel = page.locator('.panel', { has: page.getByRole('heading', { name: 'Why was this expensive?' }) });
  const text = (await panel.locator('.cost-why-text').textContent()) ?? '';
  expect(text).toMatch(/\$\d/);
  // Exactly two sentences, from a fixed template.
  expect(text.split(/(?<=\.)\s+(?=[A-Z0-9])/).length).toBe(2);
  await expect(panel.getByRole('region', { name: 'Turns that drove the cost' })).toBeVisible();
  expect((await new AxeBuilder({ page }).include('.cost-why').analyze()).violations).toEqual([]);
});

test('budgets are saved through the service and a headroom check releases what it held', async ({ page }) => {
  const policy = { estimate_margin_pct: 30, forecast_safety_pct: 50, max_quota_age_seconds: 180, max_spend_age_seconds: 900, reservation_seconds: 300, limits: [] as unknown[] };
  let saved: Record<string, unknown> | null = null;
  let released: string | null = null;
  await page.route('**/api/v1/budget', async (r) => {
    if (r.request().method() === 'PUT') { saved = r.request().postDataJSON(); return r.fulfill({ json: saved }); }
    return r.fulfill({ json: policy });
  });
  await page.route('**/api/v1/budget/can-i-spend', (r) => r.fulfill({ json: {
    allowed: true, reason: null, reservation_id: 'res-1', expires_at: new Date(NOW + 300_000).toISOString(),
    constraints: [{ period: 'day', resource: 'usd', provider: null, window: null, limit: 10, headroom: 6.5, remaining: 5.2, problem: null }],
    quota: [], suggested_smaller_estimate: null,
  } }));
  await page.route('**/api/v1/budget/release', async (r) => { released = r.request().postDataJSON().reservation_id; return r.fulfill({ json: { released: true } }); });
  await page.goto('/?page=Settings');
  const budgets = page.locator('.panel', { has: page.getByRole('heading', { name: 'Budgets' }) });
  await budgets.getByRole('button', { name: 'Add a limit' }).click();
  await budgets.getByLabel('Limit (USD)').fill('12.5');
  await budgets.getByRole('button', { name: 'Save budgets' }).click();
  await expect(budgets.getByText('Saved. The service checks against these from now on.')).toBeVisible();
  expect(saved).toMatchObject({ limits: [{ provider: null, period: 'day', resource: 'usd', limit: 12.5, window: null }] });
  await budgets.getByRole('button', { name: 'Check headroom' }).click();
  const result = budgets.locator('.budget-result');
  await expect(result).toContainText('This estimate fits');
  await expect(result.getByRole('region', { name: 'Headroom by limit' })).toContainText('$6.50');
  await expect(result).toContainText('released right away');
  expect(released).toBe('res-1');
  expect((await new AxeBuilder({ page }).include('.budget').analyze()).violations).toEqual([]);
});

test('a window the service cannot project says it has no forecast', async ({ page }) => {
  const reset = new Date(NOW + 2 * 3_600_000).toISOString();
  await page.route('**/api/v1/**', (r) => {
    const name = new URL(r.request().url()).pathname.replace('/api/v1/', '');
    if (name === 'quota/current') return r.fulfill({ json: envelope([{ provider: 'codex', window: 'five_hour', used_percentage: 40, reset_at: reset, reset_passed: false, window_minutes: 300, sampled_at: new Date(NOW - 60_000).toISOString(), forecast: null }]) });
    return r.fulfill({ json: envelope([]) });
  });
  await page.goto('/?page=Quota%20and%20Resets');
  const card = page.locator('.quota-card').first();
  await expect(card.locator('.quota-pace')).toContainText('No forecast');
  await expect(card.locator('.quota-pace[data-soon]')).toHaveCount(0);
  await expect(page.locator('.quota-summary')).not.toContainText('forecast to run out');
});

// index.html asks for each page's first reads before the app loads (early.js). If a page asked for different URLs,
// those reads would be wasted and left unused here.
for (const range of ['all', null]) test(`every page uses the reads index.html made for it (${range ?? 'default window'})`, async ({ page }) => {
  fixtureOnly();
  for (const name of [...PAGES, 'Search']) {
    const p = new URLSearchParams({ page: name });
    if (range) p.set('range', range);
    if (name === 'Search') p.set('q', 'the');
    await page.goto(`/?${p}`);
    await page.waitForLoadState('networkidle');
    // Overview takes its comparison read only once its headline is drawn, which on a slow machine is after the network went quiet.
    await expect.poll(() => page.evaluate(() => Object.keys((window as unknown as { __rtEarly?: object }).__rtEarly ?? { missing: true })), name).toEqual([]);
  }
});
