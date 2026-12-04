# M4 cold storage crash safety

Run from the repository root on Windows with Python 3.12 and the Rust release toolchain.

```powershell
. ./scripts/scratch-env.ps1 -Task hcd-coldkill
cargo build --locked --release -p runtrace
cargo build --locked --release -p t3ui-core --example hcd_coldkill_snapshot
python -B scripts/hcd/coldkill/coldkill.py --exe "$env:CARGO_TARGET_DIR/release/runtrace.exe" --snapshot "$env:CARGO_TARGET_DIR/release/examples/hcd_coldkill_snapshot.exe" --run round-0 --seed 20261129 --kills 1000
python -B scripts/hcd/coldkill/coldkill.py --run round-0 --score-only
```

For a fresh measurement, choose an unused run name. Repeat the run command with the same name, seed and binary contents to resume at the next recorded launch. Use `--minutes 30` for a timed session. An atomic result file records each launch before the harness advances its seeded sequence. A run stops at the first unclean kill, at the configured clean-kill target, or on an inconclusive result. A launch that finishes before the scheduled kill is recorded separately and does not count toward the kill target. The runner caps launches at three times the requested target to surface a stale timing calibration.

## Fixture and eviction

The snapshot example fills a synthetic database at a fixed clock instant. It creates records and events through Runtrace's bulk ingest writer and inserts synthetic quota rows. A seed compaction at 60 days produces registered cold segments. Each trial starts from a byte copy of the stopped seed database and references those same immutable segments. Its archive path is new and its hot cutoff is 30 days, so it has eligible hot rows in all four tables, existing cold rows and recent hot rows. The clock and content retention keep ordinary content expiry from changing the expected digest.

The timed process is the ordinary release `runtrace --config <trial-config> archive compact`. It opens the scratch store and calls `cold::compact`, the same eviction/publication operation called by scheduled collector maintenance. No HTTP listener or collector runs. A terminated trial restarts the same command with the same config, allowing the normal store open to recover the WAL and rerun eviction.

## Sampling forced kills

Three uninterrupted compactions calibrate the median interval from first archive file creation to successful CLI output. One calibration also verifies that a full compaction preserves every row and leaves a consistent archive. The runner watches each child's archive at roughly 0.5 ms intervals and measures against that child's first observed archive file, excluding CLI startup and store opening from the sampling window.

Three out of every four launches sample a uniform delay in the calibrated eviction window. Every fourth launch, starting with launch zero, targets the first publication commit by sampling after the first observed rename through the calibrated first subsequent WAL growth. Filesystem observations approximate commit timing. They can straddle a commit or miss the WAL change entirely. When no calibration resolves this interval, the commit-target arm uses one polling interval after the rename. Raw results record the actual observed markers, selected delay, archive filenames, WAL size and process exit. The harness invokes Windows `TerminateProcess` through its own Python subprocess handle and waits for exit before reopening the store.

## Verification and scoring

- **Lost** means a committed manifest references a missing or checksum-mismatched file, or a row is missing, duplicated or changed in the logical view. The example uses Runtrace's `cold::read_snapshot` to read every column of `records`, `events`, `quota_samples` and `quota_events`. It hashes each table's ordered, length-prefixed JSON rows and records row counts and duplicate key counts. The harness compares that data against the mixed hot/cold seed and hashes every registered file against the manifest.
- **Orphaned** means a file remains unregistered after normal recovery and a completed compaction. The harness walks the seed archive, trial archive, DuckDB spill directory and trial process temp directory. Partial files count.
- **Clean** means the normal recovery command completes, no eligible hot rows remain, no file is lost or orphaned, and every logical table matches its expected fingerprint. When the harness cannot establish the result, it records an inconclusive kill and leaves the evidence in place.
- **M4** is 1 when any kill is unclean. Otherwise it is `1 + 9 * clean_kills / 1000`, capped at 10. The scorer leaves the score unset when an inconclusive result prevents classifying the run and no measured failure has already decided the score.

Artifacts live in `D:\Scratch\Runtrace\<task>\runs\<run>`, using the task selected by `scripts/scratch-env.ps1`. See `calibration.json`, `result-*.json` and `summary.json` for the baseline, kill points and score. The harness retains the seed, calibration cases and failed cases with process logs, archive files and recovered database. It removes clean trial stores after saving their results. An interruption can leave a partially recorded case on disk. Resume creates a fresh trial directory and never reuses that case.
