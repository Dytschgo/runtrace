// M8 entry point: node run.mjs [--exe <runtrace>] [--out <runsRoot>] [--runs 3] [--port 4440] [--suite-port 4441]
//   [--chrome-ports 4442-4449] [--only lighthouse,axe,suite] [--run-dir <existing run dir>]
// Measures an already-built release binary over the synthetic fixture, then scores the run.
import fs from 'node:fs';
import path from 'node:path';
import { arg, defaultExe, startFixture } from './common.mjs';
import { runLighthouse } from './lighthouse.mjs';
import { runAxe } from './axe.mjs';
import { runSuite } from './suite.mjs';
import { print, score } from './score.mjs';

const exe = path.resolve(arg('exe', defaultExe()));
const runsRoot = path.resolve(arg('out', 'D:\\Scratch\\Runtrace\\hcd-ui\\runs'));
const stamp = new Date().toISOString().replace(/[-:]/g, '').replace(/\.\d+Z$/, 'Z');
const runDir = path.resolve(arg('run-dir', path.join(runsRoot, stamp)));
const runs = Number(arg('runs', '3'));
const port = Number(arg('port', '4440'));
const suitePort = Number(arg('suite-port', '4441'));
const [lo, hi] = arg('chrome-ports', '4442-4449').split('-').map(Number);
const chromePorts = Array.from({ length: (hi ?? lo) - lo + 1 }, (_, k) => lo + k);
const only = new Set(arg('only', 'lighthouse,axe,suite').split(','));

fs.mkdirSync(runDir, { recursive: true });
fs.writeFileSync(path.join(runDir, 'run.json'), JSON.stringify({ exe, runs, port, suitePort, chromePorts, only: [...only], startedAt: new Date().toISOString(), node: process.version, platform: process.platform }, null, 2));
console.log(`M8 run ${runDir}\nbinary ${exe}`);

if (only.has('lighthouse') || only.has('axe')) {
  const fixtureDir = path.join(runDir, 'fixture');
  const svc = await startFixture({ exe, port, dir: fixtureDir });
  console.log(`fixture service ${svc.base} (pid ${svc.pid})`);
  try {
    // Lighthouse first, on a quiet machine; axe after it.
    if (only.has('lighthouse')) await runLighthouse({ base: svc.base, outDir: runDir, runs, chromePorts });
    if (only.has('axe')) await runAxe({ base: svc.base, outDir: runDir });
  } finally {
    await svc.stop();
    if (!process.argv.includes('--keep-fixture')) fs.rmSync(fixtureDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
    fs.rmSync(path.join(runDir, 'tmp'), { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
}
if (only.has('suite')) await runSuite({ exe, outDir: runDir, port: suitePort });

print(score(runDir));
