// The full existing Playwright suite (both projects), no retries, with its own fixture service on `port`.
// The suite's global setup builds and serves the synthetic fixture with the given binary.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { DASHBOARD } from './common.mjs';

export async function runSuite({ exe, outDir, port }) {
  const dir = path.join(outDir, 'playwright');
  fs.mkdirSync(dir, { recursive: true });
  const report = path.join(dir, 'report.json');
  const cli = path.join(DASHBOARD, 'node_modules', '@playwright', 'test', 'cli.js');
  if (!fs.existsSync(cli)) throw new Error('dashboard/node_modules is missing. Run "npm ci" in dashboard/ first.');
  const env = {
    ...process.env,
    RUNTRACE_EXE: exe,
    RUNTRACE_FIXTURE_PORT: String(port),
    RUNTRACE_TEST_OUTPUT: path.join(dir, 'test-results'),
    PLAYWRIGHT_JSON_OUTPUT_NAME: report,
  };
  delete env.RUNTRACE_BASE_URL;
  const log = fs.openSync(path.join(dir, 'suite.log'), 'w');
  const started = Date.now();
  const code = await new Promise((resolve) => {
    const child = spawn(process.execPath, [cli, 'test', '--retries=0', '--reporter=list,json'], { cwd: DASHBOARD, env, stdio: ['ignore', log, log], windowsHide: true });
    child.once('exit', (c) => resolve(c ?? -1));
  });
  fs.closeSync(log);
  console.log(`playwright suite exited ${code} after ${((Date.now() - started) / 1000).toFixed(0)} s; report ${report}`);
  if (!fs.existsSync(report)) throw new Error(`No Playwright JSON report; see ${path.join(dir, 'suite.log')}`);
  return { code, report };
}
