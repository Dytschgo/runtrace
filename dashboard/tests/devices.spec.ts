import AxeBuilder from '@axe-core/playwright';
import { expect, test, type Page } from '@playwright/test';

/** A hub whose Tailscale state and computers the test decides. */
async function hub(page: Page, state: { hub: object; can_change?: boolean; devices?: Record<string, { last_contact_at: string | null; mcp: boolean }> }) {
  const asked: { action: string; name: string; allow_mcp: boolean }[] = [];
  const s = { can_change: true, devices: {}, advice: 'Tailscale is installed but not connected.', serve_command: 'tailscale serve --bg --https=12443 http://127.0.0.1:4310', ...state };
  await page.route('**/api/v1/devices', async (route) => {
    if (route.request().method() === 'GET') return route.fulfill({ json: s });
    expect(route.request().headers()['x-runtrace-action']).toBe('device');
    const body = route.request().postDataJSON();
    asked.push(body);
    if (body.action === 'add' && s.devices[body.name]) return route.fulfill({ status: 422, json: { error: { message: `${body.name} is already connected.` } } });
    if (body.action === 'remove') delete s.devices[body.name];
    if (body.action === 'add') s.devices[body.name] = { last_contact_at: null, mcp: body.allow_mcp };
    if (body.action === 'mcp') s.devices[body.name].mcp = body.allow_mcp;
    return route.fulfill({ json: { name: body.name, unix: `curl install-agent.sh | sh -s -- rtc1-${body.action}`, windows: `irm install-agent.ps1 rtc1-${body.action}` } });
  });
  return { s, asked };
}
const panel = (page: Page) => page.locator('.panel').filter({ has: page.getByRole('heading', { name: 'Connected computers' }) });

for (const width of [1280, 390]) test(`a computer is added, watched until it connects, and removed at ${width}px`, async ({ page }) => {
  await page.setViewportSize({ width, height: 900 });
  const { s, asked } = await hub(page, { hub: { state: 'not_serving' } });
  await page.goto('/?page=Settings');
  const p = panel(page);
  await expect(p.getByText('No other computer sends its history here yet.')).toBeVisible();
  await p.getByRole('button', { name: 'Add a computer' }).click();
  await expect(p.getByText('First, make this hub reachable')).toBeVisible();
  await expect(p.locator('.command code')).toContainText('tailscale serve');
  s.hub = { state: 'ready', url: 'https://hub.example:12443' };
  await p.getByRole('button', { name: 'Check again' }).click();
  const reachable = p.getByText('This hub is reachable at');
  const [mark, line] = [await reachable.locator('svg').boundingBox(), await reachable.locator('.mono').boundingBox()];
  if (width > 1000) expect(Math.abs(mark!.y + mark!.height / 2 - line!.y - line!.height / 2), 'the check mark sits on the line it belongs to').toBeLessThan(6);
  const name = p.getByLabel('Name of the other computer');
  await expect(name).toBeFocused();
  await name.fill('Mac Mini');
  await expect(p.getByText('Shown in the dashboard as mac-mini.')).toBeVisible();
  await name.press('Enter');
  await expect(p.getByRole('heading', { name: 'Run this on mac-mini' })).toBeFocused();
  expect(asked).toEqual([{ action: 'add', name: 'mac-mini', allow_mcp: false }]);
  await expect(p.locator('.copy-block')).toContainText('install-agent.sh');
  await p.getByRole('radio', { name: 'Windows' }).check();
  await expect(p.locator('.copy-block')).toContainText('install-agent.ps1');
  await expect(p.getByText('Waiting for mac-mini…')).toBeVisible();
  // Contrast is judged on the settled colours, not halfway through the switch's fade.
  await page.waitForFunction(() => !document.querySelector('.devices')!.getAnimations({ subtree: true }).some((x) => x instanceof CSSTransition));
  const axe = await new AxeBuilder({ page }).include('.devices').analyze();
  expect(axe.violations).toEqual([]);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  s.devices['mac-mini'].last_contact_at = '2026-11-08T13:36:00Z';
  await expect(p.getByText('mac-mini is connected')).toBeVisible({ timeout: 8_000 });
  await p.getByRole('button', { name: 'Done' }).click();
  await p.getByLabel('Let agents on mac-mini query this hub over MCP').click();
  await expect(p.getByLabel('Let agents on mac-mini query this hub over MCP')).toBeChecked();
  await p.getByRole('button', { name: 'Remove mac-mini' }).click();
  await p.getByRole('button', { name: 'Remove mac-mini' }).click();
  await expect(p.getByText('No other computer sends its history here yet.')).toBeVisible();
  expect(asked.map((a) => a.action)).toEqual(['add', 'mcp', 'remove']);
});

test('a refused name says why, and another computer can only look', async ({ page }) => {
  const devices = { laptop: { last_contact_at: '2026-11-08T13:00:00Z', mcp: true } };
  const { s } = await hub(page, { hub: { state: 'ready', url: 'https://hub.example' }, devices });
  await page.goto('/?page=Settings');
  const p = panel(page);
  await p.getByRole('button', { name: 'Add a computer' }).click();
  await p.getByLabel('Name of the other computer').fill('laptop');
  await p.getByRole('button', { name: 'Create the command' }).click();
  await expect(p.getByRole('alert')).toHaveText('laptop is already connected.');
  s.can_change = false;
  await page.reload();
  await expect(p.getByText('open the dashboard on the hub itself')).toBeVisible();
  await expect(p.getByText('may query over MCP')).toBeVisible();
  await expect(p.getByRole('button')).toHaveCount(0);
});
