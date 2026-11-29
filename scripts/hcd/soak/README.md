# Generated-input soak (metric M10, fuzzing hours)

`run.ps1` runs `runtrace-soak` (crates/soak) for three components in parallel, unattended:

| Component | What runs | Failure |
|---|---|---|
| `importer` | Row normalisers (`token_fields`, `lineage`, privacy redactors, `preview_doc`, time parsing) on generated JSON; whole `importer::import` runs of generated, damaged synthetic T3 SQLite sources, sometimes twice, read back through `analytics::query` | panic, hang, a broken normaliser property, an import failure the source's own damage does not explain, a failed read-back |
| `api` | Generated paths and query strings through an in-process axum router built from the service's own `Query<Filter>`, `analytics::api_request`, `analytics::query` and `analytics::api_answer`, over a synthetic `fixture::build` store; plus direct `analytics::query` calls | panic, hang, a 500, a body that is not JSON, an answer to a filter `validate()` refuses |
| `config` | `Config::from_toml` (what `Config::load_from` runs) on generated and damaged TOML; then retention cutoffs, peer names and the sync address of a loaded config, and a write-back round trip | panic, hang, a loaded config that breaks a promise or no longer loads once written back |

Every input runs under `catch_unwind`, with a 10 s per-input watchdog and a process memory ceiling (2048 MiB by
default). A time-limit exit is checked before it counts: the runner calls `runtrace-soak confirm`, which runs the
input again alone, three times, under the same limit. If any run passes the limit again it is a failure (a hang
reproduces). If all three finish, the input was slowed by a busy machine; it is kept under `slow_under_load` with its
isolated times and saved input, and is not counted as a failure. The watchdog also records the phase the input was in. The binary is built with the `soak` profile: optimized, with debug assertions and integer overflow checks
on. Only synthetic data is generated; nothing reads production data or talks to the installed service.

```powershell
pwsh -File scripts/hcd/soak/run.ps1 -Hours 24            # adds to the totals already under -Out
pwsh -File scripts/hcd/soak/run.ps1 -Hours 24 -Fresh     # archives them and starts counting from zero
```

Output (default `D:\Scratch\Runtrace\<task>\soak`): `summary.json` and `summary-<component>.json` (hours, executions,
rate, failures with saved inputs, longest failure-free stretch; refreshed every 5 minutes), `<component>\state.json`,
`<component>\failures\<signature>\input-N.*` (at most 5 per signature, 200 signatures), `crashes.json` (exits the
process could not catch, with the seed and index to regenerate the input), `logs\`, `runner.log`.

Confirming a fix: `runtrace-soak replay --component <c> --out <dir> <saved input or folder>` runs saved inputs once each
(set `SOAK_PROFILE=1` for importer phase timings). After an abort, `runtrace-soak reproduce --component <c> --out <dir>
--seed <s> --start <i> --count <n>` regenerates inputs from the seed and index recorded in `crashes.json`.
