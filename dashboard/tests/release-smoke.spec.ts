import { expect, fixtureOnly, test } from './fixture';

for (const range of ['all', '7d', '24h']) {
  test(`Cost reconciles provider turns for ${range}`, async ({ page }) => {
    fixtureOnly();
    const response = page.waitForResponse(r => new URL(r.url()).pathname === '/api/v1/overview');
    await page.goto('/?page=Cost&range=' + range);
    const overview = (await (await response).json()).data.find((r: { kind: string }) => r.kind === 'model_turn');
    const priced = overview.priced_turns + overview.local_turns + overview.estimated_tier_turns + overview.estimated_cache_ttl_turns;
    const card = page.locator('.stat').filter({ hasText: 'Turns priced' });
    await expect(card).toContainText(priced.toLocaleString('en-US') + ' of ' + overview.count.toLocaleString('en-US') + ' provider turns');
    await expect(card.locator('.stat-value')).toHaveText(Math.round(100 * priced / overview.count) + '%');
    await expect(page.locator('.cost-status')).toBeVisible();
    const counts = await page.locator('.cost-status li b').allTextContents();
    expect(counts.reduce((sum, value) => sum + Number(value.replaceAll(',', '')), 0)).toBe(overview.count);
    if (range === 'all') await expect(page.locator('#pricing-coverage')).toContainText('legacy session blocks');
  });
}

test('legacy blocks alone do not become unpriced provider turns', async ({ page }) => {
  await page.route('**/api/v1/overview**', route => route.fulfill({ json: { data: [] } }));
  await page.route('**/api/v1/cost/coverage**', route => route.fulfill({ json: {
    data: [{ cost_status: 'no_usage', count: 5, session_log_blocks: 5 }],
  } }));
  await page.goto('/?page=Cost&range=all');
  await expect(page.locator('#pricing-coverage')).toContainText('Excluded 5 legacy session blocks');
  await expect(page.locator('#pricing-coverage')).toContainText('No provider turns');
  await expect(page.locator('.stat').filter({ hasText: 'Turns priced' })).toContainText('No turns');
});

for (const width of [320, 390]) test(`page list and Cost shortcuts at ${width}px`, async ({ page }) => {
  await page.setViewportSize({ width, height: 800 });
  await page.goto('/?range=all');
  await page.getByRole('button', { name: 'All pages' }).click();
  await expect(page.getByRole('link', { name: 'Settings', exact: true })).toBeInViewport();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.getByRole('link', { name: 'Cost', exact: true }).click();
  await expect(page.getByRole('button', { name: 'All pages' })).toHaveAttribute('aria-expanded', 'false');
  await page.getByRole('button', { name: /Pricing coverage/ }).click();
  await expect(page.getByRole('heading', { name: 'Pricing coverage' })).toBeFocused();
  await page.getByRole('button', { name: /Price catalog/ }).click();
  await expect(page.locator('#price-catalog summary')).toBeFocused();
  await expect(page.getByRole('region', { name: 'Price catalog' })).toBeVisible();
});

test('Activity can recover from a filter with no events', async ({ page }) => {
  fixtureOnly();
  await page.goto('/?page=Activity&project=empty-project&range=7d');
  await page.getByRole('button', { name: 'Show all activity' }).click();
  await expect(page.locator('.feed')).toBeVisible();
  expect(new URL(page.url()).searchParams.has('project')).toBe(false);
});

test('a failed wake in an open tab offers a database retry', async ({ page }) => {
  let failed = true;
  await page.route('**/health/ready', route => failed
    ? route.fulfill({ status: 503, json: { ready: false, database_wake_failed_at: '2026-11-08T13:00:00Z' } })
    : route.continue());
  await page.goto('/?page=Activity&range=all');
  const retry = page.getByRole('button', { name: 'Retry database' });
  await expect(retry).toBeVisible();
  failed = false;
  await Promise.all([page.waitForEvent('load'), retry.click()]);
  await expect(page.locator('.feed')).toBeVisible();
  await expect(retry).toHaveCount(0);
  await expect(page).toHaveURL(/page=Activity/);
});
