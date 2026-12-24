import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

// Builds the synthetic fixture into a fresh temporary directory, outside the repository, and serves it on its own port
// with the service's clock pinned to the fixture's instant. The returned function is the teardown: it stops exactly the
// process started here, by its PID, and removes the directory.
// Nothing here touches another installation, its data or its port.

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
export const FIXTURE_PORT = Number(process.env.RUNTRACE_FIXTURE_PORT ?? 4398);

function executable() {
  const named = process.env.RUNTRACE_EXE ?? process.env.RUNTRACE_T3UI;
  const cargoTarget = path.resolve(repo, process.env.CARGO_TARGET_DIR || 'target');
  const exe = named ?? path.join(cargoTarget, 'release', process.platform === 'win32' ? 'runtrace.exe' : 'runtrace');
  if (!fs.existsSync(exe)) throw new Error(`No service binary at ${exe}. Build it with "cargo build --release", or name one in RUNTRACE_EXE.`);
  return exe;
}

/** Optional dynamic Windows builds need their DuckDB DLL; bundled builds are self-contained. */
function duckdbDir(exe: string) {
  if (fs.existsSync(path.join(path.dirname(exe), 'duckdb.dll'))) return null;
  const build = path.join(path.dirname(exe), 'build');
  if (!fs.existsSync(build)) return null;
  const found = fs.readdirSync(build).filter((d) => d.startsWith('libduckdb-sys')).map((d) => path.join(build, d, 'out')).find((d) => fs.existsSync(path.join(d, 'duckdb.dll')));
  return found ?? null;
}

const toml = (p: string) => p.replace(/\\/g, '/');

async function ready(port: number, pid: number, child: ReturnType<typeof spawn>, log: string) {
  const deadline = Date.now() + 60_000;
  let exited: number | null = null;
  child.once('exit', (code) => { exited = code ?? -1; });
  while (Date.now() < deadline) {
    if (exited !== null) throw new Error(`runtrace serve exited with ${exited}. Log:\n${fs.readFileSync(log, 'utf8')}`);
    try {
      const res = await fetch(`http://127.0.0.1:${port}/health/ready`);
      const body = await res.json() as { ready?: boolean; pid?: number };
      // Port taken by something else: never test against it.
      if (body.pid !== pid) throw new Error(`Port ${port} answers for process ${body.pid}, not the fixture service ${pid}. Free the port or set RUNTRACE_FIXTURE_PORT.`);
      if (body.ready) return;
    } catch (error) {
      if (error instanceof Error && error.message.startsWith('Port ')) throw error;
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`runtrace serve did not become ready on port ${port}. Log:\n${fs.readFileSync(log, 'utf8')}`);
}

export default async function globalSetup() {
  if (process.env.RUNTRACE_BASE_URL) return;
  const now = process.env.RUNTRACE_FIXTURE_NOW ?? '2026-11-08T13:37:00.000Z';
  const exe = executable();
  const dist = path.join(repo, 'dashboard', 'dist');
  if (!fs.existsSync(path.join(dist, 'index.html'))) throw new Error('The dashboard is not built. Run "npm run build" in dashboard/ first.');

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'runtrace-fixture-'));
  let child: ReturnType<typeof spawn> | undefined;
  const cleanup = async () => {
    if (child?.pid && child.exitCode === null && child.signalCode === null) {
      const service = child;
      await new Promise<void>((resolve, reject) => {
        const timeout = setTimeout(() => reject(new Error('Fixture still running. Scratch retained.')), 10_000);
        service.once('exit', () => { clearTimeout(timeout); resolve(); });
        service.kill();
      });
    }
    if (process.env.RUNTRACE_KEEP_FIXTURE === '1') console.log(`Fixture kept in ${dir}`);
    else fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  };
  try {
    const config = path.join(dir, 'config.toml');
    fs.writeFileSync(config, [
      '[server]', 'host = "127.0.0.1"', `port = ${FIXTURE_PORT}`,
      '[dashboard]', 'timezone = "Europe/Zurich"', `assets_path = "${toml(dist)}"`,
      '[storage]', `duckdb_path = "${toml(path.join(dir, 'fixture.duckdb'))}"`, `archive_path = "${toml(path.join(dir, 'archive'))}"`,
      'hot_retention_days = 30', 'content_retention_days = 90', 'zstd_level = 3', 'memory_limit_mb = 1024',
      '[capture]', 'default_policy = "redacted_only"', 'store_stream_chunks = false',
      // No real source is ever read: the path does not exist and collection is off.
      '[source]', 'instance_id = "local"', 'display_name = "Fixture"', `sqlite_path = "${toml(path.join(dir, 'no-source.sqlite'))}"`, 'poll_seconds = 60', 'collect_on_serve = false', '',
    ].join('\n'));

    // The fixture never asks GitHub for releases.
    const env: NodeJS.ProcessEnv = { ...process.env, RUNTRACE_CONFIG: config, RUNTRACE_TEST_FIXTURES: '1', RUNTRACE_NOW: now, RUNTRACE_NO_UPDATE_CHECK: '1' };
    // These would point the service at another database, source, clock or settings file.
    for (const k of ['T3UI_DB', 'T3UI_SOURCE', 'T3UI_CONFIG', 'T3UI_NOW', 'RUNTRACE_DB', 'RUNTRACE_SOURCE', 'RUNTRACE_HOME']) delete env[k];
    const dll = duckdbDir(exe);
    if (dll) {
      const key = Object.keys(env).find((k) => k.toLowerCase() === 'path') ?? 'PATH';
      env[key] = `${dll}${path.delimiter}${env[key] ?? ''}`;
    }

    const started = Date.now();
    const report = execFileSync(exe, ['fixture', '--now', now], { env, cwd: dir, encoding: 'utf8' });
    fs.writeFileSync(path.join(dir, 'fixture-report.json'), report);
    const log = path.join(dir, 'serve.log');
    const out = fs.openSync(log, 'a');
    try {
      child = spawn(exe, ['serve'], { env, cwd: dir, stdio: ['ignore', out, out], windowsHide: true });
    } finally {
      fs.closeSync(out);
    }
    const pid = child.pid;
    if (!pid) {
      await new Promise<void>((_, reject) => child!.once('error', reject));
      throw new Error('runtrace serve did not start');
    }
    fs.writeFileSync(path.join(dir, 'serve.pid'), String(pid));
    await ready(FIXTURE_PORT, pid, child, log);
    // Release builds embed assets and ignore assets_path. A successful UI build
    // after compiling Rust otherwise tests an older dashboard without warning.
    const servedIndex = await (await fetch(`http://127.0.0.1:${FIXTURE_PORT}/`)).text();
    if (servedIndex !== fs.readFileSync(path.join(dist, 'index.html'), 'utf8')) {
      throw new Error('The service embeds a different dashboard than dashboard/dist. Run npm run build first, then cargo build --release, before browser tests.');
    }
    console.log(`Fixture at ${now} built and served in ${((Date.now() - started) / 1000).toFixed(1)} s: http://127.0.0.1:${FIXTURE_PORT} (pid ${pid}, ${dir})`);

    return cleanup;
  } catch (error) {
    await cleanup();
    throw error;
  }
}
