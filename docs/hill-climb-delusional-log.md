# Runtrace delusional hill climb — round log

Plan and anchors are in [the hill-climb plan](hill-climb-delusional.md). Each score uses the fixed anchors in that plan. This log records technical changes and aggregate benchmark results.

## Scoreboard

| Round | M1 import | M2 API p99 | M3 MCP p99 | M4 cold kills | M5 forecast | M6 warnings | M7 cost | M8 dashboard | M9 budget | M10 release | Mean |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 baseline (`0c5b132`) | 1.00 | 1.00 | 1.00 | 1.00 | 1.06 | 1.00 | 1.00 | 8.08 | 1.00 | 1.00 | 1.71 |
| 1 (merged branch) | 1.00 | 1.00 | 1.00 | 10.00 | 1.69 | 4.33 | 8.71 | 8.08† | 9.39 | 6.67 | 5.39 |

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
