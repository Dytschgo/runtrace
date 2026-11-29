// Lighthouse, default (mobile) configuration: mobile screen emulation and simulated slow-4G/4x CPU throttling.
// Each page is measured `runs` times; every JSON report is kept, with the host CPU load during that run.
//
// One headless Chromium serves all runs. Lighthouse opens a fresh tab and clears the origin's cache and storage before
// every run (its default), so runs stay independent. A fresh Chrome per run is not used because on this Windows host a
// killed Chrome keeps its debugging port for several minutes, which exhausts the task's port range. If Chrome dies, it
// is relaunched on the next port that can be bound.
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import lighthouse from 'lighthouse';
import * as chromeLauncher from 'chrome-launcher';
import { chromium } from 'playwright';
import { pages, pageUrl, slug } from './common.mjs';

/** True when nothing holds `port` on 127.0.0.1. Binds rather than connects: an exiting Chrome can keep a listening
 *  socket that refuses connections. */
const bindable = (port) => new Promise((resolve) => {
  const s = net.createServer();
  s.once('error', () => resolve(false));
  s.listen({ port, host: '127.0.0.1', exclusive: true }, () => s.close(() => resolve(true)));
});

async function freePort(pool) {
  for (const port of pool) if (await bindable(port)) return port;
  throw new Error(`No free Chrome debugging port in ${pool[0]}-${pool[pool.length - 1]}.`);
}

/** Whole-host CPU busy share between two os.cpus() snapshots, in percent. */
const cpuTimes = () => os.cpus().reduce((a, c) => { const t = c.times; a.idle += t.idle; a.total += t.user + t.nice + t.sys + t.idle + t.irq; return a; }, { idle: 0, total: 0 });
const busyPct = (a, b) => (b.total - a.total > 0 ? 100 * (1 - (b.idle - a.idle) / (b.total - a.total)) : null);

export async function runLighthouse({ base, outDir, runs = 3, chromePorts }) {
  const dir = path.join(outDir, 'lighthouse');
  fs.mkdirSync(dir, { recursive: true });
  const chromePath = chromium.executablePath();
  const userDataDir = path.join(outDir, 'tmp', 'chrome-lighthouse');
  fs.mkdirSync(userDataDir, { recursive: true });
  let chrome = null;
  const ensureChrome = async () => {
    if (chrome) return chrome;
    const port = await freePort(chromePorts);
    chrome = await chromeLauncher.launch({ chromePath, port, userDataDir, chromeFlags: ['--headless=new', '--no-first-run', '--no-default-browser-check'] });
    return chrome;
  };
  const dropChrome = async () => {
    if (!chrome) return;
    try { await chrome.kill(); } catch { /* a locked profile directory on Windows is not a measurement failure */ }
    chrome = null;
  };

  const index = [];
  try {
    for (const name of pages()) {
      for (let i = 1; i <= runs; i++) {
        const url = pageUrl(base, name);
        const file = path.join(dir, `${slug(name)}-run${i}.json`);
        let perf = null, a11y = null, error = null, attempts = 0, cpu = null;
        // One retry, only when the browser itself was unreachable; a Lighthouse result is never re-rolled.
        for (;;) {
          attempts++;
          try {
            const c = await ensureChrome();
            const before = cpuTimes();
            const result = await lighthouse(url, { port: c.port, hostname: '127.0.0.1', output: 'json', logLevel: 'error', onlyCategories: ['performance', 'accessibility'] });
            cpu = busyPct(before, cpuTimes());
            fs.writeFileSync(file, result.report);
            perf = result.lhr.categories.performance?.score ?? null;
            a11y = result.lhr.categories.accessibility?.score ?? null;
            error = result.lhr.runtimeError?.message ?? null;
            break;
          } catch (e) {
            error = String(e?.message ?? e);
            await dropChrome();
            if (attempts >= 2 || !/webSocket URL|ECONNREFUSED|ECONNRESET|launch|Target closed|Protocol error/i.test(error)) break;
          }
        }
        const row = { page: name, run: i, url, attempts, file: path.basename(file), performance: perf === null ? null : perf * 100, accessibility: a11y === null ? null : a11y * 100, hostCpuBusyPct: cpu === null ? null : Math.round(cpu * 10) / 10, error };
        index.push(row);
        console.log(`lighthouse ${name} #${i}: perf ${row.performance ?? 'n/a'} a11y ${row.accessibility ?? 'n/a'} host cpu ${row.hostCpuBusyPct ?? 'n/a'}%${error ? ` (${error})` : ''}`);
      }
    }
  } finally {
    await dropChrome();
  }
  fs.writeFileSync(path.join(dir, 'index.json'), JSON.stringify(index, null, 2));
  return index;
}
