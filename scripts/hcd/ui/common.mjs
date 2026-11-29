// Shared pieces of the M8 harness: where things are, which pages exist, and the synthetic fixture service.
// The service is the real `runtrace serve` binary (release build, embedded dashboard) over the synthetic fixture that
// `runtrace fixture` builds, exactly as dashboard/tests/global-setup.ts does it. It never reads a real database or source.
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const HERE = path.dirname(fileURLToPath(import.meta.url));
export const REPO = path.resolve(HERE, '..', '..', '..');
export const DASHBOARD = path.join(REPO, 'dashboard');
/** The instant the fixture is built for and the service clock is pinned to (same default as the browser suite). */
export const FIXTURE_NOW = '2026-11-08T13:37:00.000Z';

/** Navigation pages, read from the dashboard's own list so the harness follows it, plus Search. */
export function pages() {
  const src = fs.readFileSync(path.join(DASHBOARD, 'src', 'lib', 'url.ts'), 'utf8');
  const m = src.match(/export const PAGES = \[([\s\S]*?)\] as const/);
  if (!m) throw new Error('Could not find PAGES in dashboard/src/lib/url.ts');
  const names = [...m[1].matchAll(/'([^']+)'/g)].map((x) => x[1]);
  return [...names, 'Search'];
}

/** The URL path each page is measured at. range=all makes the view independent of the browser clock. */
export function pageUrl(base, name) {
  const p = new URLSearchParams({ page: name, range: 'all' });
  if (name === 'Search') p.set('q', 'the');
  return `${base}/?${p}`;
}

export const slug = (name) => name.toLowerCase().replace(/[^a-z0-9]+/g, '-');

export function arg(name, fallback) {
  const i = process.argv.indexOf(`--${name}`);
  return i > 0 && i + 1 < process.argv.length ? process.argv[i + 1] : fallback;
}

export function defaultExe() {
  const target = process.env.CARGO_TARGET_DIR || path.join(REPO, 'target');
  return path.join(target, 'release', process.platform === 'win32' ? 'runtrace.exe' : 'runtrace');
}

const toml = (p) => p.replace(/\\/g, '/');

/** Builds the fixture in `dir` and serves it on `port`. Returns { base, pid, stop }. */
export async function startFixture({ exe, port, dir }) {
  if (!fs.existsSync(exe)) throw new Error(`No service binary at ${exe}. Build it with "cargo build --release --locked" or pass --exe.`);
  const dist = path.join(DASHBOARD, 'dist');
  if (!fs.existsSync(path.join(dist, 'index.html'))) throw new Error('dashboard/dist is missing. Run "npm ci && npm run build" in dashboard/ first.');
  fs.mkdirSync(dir, { recursive: true });
  const config = path.join(dir, 'config.toml');
  fs.writeFileSync(config, [
    '[server]', 'host = "127.0.0.1"', `port = ${port}`,
    '[dashboard]', 'timezone = "Europe/Zurich"', `assets_path = "${toml(dist)}"`,
    '[storage]', `duckdb_path = "${toml(path.join(dir, 'fixture.duckdb'))}"`, `archive_path = "${toml(path.join(dir, 'archive'))}"`,
    'hot_retention_days = 30', 'content_retention_days = 90', 'zstd_level = 3', 'memory_limit_mb = 1024',
    '[capture]', 'default_policy = "redacted_only"', 'store_stream_chunks = false',
    '[source]', 'instance_id = "local"', 'display_name = "Fixture"', `sqlite_path = "${toml(path.join(dir, 'no-source.sqlite'))}"`, 'poll_seconds = 60', 'collect_on_serve = false', '',
  ].join('\n'));
  const env = { ...process.env, RUNTRACE_CONFIG: config, RUNTRACE_TEST_FIXTURES: '1', RUNTRACE_NOW: FIXTURE_NOW, RUNTRACE_NO_UPDATE_CHECK: '1' };
  for (const k of ['T3UI_DB', 'T3UI_SOURCE', 'T3UI_CONFIG', 'T3UI_NOW', 'RUNTRACE_DB', 'RUNTRACE_SOURCE', 'RUNTRACE_HOME', 'RUNTRACE_BASE_URL']) delete env[k];

  fs.writeFileSync(path.join(dir, 'fixture-report.json'), execFileSync(exe, ['fixture', '--now', FIXTURE_NOW], { env, cwd: dir, encoding: 'utf8' }));
  const log = path.join(dir, 'serve.log');
  const out = fs.openSync(log, 'a');
  const child = spawn(exe, ['serve'], { env, cwd: dir, stdio: ['ignore', out, out], windowsHide: true });
  const pid = child.pid;
  let exited = null;
  child.once('exit', (code) => { exited = code ?? -1; });
  const base = `http://127.0.0.1:${port}`;
  const stop = async () => {
    if (child.exitCode === null && exited === null) {
      const gone = new Promise((r) => child.once('exit', r));
      process.kill(pid);
      await Promise.race([gone, new Promise((r) => setTimeout(r, 10_000))]);
    }
    fs.closeSync(out);
  };
  try {
    const deadline = Date.now() + 60_000;
    for (;;) {
      if (exited !== null) throw new Error(`runtrace serve exited with ${exited}; see ${log}`);
      if (Date.now() > deadline) throw new Error(`runtrace serve not ready on ${port}; see ${log}`);
      try {
        const body = await (await fetch(`${base}/health/ready`)).json();
        if (body.pid !== pid) throw new Error(`Port ${port} answers for process ${body.pid}, not the fixture service ${pid}.`);
        if (body.ready) break;
      } catch (e) {
        if (e instanceof Error && e.message.startsWith('Port ')) throw e;
      }
      await new Promise((r) => setTimeout(r, 250));
    }
    // Release builds embed the dashboard; refuse to measure an older one than dashboard/dist.
    const served = await (await fetch(`${base}/`)).text();
    if (served !== fs.readFileSync(path.join(dist, 'index.html'), 'utf8')) {
      throw new Error('The binary embeds a different dashboard than dashboard/dist. Run npm run build, then cargo build --release --locked.');
    }
  } catch (e) {
    await stop();
    throw e;
  }
  return { base, pid, stop };
}
