# Runtrace: the delusional hill climb

The normal hill climb asks what the next honest point is. This one starts at the summit and works backwards. Every target is deliberately unreasonable. Every gate is still measurable, and the usual rule still holds: a score moves only on evidence that was actually produced, never on intent.

Starting point: Round 30 at **8.40/10** ([hill-climb-20261119.md](hill-climb-20261119.md)) and v0.3.0 stable. Multi-machine work is **out of scope for this climb**; it comes later.

## The summit

> Every token every agent spends on this computer is visible within a second, kept forever in very little space, priced and explained in plain words, and checked by the agents themselves before they spend it. Installing it takes one line, and nobody ever has to think about it again.

## Scoreboard: ten measured metrics

Each metric is scored 1–10 from a measurement, by linear interpolation between the anchors (clamped). The climb ends when the **mean is at least 9.5**, every metric has been re-measured in the final round, and the evidence is recorded in a round log under `docs/`.

| # | Metric | How it is measured | 1 = | 10 = |
| ---: | --- | --- | --- | --- |
| M1 | First import speed | Full first import of a frozen copy of the real T3 history into an empty store, wall time | ≥ 900 s | ≤ 60 s |
| M2 | Dashboard latency at scale | p99 of the dashboard's API routes on a synthetic 10 M-event store while collection runs | ≥ 2000 ms | ≤ 50 ms |
| M3 | Agent query latency at scale | p99 of all MCP tools on the same store and load | ≥ 3000 ms | ≤ 100 ms |
| M4 | Crash safety of cold storage | Forced kills at random points during eviction/publication; a run with any orphaned or lost file scores 1 | 0 clean kills | 1,000 clean kills |
| M5 | Quota forecast accuracy | Mean absolute error of the 3-hour pace forecast over ≥ 50 held-out real windows | ≥ 20 pp | ≤ 2 pp |
| M6 | Limit warnings | Share of replayed windows where a warning fires before the limit, with ≤ 1 false alarm per replayed week (otherwise score 1) | ≤ 50 % | ≥ 95 % |
| M7 | Cost coverage and accuracy | Share of model turns with a priced cost, times share of a 50-turn hand-checked sample that is correct to the cent | ≤ 20 % | 100 % |
| M8 | Dashboard quality | Mean of four sub-scores: Lighthouse performance and accessibility (mobile), zero axe violations on all pages, browser suite pass rate | ≤ 50 mean | 100 mean |
| M9 | Budget enforcement | The `can_i_spend` MCP tool in 100 simulated agent sessions with random spend; share of sessions that stay within budget while finishing allowed work | ≤ 50 % | 100 % |
| M10 | Release confidence | Mean of: hours of fuzzing (importer, API filters, config) without crash (10 = 24 h), cargo-audit and cargo-deny clean in CI (0 or 10), automatic rollback of a deliberately broken update (n/10 installs) | 1 | 10 |

The baseline round measures every metric before any change. A metric that cannot be measured yet scores 1 until its harness exists.

## The climbs

Ordered by leverage. Each climb has a gate that ends it. A climb that misses its gate records the measurement and the reason, and the score holds.

### Climb 1: instant everything (M1–M4)

- **1a. First import in a minute.** The set-based bulk writer (`Store::put_many`) took a 70k-record sync from 618 s to 50 s. Apply the same approach to the T3 importer. *Gate:* M1 ≥ 9.
- **1b. Ten million events.** A synthetic 10 M-event store and a scaled-up 500-request mixed workload with zero 503s. *Gate:* M2 and M3 ≥ 9.
- **1c. Cold files finished.** Immutable-file lifecycle and cleanup after a killed process. *Gate:* M4 = 10.
- Memory tuning stays **stopped by the user's instruction**. Speed work must not regress the existing memory figures, but tuning memory itself is out of scope until the user lifts the stop.

### Climb 2: the quota oracle (M5, M6)

- **2a. Live limits everywhere.** Authenticated read-only snapshots for every provider that exposes them, with explicit "no data" for those that don't.
- **2b. Forecasts you can bet on.** Today two holdout checks show errors of 4 and 15.9 pp. *Gate:* M5 ≥ 9.
- **2c. A warning before you need it.** "At this pace you hit the limit at 16:40." *Gate:* M6 ≥ 9.

### Climb 3: money and meaning (M7, M8)

- **3a. Real cost.** Resolved model plus a versioned price table gives a cost per turn, with cache reads and writes priced separately, shown in the dashboard. *Gate:* M7 ≥ 9.
- **3b. "Why was this expensive?"** For any thread: which turns, tools and retries drove the cost, in two sentences, on the dashboard.
- **3c. Search that keeps up.** The local redacted full-text index from the roadmap, under 100 ms at 10 M events, exact after purge or restore.
- **3d. A dashboard that feels instant.** *Gate:* M8 ≥ 9.

### Climb 4: agents that govern themselves (M9)

- **4a. A budget tool.** An MCP tool `can_i_spend(estimate)` answers from live quota and a user-set budget. *Gate:* M9 ≥ 9.
- **4b. OpenAPI and a stable contract.** Full OpenAPI, cancellation and timeouts, every route contract-tested.

### Climb 5: ship like a serious product (M10)

- **5a. Upgrades that undo themselves.** The updater keeps the previous binary and rolls back automatically when health fails after an upgrade.
- **5b. Prove it.** Fuzzing, property tests of `put_many` against `put` on random input, cargo-audit and cargo-deny in CI, an SBOM.
- **5c. Install anywhere.** winget, Scoop and Homebrew manifests with signed binaries. Publishing them needs the user's approval.
- The real sign-in, reboot and sleep/resume cycle stays **deferred by the user**.

## Rules

- No score moves without a measurement whose raw output is kept under `docs/` or `D:\Scratch\Runtrace\<task>`.
- Production data at `D:\Code\Runtrace\data` is never the test subject. Use copies and the scratch environment from AGENTS.md.
- Memory tuning and the real sign-in/reboot cycle stay paused until the user lifts them. Multi-machine work waits for a later climb.
- Commits stay local on a work branch. No push, tag, release or package-manager publication without the user.
- Being delusional applies to the targets, never to the reporting.
