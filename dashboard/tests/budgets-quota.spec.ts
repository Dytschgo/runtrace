import AxeBuilder from '@axe-core/playwright';
import { type Page } from '@playwright/test';
import { expect, fixtureOnly, NOW, test } from './fixture';

// Live budgets, "if you keep going like this", quota notification settings and agent integrations, each with its empty,
// stale or unsupported state, at desktop and phone width. The service answers are replaced where a state is needed.

const iso = (t: number) => new Date(t).toISOString();
const envelope = (data: unknown[]) => ({ data, capture_quality: 'partial', limit: 100, offset: 0, timezone: 'UTC', null_semantics: 'null means unavailable, never zero' });
const noOverflow = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);
const axe = async (page: Page, include: string) => (await new AxeBuilder({ page }).include(include).analyze()).violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(' | ')}`);

const STATUS = {
  as_of: iso(NOW), thread_id: null, session_id: null, spend_data_age_seconds: 12,
  reservations: [{ reservation_id: 'r-1', provider: 'codex', agent: 'codex-cli', model: 'gpt-6.1-sol', thread_id: null, session_id: 'synthetic-session', estimate: { tokens: 4000, quota_pct: 0.15 }, held: { tokens: 5200, usd: null, quota_pct: 0.2 }, expires_at: iso(NOW + 4 * 60_000) }],
  budgets: [{ period: 'day', resource: 'usd', provider: null, window: null, limit: 10, headroom: 1.5, remaining: null, problem: null }],
  quota_windows: [
    { period: 'quota_window', resource: 'quota_pct', provider: 'codex', window: 'five_hour', limit: 100, headroom: 38.5, remaining: null, problem: null, used_percentage: 55, sampled_at: iso(NOW - 60_000), reset_at: iso(NOW + 2 * 3_600_000), age_seconds: 60, budget_projected_used_percentage: 61.5 },
    { period: 'quota_window', resource: 'quota_pct', provider: 'claude', window: 'five_hour', limit: 100, headroom: null, remaining: null, problem: 'No fresh, complete quota and forecast data for the five_hour window.', used_percentage: null, sampled_at: null, reset_at: null, age_seconds: null, budget_projected_used_percentage: null },
  ],
  decisions: [
    { at: iso(NOW - 30_000), provider: 'claude', agent: 'claude-code', thread_id: null, session_id: 's2', estimate: { quota_pct: 5 }, allowed: false, reason: 'The 5-hour quota window has 2.1 points left after the forecast, less than this estimate.', reservation_id: null },
    { at: iso(NOW - 90_000), provider: 'codex', agent: 'codex-cli', thread_id: null, session_id: 'synthetic-session', estimate: { tokens: 4000, quota_pct: 0.15 }, allowed: true, reason: null, reservation_id: 'r-1' },
  ],
};

for (const width of [1280, 390]) test(`Settings shows live holds, headroom and decisions with their reasons at ${width}px`, async ({ page }) => {
  await page.setViewportSize({ width, height: 900 });
  await page.route('**/api/v1/budget/status**', (r) => r.fulfill({ json: STATUS }));
  await page.goto('/?page=Settings');
  const live = page.locator('section.panel, .panel').filter({ has: page.getByRole('heading', { name: 'Budgets right now' }) });
  const holds = live.getByRole('region', { name: 'Active reservations' });
  await expect(holds).toContainText('codex-cli');
  await expect(holds).toContainText('session synthetic-session');
  await expect(holds).toContainText('4,000 tokens · 0.15 points');
  await expect(holds).toContainText('in 4m 00s');
  const room = live.locator('.live-headroom');
  await expect(room.filter({ hasText: 'All providers · Today (UTC)' })).toContainText('$1.50');
  await expect(room.filter({ hasText: 'All providers · Today (UTC)' })).toHaveAttribute('data-tight', 'true');
  await expect(room.filter({ hasText: 'Codex · 5-hour' })).toContainText('38.5 points');
  // A window the service cannot measure says why, and is never drawn as empty or full.
  await expect(room.filter({ hasText: 'Claude Code · 5-hour' })).toContainText('Unknown');
  await expect(room.filter({ hasText: 'Claude Code · 5-hour' }).locator('.live-headroom-bar span')).toHaveCount(0);
  const decisions = live.locator('.live-decisions li');
  await expect(decisions.first()).toHaveAttribute('data-allowed', 'false');
  await expect(decisions.first()).toContainText('Refused');
  await expect(decisions.first()).toContainText('less than this estimate');
  await expect(decisions.nth(1)).toContainText('Allowed');
  expect(await noOverflow(page)).toBe(true);
  expect(await axe(page, '.live-budget')).toEqual([]);
});

test('an idle service says nothing is held and nobody has asked, and a stale reading is called out', async ({ page }) => {
  await page.route('**/api/v1/budget/status**', (r) => r.fulfill({ json: { ...STATUS, spend_data_age_seconds: 4000, reservations: [], budgets: [], decisions: [], quota_windows: [{ ...STATUS.quota_windows[0], age_seconds: 900 }] } }));
  await page.goto('/?page=Settings');
  const live = page.locator('.live-budget');
  await expect(live).toContainText('No agent is holding budget right now.');
  await expect(live).toContainText('No agent has asked since the service started.');
  await expect(live.locator('.live-stale')).toContainText('Imported spend is older than the budget allows');
  await expect(live.locator('.live-stale')).toContainText('One quota reading is older than the budget allows');
});

test('the Quota page carries a compact budget card with the tightest limit and the last decision', async ({ page }) => {
  await page.route('**/api/v1/budget/status**', (r) => r.fulfill({ json: STATUS }));
  await page.goto('/?page=Quota%20and%20Resets');
  const card = page.locator('.budget-card');
  await expect(card).toContainText('1 hold by codex-cli');
  await expect(card).toContainText('All providers · Today (UTC): $1.50 left');
  await expect(card).toContainText('Refused');
  await expect(card).toContainText('less than this estimate');
  await card.getByRole('link', { name: 'Settings › Budgets' }).click();
  await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
});

test('if you keep going like this: a time only with its band, a level at the reset otherwise, and no forecast said plainly', async ({ page }) => {
  const pt = (h: number, used: number, lower: number, upper: number) => ({ at: iso(NOW + h * 3_600_000), used_percentage: used, lower_used_percentage: lower, upper_used_percentage: upper });
  const base = { reset_passed: false, window_minutes: 300, sampled_at: iso(NOW - 60_000), source: 'synthetic', plan: null };
  const rows = [
    // Lasts: 40% now, the pace carries it to about 72% at the reset, between 60% and 85%.
    { ...base, provider: 'codex', window: 'five_hour', used_percentage: 40, reset_at: iso(NOW + 3 * 3_600_000), forecast: { as_of: iso(NOW), current_used_percentage: 40, at_1h: pt(1, 50, 46, 55), at_3h: pt(3, 72, 60, 85), at_reset: pt(3, 72, 60, 85), limit_hit_at: null, limit_hit_band: null, limit_hit_supported: false, if_pace_continues_at_reset_used_percentage: 70, method: 'recent_pace_and_window_history', coverage: { samples: 9, historical_windows: 3 } } },
    // A crossing the service does not stand behind is said softly, without a time to plan around.
    { ...base, provider: 'grok', window: 'five_hour', used_percentage: 70, reset_at: iso(NOW + 4 * 3_600_000), forecast: { as_of: iso(NOW), current_used_percentage: 70, at_1h: pt(1, 85, 75, 95), at_3h: pt(3, 100, 90, 100), at_reset: pt(4, 100, 92, 100), limit_hit_at: iso(NOW + 2.5 * 3_600_000), limit_hit_band: null, limit_hit_supported: false, if_pace_continues_at_reset_used_percentage: 100, method: 'recent_pace_and_window_history', coverage: { samples: 3, historical_windows: 0 } } },
    // No forecast.
    { ...base, provider: 'claude', window: 'five_hour', used_percentage: 20, reset_at: iso(NOW + 2 * 3_600_000), forecast: null },
  ];
  await page.route('**/api/v1/**', (r) => {
    const name = new URL(r.request().url()).pathname.replace('/api/v1/', '');
    if (name === 'quota/current') return r.fulfill({ json: envelope(rows) });
    if (name === 'budget/status') return r.fulfill({ json: { ...STATUS, reservations: [], decisions: [] } });
    return r.fulfill({ json: envelope([]) });
  });
  await page.goto('/?page=Quota%20and%20Resets');
  const panel = page.locator('.keep-panel');
  await expect(panel.getByRole('heading', { name: 'If you keep going like this' })).toBeVisible();
  const lasts = panel.locator('.keep-row', { hasText: 'Codex · 5-hour' });
  await expect(lasts).toHaveAttribute('data-kind', 'lasts');
  await expect(lasts.locator('.keep-text')).toContainText('About 70% used at the reset (range 60%–85%), so it lasts until the reset.');
  await expect(lasts.locator('.keep-1h')).toContainText('In an hour about 50% used (46%–55%)');
  await expect(lasts.locator('.keep-bar')).toHaveAttribute('aria-label', /40% used now, about 70% at the reset if the pace holds \(range 60% to 85%\)/);
  const maybe = panel.locator('.keep-row', { hasText: 'Grok · 5-hour' });
  await expect(maybe).toHaveAttribute('data-kind', 'maybe');
  await expect(maybe.locator('.keep-text')).toContainText('Could reach the limit around 17:07, but recent use is too uneven to warn.');
  const none = panel.locator('.keep-row', { hasText: 'Claude Code · 5-hour' });
  await expect(none).toHaveAttribute('data-kind', 'none');
  await expect(none.locator('.keep-text')).toContainText('No forecast');
  await expect(none.locator('.keep-text')).not.toContainText('%');
  // The hint states how far the forecast can be trusted.
  await expect(panel.locator('.hint')).toContainText('60–68%');
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 900 });
    expect(await noOverflow(page)).toBe(true);
    expect(await axe(page, '.keep-panel')).toEqual([]);
  }
});

test('quota notifications save through the service, snooze a provider, and can go back to config.toml', async ({ page }) => {
  let settings = { notifications: true, early_notice_used_pct: null as number | null, muted_providers: [] as string[], source: 'config', snooze_minutes: 30, snoozed: [] as { provider: string; snoozed_until: string }[] };
  const puts: unknown[] = [];
  let snoozed: string | null = null;
  await page.route('**/api/v1/quota/notifications/settings', async (r) => {
    const method = r.request().method();
    if (method === 'PUT') { const body = r.request().postDataJSON(); puts.push(body); settings = { ...settings, ...body, source: 'saved' }; }
    if (method === 'DELETE') settings = { ...settings, notifications: true, early_notice_used_pct: null, muted_providers: [], source: 'config' };
    return r.fulfill({ json: settings });
  });
  await page.route('**/api/v1/quota/notifications/snooze', async (r) => {
    snoozed = r.request().postDataJSON().provider;
    settings = { ...settings, snoozed: [{ provider: snoozed!, snoozed_until: iso(NOW + 30 * 60_000) }] };
    return r.fulfill({ json: { provider: snoozed, snoozed_until: iso(NOW + 30 * 60_000) } });
  });
  await page.route('**/api/v1/quota/current', (r) => r.fulfill({ json: envelope([{ provider: 'claude', window: 'five_hour', used_percentage: 30, reset_at: iso(NOW + 3_600_000), sampled_at: iso(NOW) }, { provider: 'codex', window: 'five_hour', used_percentage: 30, reset_at: iso(NOW + 3_600_000), sampled_at: iso(NOW) }]) }));
  await page.goto('/?page=Settings');
  const form = page.getByRole('form', { name: 'Quota notification settings' });
  await expect(form).toContainText('From config.toml.');
  const pct = form.getByRole('spinbutton', { name: 'Early reminder at percent used' });
  await expect(pct).toBeDisabled();
  await form.getByRole('checkbox', { name: 'Also remind me early, when a window reaches' }).check();
  await pct.fill('85');
  await form.getByRole('checkbox', { name: /Claude Code/ }).check();
  await expect(form).toContainText('Not saved yet.');
  await form.getByRole('button', { name: 'Save notifications' }).click();
  await expect(form).toContainText('Saved here; these win over config.toml.');
  expect(puts.at(-1)).toEqual({ notifications: true, early_notice_used_pct: 85, muted_providers: ['claude'] });
  await page.getByRole('button', { name: 'Snooze 30 min: Codex' }).click();
  await expect(page.locator('.notify-snooze-list li', { hasText: 'Codex' })).toContainText('Snoozed until');
  expect(snoozed).toBe('codex');
  await form.getByRole('button', { name: 'Use config.toml again' }).click();
  await expect(form).toContainText('From config.toml.');
  await expect(form.getByRole('checkbox', { name: /Claude Code/ })).not.toBeChecked();
  expect(await axe(page, '.notify')).toEqual([]);
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await noOverflow(page)).toBe(true);
});

test('an older service that cannot save notification settings shows the config.toml way instead', async ({ page }) => {
  await page.route('**/api/v1/quota/notifications/settings', (r) => r.fulfill({ status: 404, json: { error: { code: 'not_found' } } }));
  await page.goto('/?page=Settings');
  const panel = page.locator('.notify-legacy');
  await expect(panel).toContainText('Set them under [quota] in config.toml');
  await expect(panel.getByRole('region', { name: 'Notification settings for config.toml' }).or(panel.locator('pre'))).toContainText('early_notice_used_pct = 80');
});

test('the integrations page shows each agent\'s snippet and commands, copies them, and never runs the install', async ({ page, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const posts: string[] = [];
  page.on('request', (r) => { if (r.method() !== 'GET' && r.url().includes('/api/v1/')) posts.push(r.url()); });
  await page.goto('/?page=Settings');
  const panel = page.locator('.integrations');
  await panel.getByRole('combobox', { name: 'Agent' }).selectOption('codex');
  await expect(panel.getByText('runtrace integrations install --agent codex --dry-run')).toBeVisible();
  await expect(panel.getByText('runtrace integrations install --agent codex --apply')).toBeVisible();
  await panel.getByText('Or paste it yourself (TOML in $CODEX_HOME/config.toml or ~/.codex/config.toml)').click();
  const snippet = panel.getByRole('region', { name: 'Codex CLI MCP registration' });
  await expect(snippet).toContainText('[mcp_servers.runtrace]');
  await panel.getByRole('button', { name: 'Copy Codex CLI MCP registration' }).click();
  await expect(panel.getByRole('button', { name: 'Copied Codex CLI MCP registration' })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toContain('command = "runtrace"');
  await expect(panel.getByRole('region', { name: 'Budget instructions', exact: true })).toContainText('can_i_spend');
  await panel.getByRole('button', { name: 'Copy Budget instructions' }).click();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toContain('report_spend');
  await panel.getByRole('combobox', { name: 'Agent' }).selectOption('claude');
  await panel.getByText('Optional: check every prompt with a hook').click();
  await expect(panel.getByRole('region', { name: 'Claude Code prompt hook' })).toContainText('UserPromptSubmit');
  expect(posts, 'the page never changes anything on the service').toEqual([]);
  expect(await axe(page, '.integrations')).toEqual([]);
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await noOverflow(page)).toBe(true);
});

test('the overview never downloads the turn history, and reads its window from the service\'s sums', async ({ page }) => {
  fixtureOnly();
  const asked: string[] = [];
  page.on('request', (r) => { if (r.url().includes('/api/v1/')) asked.push(new URL(r.url()).pathname + new URL(r.url()).search); });
  for (const range of ['all', '7d', '24h']) {
    await page.goto(`/?range=${range}`);
    await page.waitForLoadState('networkidle');
    await expect(page.locator('.tokens-hero strong')).toHaveAttribute('title', /tokens$/);
  }
  expect(asked.filter((u) => u.startsWith('/api/v1/model-turns') && !/[?&]id=/.test(u)), 'no whole-history turn reads').toEqual([]);
  expect(asked.some((u) => u.startsWith('/api/v1/usage/series') && u.includes('bucket_minutes=1440'))).toBe(true);
  expect(asked.some((u) => u.startsWith('/api/v1/usage/series') && u.includes('bucket_minutes=60') && u.includes('since='))).toBe(true);
  expect(asked.some((u) => u.startsWith('/api/v1/usage/threads'))).toBe(true);
});

test('the harness headline comes from the service\'s sums before any turn is read', async ({ page }) => {
  fixtureOnly();
  const order: string[] = [];
  page.on('request', (r) => { const u = new URL(r.url()); if (u.pathname.startsWith('/api/v1/usage/harnesses') || u.pathname.startsWith('/api/v1/model-turns')) order.push(`ask ${u.pathname}`); });
  page.on('response', (r) => { const u = new URL(r.url()); if (u.pathname.startsWith('/api/v1/usage/harnesses')) order.push('answer /api/v1/usage/harnesses'); });
  await page.goto('/?page=Harnesses&range=all');
  await expect(page.locator('.balance-side b').first()).toHaveText(/%$/);
  await expect(page.getByRole('heading', { name: 'How they compare' })).toBeVisible();
  await expect(page.getByRole('table', { name: 'Harnesses compared' })).toBeVisible({ timeout: 30_000 });
  const firstTurns = order.indexOf('ask /api/v1/model-turns');
  expect(firstTurns, 'turns are read for the comparison').toBeGreaterThan(-1);
  expect(order.indexOf('answer /api/v1/usage/harnesses'), 'the headline answer comes first').toBeLessThan(firstTurns);
});
