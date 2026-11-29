import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

// Score the same core forecaster and warning dispatcher the API and CLI use.
export function replayNative(windows, first, targets) {
  const cwd = fileURLToPath(new URL('../../../', import.meta.url));
  const example = 'hcd-quota-warnings';
  const build = spawnSync('cargo', [
    'build', '--locked', '-p', 't3ui-core', '--example', example, '--message-format=json-render-diagnostics',
  ], {
    cwd,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'inherit'],
    maxBuffer: 8 * 1024 * 1024,
  });
  if (build.error) throw build.error;
  if (build.status !== 0) throw new Error('Native quota replay failed to build');
  const executable = build.stdout.trim().split('\n').map((line) => JSON.parse(line))
    .find((message) => message.reason === 'compiler-artifact' && message.target.name === example)?.executable;
  if (!executable) throw new Error('Cargo did not report the quota replay executable');

  const replay = spawnSync(executable, [], {
    cwd,
    input: JSON.stringify({
      windows: windows.map(({ provider, kind, minutes, resetAt, readings }) => ({
        provider, kind, minutes, reset: resetAt, readings,
      })),
      first,
      targets: targets.map((points) => points.map(({ now, target }) => [now, target])),
    }),
    encoding: 'utf8',
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  if (replay.error) throw replay.error;
  if (replay.status !== 0) throw new Error('Native quota replay failed');
  const result = JSON.parse(replay.stdout);
  if (!Array.isArray(result.predictions) || result.predictions.length !== targets.length
    || result.predictions.some((points, index) => !Array.isArray(points)
      || points.length !== targets[index].length
      || points.some((used) => used !== null && !Number.isFinite(used)))
    || !Array.isArray(result.first_warnings) || result.first_warnings.length !== targets.length
    || result.first_warnings.some((at) => at !== null && !Number.isSafeInteger(at))) {
    throw new Error('Unexpected result from native quota replay');
  }
  return result;
}
