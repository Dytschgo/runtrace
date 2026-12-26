import { expect, test } from './fixture';

test('two runs open side by side from a thread, swap, and keep their link', async ({ page, request }) => {
  const threads = (await (await request.get('/api/v1/threads?limit=2')).json()).data as { source_id: string; instance_id: string; data: { title: string } }[];
  const [a, b] = threads;
  const errors: string[] = [];
  page.on('pageerror', (e) => errors.push(e.message));
  await page.goto(`/?page=Threads&range=all&id=${encodeURIComponent(a.source_id)}&instance=${encodeURIComponent(a.instance_id)}`);
  await page.getByRole('link', { name: 'Compare', exact: true }).click();
  await page.getByRole('searchbox', { name: 'Filter runs by title' }).fill(b.data.title);
  await page.getByRole('region', { name: 'Runs to compare with' }).getByRole('link', { name: b.data.title, exact: true }).first().click();

  const answer = await (await request.get(`/api/v1/compare/threads?${new URLSearchParams({ id: a.source_id, instance: a.instance_id, other: new URL(page.url()).searchParams.get('compare')!, other_instance: new URL(page.url()).searchParams.get('compare_instance')! })}`)).json();
  const row = page.getByRole('region', { name: 'What changed' }).getByRole('row', { name: /^Tool calls/ });
  await expect(row.getByRole('cell')).toHaveText([
    answer.data[0].tool_calls.toLocaleString('en-US'), answer.data[1].tool_calls.toLocaleString('en-US'),
    answer.change.tool_calls === 0 ? 'Same' : `${answer.change.tool_calls > 0 ? '+' : '−'}${Math.abs(answer.change.tool_calls).toLocaleString('en-US')}`,
  ]);
  await page.getByRole('link', { name: 'Swap' }).click();
  await expect(row.getByRole('cell').first()).toHaveText(answer.data[1].tool_calls.toLocaleString('en-US'));
  await page.reload();
  await expect(row.getByRole('cell').first()).toHaveText(answer.data[1].tool_calls.toLocaleString('en-US'));

  await page.setViewportSize({ width: 390, height: 844 });
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBeTruthy();
  // The difference is the point of the page, so a phone shows it without scrolling sideways.
  await expect.poll(async () => { const box = (await row.getByRole('cell').last().boundingBox())!; return box.x + box.width; }).toBeLessThanOrEqual(390);
  expect(errors).toEqual([]);
});
