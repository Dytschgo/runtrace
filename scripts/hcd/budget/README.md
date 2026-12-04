# M9 spend simulation

Run from the repository root in PowerShell. Python needs the `duckdb` package for fixture setup. Each label creates a new directory under `D:/Scratch/Runtrace/hcd-budget`.

```powershell
. scripts/scratch-env.ps1 -Task hcd-budget
$env:CARGO_BUILD_JOBS = '4'
cargo build --locked --bin runtrace
python -B scripts/hcd/budget/simulate.py --label budget-run --port 4470 --seeds 11 29 71
```

Each seed starts a real `runtrace serve` and uses an isolated T3 profile, SQLite projection, DuckDB and archive. It gives the production quota sampler a T3 cache JSON file, waits for the public live quota response, and checks the budget through HTTP. A preflight uses the real stdio MCP command to reserve spend and verifies that an overlapping HTTP request sees the same hold. It also verifies that an old quota reading denies spend and that a previously imported model turn consumes daily headroom. The harness stops its subprocesses and uses only ports 4470–4479.

## Workload and oracle

Each seed draws six ordered steps for each of 100 sessions. True tokens are drawn from a capped Pareto distribution with occasional larger steps. Estimates multiply true cost by triangular noise ranging from 0.76 to 1.13, with mode 0.87. The 100 sessions advance one task step at a time in groups of five concurrent checks. Every eligible session gets an opportunity at one step before any moves to the next. A denial ends that session's ordered prefix. The four waves cover the first step, the second step, the third and fourth steps, and the final two steps. Allowed work charges actual tokens through the report interface and contributes to shared quota usage. The synthetic account publishes after each group, with a 200 ms observation delay and a five-second service polling interval. The harness waits for publication at the end of each wave. Independent background usage starts with a recorded 35,000-token turn and a 59% quota reading, then adds a different random quota charge before each wave, while sessions still see the preceding sample.

The oracle starts with the same limits and knows all true costs and all background charges. It reserves background usage first, divides each remaining shared limit equally across all 100 sessions, rounds down fractional tokens, and gives each session the minimum of its daily share, quota share and session cap. Within that allotment it consumes the longest affordable prefix of the session's task order. Unused shares are available to the real system, and work beyond the prefix is optional for scoring. The oracle uses the synthetic inputs and limits alone.

A session succeeds when it completes its entire required prefix and actual spend never crosses any applicable limit. A shared quota or daily breach fails every session, and a session-cap breach fails the affected session. The score linearly interpolates from 1 at 50% success to 10 at 100%, with a floor of 1. The gate uses the median success across at least three distinct seeds and requires p99 below 100 ms in each seed. Latency covers each HTTP check from request construction to decoded response, including concurrent queueing. The harness records individual decisions, session outcomes, cap totals and latency in `seed-*/results.json`, and aggregate results in `summary.json`.

Seeds fix the workloads, background charges and oracle prefixes. The live sampler and concurrent HTTP requests run on the service clock, so the observed interleaving and latency can vary between runs.
