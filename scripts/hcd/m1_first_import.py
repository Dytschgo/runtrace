"""M1 first-import speed: full `import --all` of a frozen T3 copy into an empty store, wall time.

Writes only aggregate results (timings, peak working set, the import report's counters). Each run uses a fresh,
empty store under --out. The frozen source is opened by the importer read-only and never modified.

Score: 1 at >= 900 s, 10 at <= 60 s, linear between (docs/history/hill-climb-delusional.md).
"""
import argparse, ctypes, hashlib, json, os, pathlib, statistics, subprocess, tempfile, time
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


def cpu_times():
    if os.name != "nt":
        return None
    idle, kernel, user = [wintypes.FILETIME() for _ in range(3)]
    values = (idle, kernel, user)
    if not ctypes.windll.kernel32.GetSystemTimes(*(ctypes.byref(v) for v in values)):
        return None
    idle, kernel, user = [v.dwHighDateTime << 32 | v.dwLowDateTime for v in values]
    return idle, kernel + user


def score(seconds):
    if seconds is None:
        return 1.0
    return max(1.0, min(10.0, 1 + 9 * (900 - seconds) / (900 - 60)))


def cache_probe(path):
    """Time a small sample spread through the file without reading SQLite rows."""
    stride = 1024 * 1024
    size = pathlib.Path(path).stat().st_size
    count = min(32, size // stride)
    total = 0
    start = time.perf_counter()
    with open(path, "rb", buffering=0) as source:
        for i in range(count):
            source.seek(((size - stride) * i // max(1, count - 1)) & ~4095)
            total += len(source.read(stride))
    elapsed = time.perf_counter() - start
    return {"bytes": total, "seconds": round(elapsed, 4),
            "mib_per_second": round(total / 1048576 / elapsed, 1)}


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
    profile = run / 'empty-profile'
    profile.mkdir()
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(('RUNTRACE_', 'T3UI_'))}
    env.update(HOME=str(profile), USERPROFILE=str(profile),
               RUNTRACE_TEST_FIXTURES='1',
               RUNTRACE_REQUEST_USAGE_ROOT=str(profile),
               RUST_LOG='runtrace_import_profile=trace' if a.profile else 'off')
    cmd = [a.exe, '--config', str(run / 'config.toml'), 'import', '--all', *a.extra]
    cache = cache_probe(a.source)
    start = time.perf_counter()
    with tempfile.TemporaryFile(mode='w+t', encoding='utf-8', dir=run) as output, \
            (run / 'stderr.log').open('w') as errors:
        with subprocess.Popen(cmd, cwd=run, env=env, stdout=output, stderr=errors) as proc:
            peak = 0
            cpu = []
            previous_cpu = cpu_times()
            last_sample = time.perf_counter()
            timed_out = False
            while proc.poll() is None:
                if os.name == 'nt':
                    m = Memory(); m.cb = ctypes.sizeof(m)
                    if process_memory(int(proc._handle), ctypes.byref(m), m.cb):
                        peak = max(peak, m.PeakWorkingSetSize)
                sample_time = time.perf_counter()
                if sample_time - last_sample >= 1:
                    current_cpu = cpu_times()
                    if current_cpu and previous_cpu:
                        idle = current_cpu[0] - previous_cpu[0]
                        total = current_cpu[1] - previous_cpu[1]
                        if total > 0:
                            cpu.append(round(100 * (1 - idle / total), 1))
                    last_sample, previous_cpu = sample_time, current_cpu
                if time.perf_counter() - start > a.timeout:
                    proc.kill(); timed_out = True
                    break
                time.sleep(0.05)
        output.seek(0)
        stdout = output.read()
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
         'source_cache_probe': cache,
         'project_error_categories': dict(errors),
         'store_bytes': sum(f.stat().st_size for f in run.rglob('*') if f.is_file())}
    if cpu:
        r["host_cpu_percent"] = {
            "mean": round(statistics.mean(cpu), 1), "peak": max(cpu), "samples": cpu,
        }
    results.append(r)
    print(json.dumps({k: v for k, v in r.items() if k != "host_cpu_percent"}
                     | {"host_cpu_mean_percent": r.get("host_cpu_percent", {}).get("mean")}), flush=True)
    if not ok:
        break

good = [r['seconds'] for r in results if r['ok']]
median = statistics.median(good) if len(good) == len(results) and good else None
summary = {'exe_sha256': exe_hash, 'source': a.source, 'runs': results, 'median_seconds': median,
           'score': round(score(median), 2)}
(out / 'm1-result.json').write_text(json.dumps(summary, indent=2))
print(json.dumps({'median_seconds': median, 'M1': summary['score']}))
raise SystemExit(0 if median is not None else 1)
