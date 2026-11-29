// axe-core over every page at desktop and phone widths, in its loaded state and in the interactive states the browser
// suite reaches: every disclosure opened, the filter panel, the shortcuts dialog, a hint, a tool-call dialog, a thread,
// a thread's story and a selected agent-tree node. The browser clock is pinned to the fixture's instant, like the suite.
import fs from 'node:fs';
import path from 'node:path';
import { chromium } from 'playwright';
import AxeBuilder from '@axe-core/playwright';
import { FIXTURE_NOW, pages, pageUrl } from './common.mjs';

export const AXE_TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa', 'best-practice'];
export const VIEWPORTS = [
  { name: 'desktop', width: 1280, height: 900 },
  { name: 'phone', width: 390, height: 844 },
];

const settle = async (page) => {
  await page.waitForLoadState('networkidle', { timeout: 30_000 }).catch(() => {});
  await page.waitForTimeout(400);
};

/** Opens every visible closed disclosure button, one at a time. Returns how many were opened (0 = state not applicable). */
async function openAllDisclosures(page) {
  let opened = 0;
  for (let i = 0; i < 40; i++) {
    const handle = await page.evaluateHandle(() => [...document.querySelectorAll('button[aria-expanded="false"]:not([data-hcd-opened])')]
      .find((el) => { const r = el.getBoundingClientRect(); return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility !== 'hidden'; }) ?? null);
    const el = handle.asElement();
    if (!el) break;
    await el.evaluate((e) => e.setAttribute('data-hcd-opened', '1'));
    await el.click({ timeout: 5_000 }).catch(() => {});
    opened++;
    await page.waitForTimeout(150);
  }
  if (opened) await settle(page);
  return opened;
}

/**
 * Extra states. `required` states that cannot be reached count as failed page-states (the harness must not quietly lose
 * coverage); optional ones that do not apply are left out.
 */
const STATES = [
  { id: 'disclosures-open', pages: 'all', required: false, run: async (page) => (await openAllDisclosures(page)) > 0 },
  {
    id: 'shortcuts-dialog', pages: ['Overview'], required: true, run: async (page) => {
      await page.locator('body').click({ position: { x: 5, y: 400 } }).catch(() => {});
      await page.keyboard.press('?');
      await page.getByRole('dialog', { name: 'Keyboard shortcuts' }).waitFor({ state: 'visible', timeout: 10_000 });
      return true;
    },
  },
  {
    id: 'hint-open', pages: ['Overview'], required: true, run: async (page) => {
      const hint = page.locator('.hint').filter({ visible: true }).first();
      await hint.click({ timeout: 10_000 });
      await page.locator('.hint[data-open="true"]').first().waitFor({ timeout: 5_000 });
      return true;
    },
  },
  {
    id: 'tool-call-dialog', pages: ['Tool Calls'], required: true, run: async (page) => {
      await page.locator('.data-table').last().locator('tbody .row-link').first().click({ timeout: 30_000 });
      await page.getByRole('dialog').waitFor({ state: 'visible', timeout: 10_000 });
      await settle(page);
      return true;
    },
  },
  {
    id: 'thread-detail', pages: ['Threads'], required: true, run: async (page) => {
      await page.locator('table .row-link, table .list-title').first().click({ timeout: 30_000 });
      await page.waitForURL(/[?&]id=/, { timeout: 10_000 });
      await page.locator('h1[data-page-title]').waitFor({ timeout: 30_000 });
      await settle(page);
      return true;
    },
  },
  {
    id: 'thread-story', pages: ['Threads'], required: true, run: async (page) => {
      await page.locator('a[aria-label^="Play the story"]').first().click({ timeout: 30_000 });
      await page.waitForURL(/story=1/, { timeout: 10_000 });
      await page.getByRole('button', { name: /^(Play|Pause)$/ }).first().waitFor({ timeout: 30_000 });
      await settle(page);
      return true;
    },
  },
  {
    id: 'tree-node-selected', pages: ['Agent Trees'], required: true, run: async (page) => {
      await page.getByRole('tree').waitFor({ timeout: 30_000 });
      const child = page.getByRole('treeitem', { level: 2 }).first();
      await child.click({ timeout: 10_000 });
      await settle(page);
      return true;
    },
  },
];

const summarize = (v) => ({ id: v.id, impact: v.impact, tags: v.tags, help: v.help, nodes: v.nodes.length, targets: v.nodes.slice(0, 5).map((n) => n.target.join(' ')) });

export async function runAxe({ base, outDir }) {
  const dir = path.join(outDir, 'axe');
  fs.mkdirSync(dir, { recursive: true });
  const browser = await chromium.launch({ headless: true });
  const results = [];
  try {
    for (const vp of VIEWPORTS) {
      for (const name of pages()) {
        for (const state of [{ id: 'loaded', pages: 'all', required: true, run: async () => true }, ...STATES]) {
          if (state.pages !== 'all' && !state.pages.includes(name)) continue;
          const context = await browser.newContext({ viewport: { width: vp.width, height: vp.height }, timezoneId: 'Europe/Zurich' });
          await context.clock.install({ time: Date.parse(FIXTURE_NOW) });
          const page = await context.newPage();
          const row = { page: name, viewport: vp.name, state: state.id, reached: false, error: null, violations: [] };
          try {
            await page.goto(pageUrl(base, name));
            await page.getByRole('heading', { name, level: 1 }).waitFor({ state: 'attached', timeout: 30_000 });
            await settle(page);
            row.reached = await state.run(page);
            if (row.reached) {
              const res = await new AxeBuilder({ page }).withTags(AXE_TAGS).analyze();
              row.violations = res.violations.map(summarize);
              row.passes = res.passes.length;
              row.incomplete = res.incomplete.length;
              row.axeVersion = res.testEngine?.version;
            }
          } catch (e) {
            row.error = String(e?.message ?? e).split('\n')[0];
          } finally {
            await context.close();
          }
          if (!row.reached && !state.required && !row.error) continue; // not applicable on this page
          results.push(row);
          const v = row.violations.reduce((n, x) => n + x.nodes, 0);
          console.log(`axe ${vp.name} ${name} [${state.id}]: ${row.reached ? `${row.violations.length} rules, ${v} nodes${row.violations.length ? ` (${row.violations.map((x) => x.id).join(', ')})` : ''}` : `NOT REACHED ${row.error ?? ''}`}`);
        }
      }
    }
  } finally {
    await browser.close();
  }
  fs.writeFileSync(path.join(dir, 'axe-results.json'), JSON.stringify({ tags: AXE_TAGS, viewports: VIEWPORTS, results }, null, 2));
  return results;
}
