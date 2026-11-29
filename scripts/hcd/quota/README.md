# Quota forecast and warning replay

From the repository root in PowerShell, with Node.js 24 and the workspace Rust toolchain installed:

```powershell
. ./scripts/scratch-env.ps1 -Task hcd-quota
$quota = Join-Path $scratchRoot 'quota-exports'
node scripts/hcd/quota/replay.mjs "$quota\samples.json" "$quota\windows.json" > "$scratchRoot\round-0.json"
```

The runner reads the two frozen exports and prints aggregate JSON, including their SHA-256 hashes. It imports the dashboard TypeScript directly and starts a Cargo example that replays warnings against a fresh in-memory DuckDB store. Its archive and purge-ledger paths are in a temporary directory under the scratch environment. The replay requires no service, credentials, dashboard install, or Windows notification API.

## Window selection

- Group samples by provider, window kind, and reset instant. The export time is the maximum sampled timestamp. Keep groups with at least four samples and a reset strictly before export time.
- The summary export supplies the duration. The window starts at reset minus duration. Sort by start, breaking ties by provider, kind, and reset. The first floor(40% of eligible windows) are available for tuning and the rest are held out. The baseline uses the existing product parameters with no tuning.
- The summary gap data describes capture coverage. The replay uses observed samples and never fills gaps.

## M5 forecast accuracy

- Evaluate from start plus 15 minutes, in 15-minute steps, while the three-hour target is at or before reset. Match the nearest sample in the group to the target within 10 minutes either way, breaking equal-distance ties toward the earlier observation.
- Pass timestamp, usage and reset for readings at or before evaluation time to the dashboard's `quotaPace`. As in the dashboard's existing holdout script, anchor the projection at the last known sample time, use the peak usage seen so far as the starting value, and extend the calculated rate to the target. The product's `leftOf` clamps the prediction to 0–100%. When the product cannot estimate pace (abstains), the target is still scored, as "no change": the latest observed usage in the window (0 before the first reading), which is what the user sees without a projection. Abstaining can therefore never lower the error. The count of abstained points is reported. (Orchestrator change after round 0; the first round-0 figures below left abstentions unscored and are superseded.)
- Take the absolute difference from observed usage in percentage points. Average within each window, then average those window means with equal weight. Also report the median window MAE, pooled mean and median point error, and the same coverage and errors for each provider and window kind.
- Interpolate from 1 at 20 pp to 10 at 2 pp, clamped to 1–10. The result flags whether at least 50 held-out windows contributed a forecast.

## M6 limit warnings

- Replay every sample within each held-out group in timestamp order. Use the sample time as the clock for the real `quota_alerts::dispatch` function, also used by the CLI notifier. Replay with notifications enabled and a successful in-process delivery callback. The native rule claims alerts at 20% and 5% remaining, once per threshold per window. The callback captures the first dispatch time.
- A group reaches its limit at its first observed usage of at least 100%. A success requires the first warning at least five minutes before that observation. The success share divides successes by limit windows. Count one false alarm for each warned window with no such observation.
- The replay span is the time from the earliest held-out window start to the latest held-out reset. Divide by seven days to get replayed weeks. More than one false alarm per week forces a score of 1. Otherwise interpolate from 1 at 50% success to 10 at 95%, clamped to 1–10. The result flags whether at least 10 held-out windows reached their limit.
- Cross-check the observed limit flags with `limit_hits > 0` in the summary. The summary counts refusal events by provider and reset, and the replay measures usage observations by provider, kind, and reset. Report both directions of disagreement and score using the observed usage.

To test a different forecaster, replace `forecast.mjs`. Its inputs are the window metadata, the chronological prefix of available readings, the evaluation time, and the target time. It returns predicted usage or `null` when it abstains.

## Evaluation summary

On held-out quota history, the three-hour forecast had a mean error of roughly 19 percentage points. Sparse readings limited advance warning. The one-hour continuation projection estimated usage level more reliably than when the limit would be reached.
