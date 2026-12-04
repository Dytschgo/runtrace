import fs from 'node:fs';
import path from 'node:path';
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, fixtureOnly, NOW, test } from './fixture';

// The cost-history notice, with the service's scan progress (GET /api/v1/cost/progress) answered by the test.
// RUNTRACE_BANNER_SCREENS names a folder to keep a desktop and a phone screenshot of each state in.

const DAY = 86_400_000;
const running = {
  state: 'scanning', files_done: 1_234, files_total: 5_678, files_failed: 0, bytes_done: 812_000_000, bytes_total: 3_400_000_000,
  oldest_covered_at: new Date(NOW - 26 * DAY).toISOString(), turns_exactly_priced: 98_765, eta_seconds: 170,
};
const covered = new Intl.DateTimeFormat('en-GB', { timeZone: 'Europe/Zurich', day: 'numeric', month: 'short' }).format(new Date(running.oldest_covered_at));

/** Answers the progress route with whatever `answer()` returns now, and counts the requests. */
async function serve(page: Page, answer: () => { status?: number; json?: unknown; body?: string }) {
  const seen = { count: 0 };
  await page.route('**/api/v1/cost/progress', (r) => {
    seen.count += 1;
    const a = answer();
    return a.body !== undefined ? r.fulfill({ status: a.status ?? 200, contentType: 'text/html', body: a.body }) : r.fulfill({ status: a.status ?? 200, json: a.json });
  });
  return seen;
}

const notice = (page: Page) => page.locator('.cost-notice');
const screens = process.env.RUNTRACE_BANNER_SCREENS;
async function keep(page: Page, name: string) {
  if (!screens) return;
  fs.mkdirSync(screens, { recursive: true });
  await page.screenshot({ path: path.join(screens, `${name}.png`) });
}

for (const [name, width, height] of [['desktop', 1440, 900], ['phone', 390, 844]] as const) {
  test(`a running scan reads as exact back to a day, filling in, with files and exact turns, at ${name} width`, async ({ page }) => {
    fixtureOnly();
    await page.setViewportSize({ width, height });
    await serve(page, () => ({ json: running }));
    await page.goto('/?page=Cost&range=all');
    await expect(page.getByRole('heading', { name: 'Cost', level: 1 })).toBeVisible();
    const n = notice(page);
    await expect(n).toContainText(`Cost history: exact back to ${covered}, filling in… (ETA about 3 min)`, { timeout: 15_000 });
    await expect(n).toContainText('1,234 of 5,678 log files read · 98,765 turns exactly priced');
    await expect(n).toContainText(`Costs before ${covered} are shown as estimated until their logs are read.`);
    await expect(n).toHaveAttribute('role', 'status');
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    expect((await new AxeBuilder({ page }).include('.notice-stack').analyze()).violations).toEqual([]);
    await keep(page, `running-${name}`);
  });

  for (const [state, json, title] of [
    ['pending', { ...running, state: 'pending', files_done: 0, files_total: 0, oldest_covered_at: null, turns_exactly_priced: 0, eta_seconds: null }, 'Cost history: waiting to start…'],
    ['paused', { ...running, state: 'paused', eta_seconds: null }, `Cost history: exact back to ${covered}, paused.`],
    ['retrying', { ...running, state: 'retrying', files_failed: 2, eta_seconds: null }, `Cost history: exact back to ${covered}; the last read failed, retrying.`],
    ['failed', { ...running, state: 'failed', files_done: 0, files_total: 0, oldest_covered_at: null, eta_seconds: null }, 'Cost history: the scan could not start.'],
  ] as const) test(`a ${state} scan says so plainly at ${name} width`, async ({ page }) => {
    fixtureOnly();
    await page.setViewportSize({ width, height });
    await serve(page, () => ({ json }));
    await page.goto('/?page=Cost&range=all');
    await expect(notice(page)).toContainText(title, { timeout: 15_000 });
    await expect(notice(page)).toHaveAttribute('data-kind', state);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    expect((await new AxeBuilder({ page }).include('.notice-stack').analyze()).violations).toEqual([]);
    await keep(page, `${state}-${name}`);
  });

  test(`a scan with no movement for five minutes reads as stalled at ${name} width`, async ({ page }) => {
    fixtureOnly();
    await page.setViewportSize({ width, height });
    await serve(page, () => ({ json: running }));
    await page.goto('/?page=Cost&range=all');
    await expect(notice(page)).toHaveAttribute('data-kind', 'scanning', { timeout: 15_000 });
    await page.clock.fastForward('06:00');
    await expect(notice(page)).toHaveAttribute('data-kind', 'stalled', { timeout: 15_000 });
    await expect(notice(page)).toContainText(/no progress for [5-9] min\./);
    expect((await new AxeBuilder({ page }).include('.notice-stack').analyze()).violations).toEqual([]);
    await keep(page, `stalled-${name}`);
  });

  test(`a scan that completes takes the notice away and stops asking at ${name} width`, async ({ page }) => {
    fixtureOnly();
    await page.setViewportSize({ width, height });
    let done = false;
    const seen = await serve(page, () => ({ json: done ? { ...running, state: 'complete', files_done: 5_678, eta_seconds: null } : running }));
    await page.goto('/?page=Cost&range=all');
    await expect(notice(page)).toBeVisible({ timeout: 15_000 });
    done = true;
    await page.clock.fastForward('00:16');
    await expect(notice(page)).toHaveCount(0, { timeout: 15_000 });
    const after = seen.count;
    await page.clock.fastForward('02:00');
    await page.waitForTimeout(300);
    expect(seen.count).toBe(after);
    await keep(page, `done-${name}`);
  });

  test(`an older service without the route shows nothing and is asked once at ${name} width`, async ({ page }) => {
    fixtureOnly();
    await page.setViewportSize({ width, height });
    const seen = await serve(page, () => ({ status: 404, json: { error: { code: 'not_found' } } }));
    await page.goto('/?page=Cost&range=all');
    await expect.poll(() => seen.count, { timeout: 15_000 }).toBe(1);
    await page.clock.fastForward('01:00');
    await page.waitForTimeout(300);
    expect(seen.count).toBe(1);
    await expect(notice(page)).toHaveCount(0);
    await keep(page, `missing-route-${name}`);
  });
}

test('a fallback page instead of JSON reads as a missing route', async ({ page }) => {
  fixtureOnly();
  await serve(page, () => ({ body: '<!doctype html><title>Runtrace</title>' }));
  await page.goto('/?page=Cost&range=all');
  await expect(page.getByRole('heading', { name: 'Cost', level: 1 })).toBeVisible();
  await page.clock.fastForward('00:05');
  await page.waitForTimeout(300);
  await expect(notice(page)).toHaveCount(0);
});

test('the notice appears on the Overview and on a thread, not on pages without cost figures', async ({ page }) => {
  fixtureOnly();
  const seen = await serve(page, () => ({ json: running }));
  await page.goto('/?page=Models&range=all');
  await expect(page.getByRole('heading', { name: 'Models', level: 1 })).toBeVisible();
  await page.clock.fastForward('00:05');
  await page.waitForTimeout(300);
  expect(seen.count).toBe(0);
  await expect(notice(page)).toHaveCount(0);

  await page.goto('/?range=all');
  await expect(notice(page)).toBeVisible({ timeout: 15_000 });

  await page.goto('/?page=Cost&range=all');
  await page.locator('.panel', { has: page.getByRole('heading', { name: 'Most expensive threads' }) }).locator('a.row-link').first().click();
  await expect(page.getByRole('heading', { name: 'Why was this expensive?' })).toBeVisible();
  await expect(notice(page)).toBeVisible({ timeout: 15_000 });
});

test('the notice floats, so the page does not move when it arrives', async ({ page }) => {
  fixtureOnly();
  await page.emulateMedia({ reducedMotion: 'reduce' });
  // The answer is held back until the page has been measured without it.
  let release = () => {};
  const held = new Promise<void>((r) => { release = r; });
  await page.route('**/api/v1/cost/progress', async (r) => { await held; await r.fulfill({ json: running }); });
  await page.goto('/?page=Cost&range=all');
  const heading = page.getByRole('heading', { name: 'Cost', level: 1 });
  await expect(page.locator('.stat', { hasText: 'Estimated cost' }).locator('.stat-value')).toContainText('$', { timeout: 30_000 });
  const before = await heading.boundingBox();
  release();
  await expect(notice(page)).toBeVisible({ timeout: 15_000 });
  expect(await heading.boundingBox()).toEqual(before);
  expect(await page.locator('.notice-stack').evaluate((el) => getComputedStyle(el).position)).toBe('fixed');
});

test('a hidden tab stops asking, and hiding the notice keeps it hidden until the state changes', async ({ page }) => {
  fixtureOnly();
  let state = 'scanning';
  const seen = await serve(page, () => ({ json: { ...running, state } }));
  await page.goto('/?page=Cost&range=all');
  await expect(notice(page)).toBeVisible({ timeout: 15_000 });
  await page.evaluate(() => {
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  const hiddenAt = seen.count;
  await page.clock.fastForward('01:00');
  await page.waitForTimeout(300);
  expect(seen.count).toBe(hiddenAt);
  await page.evaluate(() => {
    Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' });
    document.dispatchEvent(new Event('visibilitychange'));
  });

  await notice(page).getByRole('button', { name: 'Hide the cost history notice' }).click();
  await expect(notice(page)).toHaveCount(0);
  state = 'failed';
  await page.clock.fastForward('00:16');
  await expect(notice(page)).toHaveAttribute('data-kind', 'failed', { timeout: 15_000 });
});
