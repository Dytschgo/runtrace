import AxeBuilder from '@axe-core/playwright';
import { expect, test } from './fixture';

// On a large screen the page grows with the window instead of sitting in a narrow column, and nothing scrolls sideways.
for (const width of [2560, 3440]) {
  for (const name of ['Overview', 'Harnesses', 'Cost', 'Threads', 'Quota and Resets']) {
    test(`${name}: fills a ${width}px window without sideways scroll`, async ({ page }) => {
      await page.setViewportSize({ width, height: 1200 });
      await page.goto(`/?page=${encodeURIComponent(name)}`);
      await expect(page.getByRole('heading', { name, level: 1 })).toBeAttached();
      await page.waitForLoadState('networkidle');
      const m = await page.evaluate(() => {
        const vw = document.documentElement.clientWidth;
        const boxes = [...document.querySelectorAll('.page > *')].map((e) => e.getBoundingClientRect()).filter((r) => r.width > 0);
        const left = Math.min(...boxes.map((r) => r.left));
        const right = Math.max(...boxes.map((r) => r.right));
        const wide = document.documentElement.scrollWidth > innerWidth
          ? [...document.querySelectorAll<HTMLElement>('body *')].filter((el) => el.getBoundingClientRect().right > innerWidth + 1 && !el.closest('.table-scroll, .nav')).slice(0, 4).map((el) => `${el.tagName}.${el.className}`)
          : [];
        return { share: (right - left) / vw, wide };
      });
      expect(m.wide, 'no page-level sideways scroll').toEqual([]);
      expect(m.share, 'content spans most of the window').toBeGreaterThanOrEqual(0.85);
      // Content still starts inside the gutter: the page is not stretched edge to edge.
      expect(m.share).toBeLessThan(1);

      const a11y = await new AxeBuilder({ page }).analyze();
      expect(a11y.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).slice(0, 3).join(' | ')}`)).toEqual([]);
    });
  }
}

test('a wide table shows the columns a laptop keeps in the CSV', async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto('/?page=Threads');
  const table = page.getByRole('region', { name: /threads/i }).first();
  await expect(table.getByRole('columnheader', { name: /Tokens/ })).toBeVisible();
  await expect(table.getByRole('columnheader', { name: /Capture/ })).toBeHidden();

  await page.setViewportSize({ width: 2560, height: 1200 });
  await expect(table.getByRole('columnheader', { name: /Capture/ })).toBeVisible();
  await expect(table.getByRole('columnheader', { name: /Depth/ })).toBeVisible();
});
