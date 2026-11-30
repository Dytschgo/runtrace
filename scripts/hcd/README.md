# 10 million event latency benchmark

`generate.py` builds the fixture, `run.py` exercises the release executable while it collects new records, and `score.py` reports M2 and M3. The commands use Python 3.12 and the `duckdb` 2.0.0 Python package. Run them from the repository root in Windows PowerShell, with scratch space available on D:.

## Build the release and fixture

Build the checkout's `HEAD` in a scratch copy so that Node dependencies, dashboard assets and Rust outputs stay on D:.

```powershell
. ./scripts/scratch-env.ps1 -Task hcd-perf
$benchBuild = Join-Path $scratchRoot ('build-' + (git rev-parse --short HEAD))
$benchArchive = "$benchBuild.tar"
New-Item -ItemType Directory -Path $benchBuild | Out-Null
git archive --format=tar --output=$benchArchive HEAD
tar -xf $benchArchive -C $benchBuild
Push-Location (Join-Path $benchBuild 'dashboard')
try {
    npm ci
    if ($LASTEXITCODE) { throw 'npm ci failed' }
    npm run build
    if ($LASTEXITCODE) { throw 'Dashboard build failed' }
} finally { Pop-Location }
Push-Location $benchBuild
try {
    cargo build --release --locked
    if ($LASTEXITCODE) { throw 'Release build failed' }
} finally { Pop-Location }

python -B scripts/hcd/generate.py populate
python -B scripts/hcd/generate.py compact
```

The fixture directory is `D:\Scratch\Runtrace\hcd-perf\store10m`. `populate` creates it once and refuses to overwrite it. The default seed is `20261129`. Pass `--as-of <UTC timestamp>` and `--seed <seed>` to reproduce the same synthetic values and ages. `fixture.json` records both, the duration of each stage, every native table count, the logical record kinds and the hot and cold row counts. Workload time filters are relative to the fixture date. The service uses its wall clock for collection and retention, so regenerating with a recent fixture date keeps future measurements comparable as old rows cross retention thresholds.

The fixture contains 160 projects and 100,000 threads with four runs each. Each run has a provider turn, a prompt, an answer and four tool calls. Every thread also has an agent record. Several entity types have synthetic historical revisions. These yield exactly 10,000,000 observations in `events`, including cold rows. Quota samples and limit-hit events are separate. Text and identities are synthetic. The SQL follows the product schema and its searchable and preview columns. Historical payload hashes denote synthetic revisions. The final fixture also has source revision cache entries and collection checkpoints.

About 75% of observations are older than the service's 30-day hot window. `populate` bulk-writes that history with the product's Parquet compression and 2,048-row groups, sizes segments to approximate its bounded batches, and registers checksums, generations and cold keys. This avoids running the copy, comparison, deletion and restore verification loop on more than a thousand batches during fixture generation. `compact` runs `runtrace archive compact` on the remaining old cohort of 500 threads and the old quota rows, then checks that the logical counts stayed constant and that the final event split is as expected. The product reads all registered segments during the benchmark. The 90-day content retention policy applies to cold documents.

## Measure and score

Run the trials sequentially on the same release build. A new label makes a fresh database and Parquet copy. A smaller `--threads` on both generator stages and `run.py`, or fewer `--phases` on the runner, is useful for a smoke check.

```powershell
. ./scripts/scratch-env.ps1 -Task hcd-perf
python -B scripts/hcd/run.py --label round0-1 --port 4410
python -B scripts/hcd/run.py --label round0-2 --port 4410
python -B scripts/hcd/run.py --label round0-3 --port 4410
python -B scripts/hcd/score.py round0-1 round0-2 round0-3 --output round0-summary |
    Tee-Object -FilePath (Join-Path $scratchRoot 'runs/round0-summary.md')
```

Each default run sends 520 HTTP GETs across the dashboard's 26 `/api/v1` read routes with four HTTP workers. It samples the default seven-day range, historical and all-time ranges, scopes, preview and full-redacted content, detail lookups and list offsets. The dashboard update status GET is included. Health endpoints serve as evidence, and the update installation POST is outside the read workload.

Use `--usage-aggregates --phases 3` for a quick mixed trial that also samples
`usage/harnesses`, `usage/threads` and `usage/series`. The aggregate scopes
cycle through seven-day, all-time and filtered historical reads. Compare
per-operation latency and body size in `raw.json`.

An additional worker calls each tool discovered through JSON-RPC `tools/list` 20 times. HTTP and MCP run together in 20 phases. The product's standard MCP connection uses the same config and proxies to the isolated service while the service owns the database. The runner records opaque JSON-RPC errors as MCP failures because the proxy does not expose the underlying HTTP status. New tools receive arguments from their advertised schemas until a tool-specific workload is added.

The source writer appends a thread, completed run and two messages every two seconds. The service polls every five seconds with its background idle check disabled so collection can run under load. The experiment disables update checks, external quota checks and quota notifications, points agent homes at scratch, and seeds an empty power-history cache for the run. Readiness samples record successful collector cycles and changed-row counts while load is active. The runner terminates its own service and MCP processes at the end.

Under `runs/<label>/`, `raw.json` contains one row per scheduled request and the collector evidence. `requests.jsonl` retains completed phases as the run progresses. Server and MCP logs are in the same directory. `elapsed_ms` measures response completion including HTTP or stdio transfer, and `bytes` measures the response body or JSON-RPC line. Any failed or unfinished sample uses at least 2,000 ms for M2 or 3,000 ms for M3. The client deadline is 60 seconds and the trial is bounded at 45 minutes from service launch. Unstarted samples after a startup failure, server exit or run deadline have no observed latency. Their scored latency is the failure anchor.

The scorer uses nearest-rank p50, p95 and p99. It computes the median of the overall p99s of the individual runs and interpolates between 50 and 2,000 ms for M2 and between 100 and 3,000 ms for M3. Per-operation tables in Markdown pool the samples across runs. The summary JSON also includes separate per-operation distributions for each run. Review the collector and failure fields before treating the result as a complete baseline.

## Compare responses

Put the two release binaries and a compacted small fixture in the same
`hcd-perf*` scratch directory. The comparison uses a fixed clock and disables
collection. It records both status codes, the SHA-256 of each response body,
and the top-level JSON fields that differ.

```powershell
. ./scripts/scratch-env.ps1 -Task hcd-perf2
python -B scripts/hcd/compare.py --label compare --port 4412 --threads 214 --before "$scratchRoot/merged-baseline.exe" --after "$scratchRoot/cargo-target/release/runtrace.exe"
```
