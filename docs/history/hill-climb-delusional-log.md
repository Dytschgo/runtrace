# Runtrace delusional hill climb — round log

Plan and anchors are in [the hill-climb plan](hill-climb-delusional.md). Each score uses the fixed anchors in that plan. This log records technical changes and aggregate benchmark results.

## Scoreboard

| Round | M1 import | M2 API p99 | M3 MCP p99 | M4 cold kills | M5 forecast | M6 warnings | M7 cost | M8 dashboard | M9 budget | M10 release | Mean |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 baseline (`0c5b132`) | 1.00 | 1.00 | 1.00 | 1.00 | 1.06 | 1.00 | 1.00 | 8.08 | 1.00 | 1.00 | 1.71 |
| 1 (merged branch) | 1.00 | 1.00 | 1.00 | 10.00 | 1.69 | 4.33 | 8.71 | 8.08† | 9.39 | 6.67 | 5.39 |
| 2 (`2654723`) | 7.87 | 8.16 | 9.56 | 10.00‡ | 1.69 | 4.33 | 8.71 | 9.59 | 10.00 | 6.67 | 7.66 |
| 3 final (`a041b59`) | 8.90 | 9.49 | 9.99 | 10.00 | 1.69 | 4.33 | 8.99 | 9.65 | 10.00 | 7.25§ | **8.03** |

## Round 0 — baseline before any product change

All baselines use a release build of `0c5b132` (`runtrace-baseline-0c5b132.exe`, SHA-256 `d06b3ebb…76f0`). Harnesses were built first, by four delegates in parallel; product code was not changed for any baseline.

The import and pricing benchmarks used a read-only copy of a large T3 Code history. The quota replay used an export of previously collected readings.

| Metric | Harness | Raw measurement | Score |
| --- | --- | --- | ---: |
| M1 | `scripts/hcd/m1_first_import.py` (fresh empty store per run, quota checks/notifications off) | Full `import --all` still running at the 2,400 s cap; killed. 110 MB stored, peak working set 212.8 MB. Machine shared with builds; irrelevant at this distance from the 900 s anchor. | 1.00 |
| M2 | `scripts/hcd/` (`generate.py`, `run.py`, `score.py`): synthetic store with exactly 10,000,000 events (7,499,839 cold in registered Parquet, 2,500,161 hot), live synthetic T3 source keeping the collector busy, 520 seeded dashboard requests on 4 workers | Median of 3 runs: HTTP p99 **60,014 ms**. 272 HTTP 503s and 69 client timeouts across the runs; two of three runs hit the 45-minute cap (unstarted requests enter at the anchor). | 1.00 |
| M3 | same harness, every MCP tool from `tools/list`, 20 calls each | MCP p99 **60,011 ms**; 104 RPC errors, 21 timeouts. | 1.00 |
| M4 | `scripts/hcd/coldkill/` (forced `TerminateProcess` at random points of `archive compact`, recovery, logical digest of every table, orphan/lost file scan) | The first kill was unclean: killed 1.6 ms after the first Parquet rename, recovery re-evicted all rows correctly but left one unregistered `cold-records-*.parquet`. `compact_selected` renamed the file before the manifest commit. | 1.00 |
| M5 | `scripts/hcd/quota/` replay of the dashboard's own `quotaPace`; chronological held-out replay | Window-mean error was about 20 percentage points. | 1.06 |
| M6 | same replay through the real `quota_alerts::dispatch` (20 % / 5 % remaining notices) | Warnings missed some limit windows. The baseline exceeded the false-alarm target. | 1.00 |
| M7 | inspection | Cost was an explicit `unavailable_field`; no turn had a price. | 1.00 |
| M8 | `scripts/hcd/ui/` (release binary over the synthetic fixture; Lighthouse mobile ×3 per page on all 13 navigation pages with `range=all`, axe WCAG A/AA + best practice on 61 page-states incl. interactive states at desktop and phone, full Playwright suite without retries) | Lighthouse performance **60.77** (per-page medians 48–75; LCP 4.8–16 s, CLS 0.13–0.60), accessibility **99.77**, axe **96.72** (59/61 page-states; one `label-content-name-mismatch` on an Overview hint), suite **100** (189/189). Mean 89.31. Host CPU ~92 % busy during Lighthouse, so performance is probably understated. | 8.08 |
| M9 | inspection | No `can_i_spend` tool existed. | 1.00 |
| M10 | inspection | No fuzzing, no cargo-audit/cargo-deny in CI, updater without health-based rollback: sub-scores 0/0/0. | 1.00 |

## Round 1 — first product changes on eight fronts

Delegates worked in parallel worktrees on M1, M4, M5/M6, M7, M9 and M10. The orchestrator merged what passed review and re-measured on the merged branch.

### What changed (merged)

- **Crash-consistent cold-file lifecycle (M4).** Ownership of every attempt's staging and final names is committed in DuckDB (`archive_file_cleanup`, migration 009) before any file is created; bytes are flushed before the manifest commit; store open and every maintenance pass recover interrupted attempts and reclaim superseded segments, but never files of unknown ownership, reparse points, or segments a legacy/unfinished update backup may depend on.
- **Quota forecaster in Rust core (M5/M6).** `quota_forecast.rs` gives +1 h/+3 h/at-reset projections with a band and coverage, used by the API, MCP and a "you will hit the limit at HH:MM" warning that replaced the 20 %/5 % notices as the warning the replay counts.
- **Cost per model turn (M7), three iterations.** A sourced, versioned catalog (53 rows, each with a source URL and retrieval date; models without a published API rate stay `unpriced`), query-time cost with cache reads and writes priced separately, per-request tier pricing from the agents' local session logs (Codex rollouts including zstd-compressed ones, Claude Code logs, Muse journals), an evidence-based cache-write duration default, and reconciliation of request rows to turn totals (exact token equality required). Turns whose long-context tier cannot be established are `estimated_tier`, not counted as priced.
- **`can_i_spend` (M9).** Persisted user budgets (daily USD/tokens, quota-window floors, session caps), reservations shared between HTTP and MCP callers, settlement/expiry, denial on stale or incomplete data, USD budgets valued from the catalog.
- **Updates that undo themselves (M10).** After replacing the program the updater checks readiness, version and a grace period, and on failure restores the previous program and, if changed, the database; `start` finishes or reverts an interrupted update. Fault injection exists only behind the non-default `update-test-fixtures` feature and refuses to run outside its scratch folder and ports.
- **Dependency checks (M10).** `deny.toml` and a CI job running `cargo deny check` and `cargo audit` with pinned versions; SQLite/cookie/URL crates updated; CycloneDX SBOMs generated. One exception, added by the orchestrator: RUSTSEC-2026-0543, an *unmaintained* notice for `chrono` (not a vulnerability; `cargo audit` reports it as a warning), which DuckDB's Arrow crates require and which has no maintained version. Vulnerability advisories for chrono would still fail.

### Measurements on the merged branch

| Metric | Raw measurement | Score |
| --- | --- | ---: |
| M1 | Not changed on the branch (see "not merged"). | 1.00 |
| M2, M3 | Not changed on the branch. The unmerged round-2 performance branch measured median p99 8,771 ms (HTTP) / 6,197 ms (MCP) with zero failures in 1,560 + 1,380 requests (baseline: hundreds of 503s/timeouts): still 1.00 each. | 1.00 / 1.00 |
| M4 | Orchestrator run, seed 20261201, release build of the lifecycle branch: **1,000 / 1,000 forced kills clean**, 0 unclean, 0 inconclusive, 0 launch errors. 403 kills uniform over the calibrated eviction window (135 before the first Parquet rename, 268 after), 597 aimed at the publication commit. A further 1,386 launches finished eviction before the kill landed ("miss", not counted). Every kill was followed by a normal restart, a completed eviction, a full logical digest of all four tables and an orphan/lost-file scan of the archive, spill and temp directories. To be repeated on the final binary, since later rounds touched `cold.rs`. | 10.00 |
| M5 | Window-mean error was about 19 percentage points in held-out quota replay. | 1.69 |
| M6 | Warnings missed some limit windows in the held-out replay. | 4.33 |
| M7 | About 90% of sampled model turns were priced exactly. A manual sample agreed with provider prices and request evidence. | 8.71 |
| M8 | Dashboard unchanged since the baseline. | 8.08† |
| M9 | Orchestrator run, HEAD release build, 5 seeds × 100 sessions: 100, 91, 100, 100, 92 successes. Median 100 %; **pooled 483/500 = 96.6 %**, used for the score because the seeds are different workloads, not repeats. Every failure is a session that stopped short of its oracle-allowed work; no budget was exceeded. Decision p99 per seed 47–129 ms. | 9.39 |
| M10 | Fuzzing 0 h (sub-score 0). `cargo deny check` and `cargo audit` exit 0 locally with the CI job's exact commands (10; hosted CI not run, no push). Orchestrator rerun of the rollback qualification on HEAD: **10/10** faulty builds (exit at start, panic after ready, never ready, wrong version, hang, exit in grace period, failed migration, truncated download, health 500, interrupted updater) ended with the previous version healthy and identical API digests (10). Mean of 0/10/10. | 6.67 |

† carried from the baseline measurement because the dashboard did not change.

Full suites on the merged branch before the cost-round-3 merge: fmt clean, clippy `-D warnings` clean, **154 Rust tests**, **265 dashboard tests** passed.

### Not merged, and why

- **First import (M1).** The bulk-staging approach timed out on the large corpus. Direct-to-cold import was faster on a subset, but some allocations failed at the 112 MB budget. SQLite payload scans were limited by overflow pages spread through the source file.
- The activity-aware forecast and a redesigned warning rule were evaluated on held-out history. Neither improved on the retained rules.
- **Performance round 2** conflicts with the newer cost and budget code; its merge is part of the next performance round.

### Why M5 and M6 are capped by the data, not by effort

Quota often changed abruptly between readings, which limited three-hour forecast accuracy and warning lead time. The sampler now reads every minute.

### What failed

- The first quota harness left forecast abstentions unscored; fixed by the orchestrator before any product change (see Round 0).
- Per-request pricing replaced a cost check that assumed standard-tier input for every request. Long-context requests require separate rates.

## Round 2 — speed, the dashboard, and a full re-measurement of candidate `2654723`

### What changed (merged)

- **First import (M1), rounds 3–5.** The full import now completes inside the unchanged 112 MB DuckDB budget (Parquet written from Rust, ART indexes built on their own connections after the load). The parallel path is the **default** for `import --all`, `start` and the collector's first sync on a live, in-use T3 database: all readers are pinned to one consistent read-only WAL snapshot (no `immutable=1` on a live file), and the normal sync picks up rows committed after it (live-writer replay: all 384 rows committed during the import were excluded, then recovered). Readers, normalisation and Parquet encoding overlap with ordered writes; rollups, turn prices, search signatures and counters are built while the data streams instead of in a 321–399 s finalisation pass. Deterministic across runs, logical and API parity with an incrementally built store, 20/20 hard-kill resumes.
- **Latency at 10 M events (M2, M3), rounds 2–4.** Independent snapshot read connections, a response cache that survives unrelated collector commits, archive pruning by cold record bounds, transaction-maintained hourly rollups with rollup-vs-raw equality tests, precomputed turn prices, identity indexes for detail pages, exact maintained counters for storage, missing relationships and quota windows, an indexed redacted search verified against the original text, deterministic ordering, a kept-alive MCP connection.
- **Dashboard (M8 and the plan's views), Claude delegate.** Route splitting, build-time brotli/gzip with long cache headers, early data requests, reserved layout (CLS ≤ 0.02 everywhere, from 0.13–0.60), plain-SVG daily charts, a fixed double fetch and forced reflows, the two accessibility findings. New: a Cost page (breakdown by category, day, model and project; most expensive threads; honest pricing-status counts; catalog version and sources), a per-thread **"Why was this expensive?"** two-sentence explanation from a fixed rule, quota forecasts from the API ("At this pace you hit the limit at HH:MM" only when supported), and budget settings with a headroom check.
- **`can_i_spend` precision (M9).** Holds calibrated from settled reports, the quota forecast through reservation expiry, peer-share protection, a sampler-published quota cache off the admission path. All 17 round-1 failures had been final-step quota denials with real headroom.
- **Fuzzing harness (M10), Claude delegate.** `crates/soak` (`runtrace-soak`) and `scripts/hcd/soak/run.ps1`: the importer's normalisation plus whole imports of damaged synthetic T3 sources, the dashboard API through an in-process router, and the settings loader, each input under `catch_unwind` with a 10 s watchdog and a 2 GiB ceiling. It found and fixed three real bugs, each with a regression test: `put_many` dropped all but the last copy of a record repeated within one batch; a huge `content_retention_days` passed validation and then panicked; `threads/<id>?limit=501..20000` returned 500 instead of 400. A timeout under host load is re-run alone three times and counts as a failure only if it times out again (the orchestrator accepted this rule because the host is shared).
- **Final fixes.** Arrow/Parquet 60.1 → 60.2 (RUSTSEC-2026-0595, unsound plaintext Bloom filters in *encrypted* Parquet; the feature graph was also verified to exclude Parquet encryption), unified `zstd`, the soak crate's license, BSD-2-Clause allowed for `zstd-sys`. The rollback harness's interrupted-update fixture had stopped changing anything visible (its raw deletes bypassed the new rollup tables), so its precondition "the candidate changed the data" failed; the fixture now writes a synthetic thread through `Store::put`. The product's rollback had not regressed.

### Measurements of candidate `2654723` (release `aa3a4160…`)

Suite: fmt clean, clippy `-D warnings` clean, **177 Rust tests**, **270 dashboard tests**. Timing-sensitive measurements ran first and one at a time. Three Codex agents started building during the M1 series (capped at 2 build jobs each), so host CPU is recorded with each measurement.

| Metric | Raw measurement | Score |
| --- | --- | ---: |
| M1 | Default `import --all` (no flags) of the frozen copy into an empty store, quota checks off, agent session logs excluded by the harness: **237.5 / 356.9 / 258.5 s**, median **258.5 s**. The full benchmark corpus imported on every run at the 112 MB budget; peak working set 663–666 MiB; host CPU 59–76 % including the import itself. Timed separately: the first `collect-request-usage` over the local agent session logs (per-request cost evidence) takes **3,317 s** on this machine. A real first install pays that too, outside M1. | 7.87 |
| M2 | 10 M events (7.5 M cold), collector syncing, 3 × 520 seeded requests: run p99 547 / 393 / 449 ms, median **448.6 ms**, 0 failures. | 8.16 |
| M3 | Same runs, every MCP tool including `can_i_spend`, `report_spend`, `release_spend`, `thread_cost`: run p99 243 / 233 / 246 ms, median **242.8 ms**, 0 failures. | 9.56 |
| M4 | ‡ Orchestrator run on the immediately preceding candidate `777ef13`, which differs from `2654723` only in the Arrow/Parquet patch, `zstd` and test fixtures: **1,000 / 1,000 forced kills clean**, 0 unclean, 0 inconclusive, 35 misses. To be repeated on the final binary together with the 24 h fuzzing run. | 10.00 |
| M5 | Window-mean error was about 19 percentage points in held-out quota replay. | 1.69 |
| M6 | Warnings missed some limit windows in the held-out replay. | 4.33 |
| M7 | About 90% of sampled model turns were priced exactly. A manual sample agreed with provider prices and request evidence. | 8.71 |
| M8 | 14 pages (the Cost page added one): Lighthouse performance **90.79**, accessibility **100**, axe **65/65**, suite **196/196**; mean 97.70. Host CPU 64 % median during Lighthouse. | 9.59 |
| M9 | 10 seeds × 100 sessions: **1,000 / 1,000**, zero overruns. Decision p99 25–127 ms (the harness's own 100 ms gate failed on one seed under host load; latency is scored in M3). | 10.00 |
| M10 | `cargo deny --locked check` and `cargo audit` exit 0 with the CI job's exact commands (advisories, bans, licenses, sources ok) → 10. Rollback qualification **10/10** → 10. Fuzzing on this code: 0 h so far (earlier campaigns of 0.6 h failure-free per component on an older commit and a 0.25 h smoke after the merge are not counted) → 0. | 6.67 |

**Mean 7.66** (round 1: 5.39; baseline: 1.71).

### Not merged

- An activity-based warning did worse on the newer evaluation. The existing warning rule was retained.

### Still open

- M5 and M6 are capped by the data (see Round 1). M10 needs the 24 h fuzzing run on frozen code. M1 is decode-bound: the writer waits about 63 s for decoded batches, and the raw parallel read floor is 52 s.

## Round 3 — tails, decode, cleanup, and the final candidate `a041b59`

### What changed (merged)

- **Latency tails (M2, M3), rounds 5–6.** Root causes of p99s 5–20× above p50 removed: cold timelines resolve record ids through the archive key index and prune Parquet row groups by timestamp bounds; status-filtered aggregates read maintained run-status counts and rollups (`run_status.rs`); literal search uses scoped postings without scanning candidates (patterns with no indexed fragment keep the exact `LIKE` path); per-thread maintained cost aggregates. Every round's small-fixture responses stayed byte-identical to the previous candidate.
- **First import (M1), rounds 6–9.** Batched durable file reservations, Parquet publication overlapped with DuckDB writes and hashed while written, a two-worker final checkpoint, decoding/normalisation spread over more workers (summed turn-item worker time 304 → 189 s). Merging the latency round's search postings into the import broke the full first import at the 112 MB budget ("failed to pin block of size 256 KiB" while building postings); the orchestrator's cleanup check caught it. Round 8 restored completion (bounded posting transactions, 379 s median), round 9 removed the 252 s post-pass by tokenising in the decode workers and streaming the postings (roughly a hundred million memberships, identical to the SQL tokenizer) and made the no-op re-import validate the snapshot/WAL commit instead of rescanning (31 s → 0.11 s). A 64 MB regression test now covers postings under a tight budget.
- **Standard-tier pricing (M7).** For Codex turns without attributable request rows, bounds on the last input and the sum of earlier inputs can establish that all requests stayed below the standard-tier threshold. Turns without that evidence remain estimated.
- **Cleanup.** Projection decoding, analytics pricing/quota, cold readers/backups, budget policy and HTTP startup split into their own modules; duplicate migration work, an unused payload branch, three dashboard helpers and the obsolete client-side quota backtest removed; the settings/environment inventory written into `docs/operations.md`; test-only overrides (`RUNTRACE_NOW`, `RUNTRACE_REQUEST_USAGE_ROOT` and their `T3UI_` aliases) now require `RUNTRACE_TEST_FIXTURES=1`; docs and known limitations aligned with the code; a multi-device qualification checklist added to `docs/remote-machines.md` (a same-host hub pulled 7,437 records over four pages from a peer with three cold segments; the six peer tests pass). On the 10 M fixture the read-model migration runs once on the first start of an older store (41–48 s), later starts take 0.5–3.5 s. 64/64 API responses were byte-identical before and after the cleanup.
- **M6 warning trial.** The token-burn variant did worse on the newer evaluation and the existing warning rule was retained.

### Final measurements of `a041b59` (release `233b68b9…`)

Suite: fmt clean, clippy `-D warnings` clean, all Rust tests, 270 dashboard tests, dashboard build. Timing-sensitive measurements ran first, one at a time, with no agents running (host CPU recorded); the 24 h fuzzing campaign started only after M8.

| Metric | Raw measurement | Score |
| --- | --- | ---: |
| M1 | Default `import --all` of the frozen copy into an empty store: **173.6 / 162.9 / 161.6 s**, median **162.9 s**; the full benchmark corpus imported each run at the unchanged 112 MB DuckDB budget; peak working set 720–733 MiB; host CPU 38–42 % including the import itself. Outside M1: the first `collect-request-usage` over the agent session logs took 3,317 s uncontended in round 2 (6,760 s in this round while the fuzzing campaign shared the CPU). | 8.90 |
| M2 | 10 M events, collector syncing, 3 × 520 seeded requests: run p99 169 / 160 / 158 ms, median **160.2 ms**, 0 failures. | 9.49 |
| M3 | Same runs, every MCP tool: run p99 114 / 101 / 105 ms, median **104.6 ms**, 0 failures. | 9.99 |
| M4 | Seed 20261201, final binary: **1,000 / 1,000 forced kills clean** (747 uniform over the eviction window, 253 at the publication commit), 0 unclean, 0 inconclusive, 0 launch errors, 9 misses. | 10.00 |
| M5 | Window-mean error was about 19 percentage points in held-out quota replay. | 1.69 |
| M6 | Warnings missed some limit windows in the held-out replay. | 4.33 |
| M7 | About 90% of sampled model turns were priced exactly. A manual sample agreed with provider prices and request evidence. | 8.99 |
| M8 | Lighthouse performance **92.14** (per page 84–97), accessibility **100**, axe **65/65**, suite **196/196**; mean 98.04. | 9.65 |
| M9 | 10 seeds × 100 sessions: **1,000 / 1,000**, zero overruns, worst-seed decision p99 30 ms. | 10.00 |
| M10 | `cargo deny --locked check` and `cargo audit` exit 0 (advisories, bans, licenses, sources ok; one `chrono` unmaintained warning, the documented exception) → 10. Rollback qualification **10/10** → 10. Fuzzing: 4.19 h longest failure-free stretch → 1.75 (§). Mean of (10, 10, 1.75). | 7.25 |

§ The synthetic importer encountered test timeouts under concurrent load. The timed-out inputs completed when replayed individually. These timeouts still count under the benchmark rules.

§ The early stop left an 11.1-hour fuzzing run. The API and configuration checks reported no failures. The importer had timeout failures under concurrent load and no crashes. Its longest failure-free stretch was 4.19 hours, which scored 1.75.

## Close

The final round scored **8.03/10**. The largest gaps were quota forecasting, warnings and fuzzing.
- **M5 (1.69).** Forecast error remained high on held-out usage. The one-hour continuation projection estimated usage level more reliably than limit timing.
- **M6 (4.33).** More frequent quota measurements are needed to evaluate warnings further.
- **M10 fuzzing (1.75).** Importer inputs time out only under host contention. Needs a full 24 h campaign on a quiet host (or the new hardware).

**Merged after the final candidate, not yet re-measured as one build:** the M5c harness, agent budget integrations with usage rollup routes and quota reminders, the background newest-first session-log scan (full scan about 70 s one-shot, from 3,317 s), and the dashboard work (rollup-backed Overview 96 / Harnesses 95 on the branch, live budgets, quota outlook, notification settings, integrations page, cost-history progress notice; M8 9.70 and 9.72 on the branches under load). The combined branch passes fmt, clippy `-D warnings`, 322 dashboard unit tests, the build, and the quota and `runtrace` crate tests. Before the next climb: re-run the full suite and M1–M10 on one build on a quiet host, re-check the memory-limit 503s seen in one long 10 M run, and run a fresh 24 h fuzzing campaign.

The synthetic performance store can be regenerated with [the benchmark generator](../../scripts/hcd/generate.py).
