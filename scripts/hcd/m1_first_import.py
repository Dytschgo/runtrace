"""M1 first-import speed: full `import --all` of a frozen T3 copy into an empty store, wall time.

Writes only aggregate results (timings, peak working set, the import report's counters). Each run uses a fresh,
empty store under --out. The frozen source is opened by the importer read-only and never modified.

Score: 1 at >= 900 s, 10 at <= 60 s, linear between (docs/hill-climb-delusional.md).
"""
import argparse, ctypes, hashlib, json, os, pathlib, statistics, subprocess, time
from collections import Counter
from ctypes import wintypes

p = argparse.ArgumentParser()
p.add_argument('--exe', required=True)
p.add_argument('--source', required=True)
p.add_argument('--out', required=True, help='scratch directory for stores and results')
p.add_argument('--runs', type=int, default=3)
p.add_argument('--timeout', type=float, default=3600)
p.add_argument('--profile', action='store_true', help='log aggregate importer phases')
p.add_argument('--extra', nargs=argparse.REMAINDER, default=[], help='extra import arguments (last)')
a = p.parse_args()

root = pathlib.Path(__file__).resolve().parents[2]
out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True)
exe_hash = hashlib.sha256(pathlib.Path(a.exe).read_bytes()).hexdigest()


class Memory(ctypes.Structure):
    _fields_ = [('cb', ctypes.c_ulong), ('PageFaultCount', ctypes.c_ulong)] + [
        (n, ctypes.c_size_t) for n in ['PeakWorkingSetSize', 'WorkingSetSize', 'QuotaPeakPagedPoolUsage',
                                       'QuotaPagedPoolUsage', 'QuotaPeakNonPagedPoolUsage', 'QuotaNonPagedPoolUsage',
                                       'PagefileUsage', 'PeakPagefileUsage']]

if os.name == 'nt':
    process_memory = ctypes.windll.psapi.GetProcessMemoryInfo
    process_memory.argtypes = [wintypes.HANDLE, ctypes.POINTER(Memory), wintypes.DWORD]


def score(seconds):
    if seconds is None:
        return 1.0
    return max(1.0, min(10.0, 1 + 9 * (900 - seconds) / (900 - 60)))


results = []
for i in range(a.runs):
    run = out / f'run{i + 1}'
    run.mkdir()
    config = (root / 'config/default.toml').read_text()
    config = config.replace('"./data/t3-usage.duckdb"', json.dumps(str(run / 'usage.duckdb')))
    config = config.replace('"./data/archive"', json.dumps(str(run / 'archive')))
    config = config.replace('sqlite_path = ""', 'sqlite_path = ' + json.dumps(a.source))
    config = config.replace('notifications = true', 'notifications = false').replace('checks = true', 'checks = false')
    (run / 'config.toml').write_text(config)
    env = dict(os.environ, T3UI_CONFIG=str(run / 'config.toml'),
               RUST_LOG='runtrace_import_profile=trace' if a.profile else 'off')
    for k in ('RUNTRACE_DB', 'RUNTRACE_SOURCE', 'T3UI_DB', 'T3UI_SOURCE'):
        env.pop(k, None)
    cmd = [a.exe, '--config', str(run / 'config.toml'), 'import', '--all', *a.extra]
    start = time.perf_counter()
    proc = subprocess.Popen(cmd, cwd=run, env=env, stdout=subprocess.PIPE, stderr=open(run / 'stderr.log', 'w'),
                            text=True)
    peak = 0
    timed_out = False
    while proc.poll() is None:
        if os.name == 'nt':
            m = Memory(); m.cb = ctypes.sizeof(m)
            if process_memory(int(proc._handle), ctypes.byref(m), m.cb):
                peak = max(peak, m.PeakWorkingSetSize)
        if time.perf_counter() - start > a.timeout:
            proc.kill(); timed_out = True
            break
        time.sleep(0.05)
    stdout = proc.communicate()[0]
    elapsed = time.perf_counter() - start
    try:
        report = json.loads(stdout)
    except json.JSONDecodeError:
        report = None
    if not isinstance(report, dict):
        report = None
    ok = (proc.returncode == 0 and not timed_out and report is not None
          and not any(report.get(flag) for flag in ('partial_sync', 'paused', 'deferred')))
    counters = {k: v for k, v in (report or {}).items() if isinstance(v, (int, float, bool))}
    errors = Counter(project.get('error_category', 'unknown')
                     for project in (report or {}).get('project_errors', []))
    r = {'run': i + 1, 'ok': ok, 'returncode': proc.returncode, 'timed_out': timed_out, 'seconds': round(elapsed, 3),
         'peak_working_set_mb': round(peak / 1048576, 1), 'report_counters': counters,
         'project_error_categories': dict(errors),
         'store_bytes': sum(f.stat().st_size for f in run.rglob('*') if f.is_file())}
    results.append(r)
    print(json.dumps(r), flush=True)
    if not ok:
        break

good = [r['seconds'] for r in results if r['ok']]
median = statistics.median(good) if len(good) == len(results) and good else None
summary = {'exe_sha256': exe_hash, 'source': a.source, 'runs': results, 'median_seconds': median,
           'score': round(score(median), 2)}
(out / 'm1-result.json').write_text(json.dumps(summary, indent=2))
print(json.dumps({'median_seconds': median, 'M1': summary['score']}))
raise SystemExit(0 if median is not None else 1)
