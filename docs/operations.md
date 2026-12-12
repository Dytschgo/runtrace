# Operations

A release install keeps the program, settings, data and logs in the per-user folder that `runtrace status` names (see the README). A source-built install made with `scripts/install.ps1` keeps them side by side in one folder, with `start.ps1`, `stop.ps1` and `runtrace.cmd` wrappers that pass its settings file.

```sh
runtrace start          # update the database in the foreground, then start the service and wait until it answers
runtrace status         # add --json for one object: state running, stopped or port_in_use, with version and collector
runtrace capture pause
runtrace capture resume
runtrace stop
runtrace update         # back up the database, install the latest release, start again
```

## Startup and import

`runtrace start` opens and upgrades the database before launching the background service. During the first service startup after an upgrade, the service can build the read model, rollups, redacted search and turn costs before it reports ready. Runtrace publishes the layout and price catalog version when that build commits. The next start reuses the derived tables while performing its ordinary startup and quota-window refresh. For a large store, `runtrace migrate` applies both steps offline before the launcher's 60-second readiness wait. `runtrace stop` verifies the configured database identity before stopping a process.

`runtrace migrate --memory-limit-mb 8192` gives the offline rebuild a temporary 8,192 MB DuckDB budget. Without the flag, migration uses the configured storage budget. The flag leaves the TOML file intact. A first offline import defaults to at most 112 MB. An incremental offline import into a populated store uses the configured storage budget for WAL recovery and existing indexes. `import --memory-limit-mb` overrides either default.

The default first import pins parallel readers to a read-only WAL snapshot even when T3 is writing. Later collection catches up with changes after the snapshot. The offline `import --all --immutable-source-readers N` override is for a frozen, fully checkpointed SQLite copy with no WAL or concurrent writer. It uses 1–16 immutable readers instead of the live WAL snapshot. Use the default for an active T3 database. The first agent session-log scan for per-request costs is separate. A recorded scan of a large history took about 55 minutes. [Performance and compression](performance-and-compression.md)

## Collection and updates

The service checks GitHub about 20 seconds after starting and then daily when update checks are enabled. The update process downloads and verifies the platform executable, stops the service, and takes an independent backup of the database, any WAL and registered cold segments. It installs the new executable, then checks readiness and version through the configured grace period. If verification fails, it restores the previous executable and uses the backup if the data changed. `runtrace status --json` reports the outcome under `update.last`.

`serve` collects through a dedicated DuckDB connection while readers use a separate connection. Collection backs off on source errors and catches up from retained projections. A verified unchanged source snapshot skips the projection scan and refreshes the instance checkpoint. Transactions are bounded by project, entity count, and payload size. Final checkpoints advance after successful scope completion. Existing history may be visible in stages during the first backfill; capture quality remains partial.

On Windows, scheduled thread collection normally waits for 60 seconds of keyboard and mouse inactivity in Runtrace's session, CPU usage of 35% or less, and 15% of RAM available with a minimum of 2 GiB. It checks at startup and on each collector round. During a pass it checks input activity and available RAM again between projects and before cold storage maintenance. The dashboard shows when a sync is deferred and the last successful sync time. A project or maintenance operation already in progress can finish.

The defaults apply to existing settings files. To tune them, add the following section and restart Runtrace. Set `idle_seconds = 0` to allow collection during light work, or `enabled = false` to bypass the resource checks. The standalone `import` and `collect` commands run on demand.

```toml
[source.background]
enabled = true
idle_seconds = 60
max_cpu_percent = 35
# Optional fixed RAM floor in MiB.
# min_available_memory_mb = 2048
```

Pause uses a small cross-process file next to the database. It does not wait for a database writer lock. The importer checks it between entities and rolls back the current uncommitted batch. Legacy database pause settings migrate to that file on startup. Resume does not change provider execution.

Stop the service before standalone import, purge, retention and archive commands. MCP can query the running service through HTTP. `runtrace autostart on` registers startup on login and `runtrace autostart off` removes it.

## Dashboard idle memory

After five minutes without dashboard, API or proxied MCP activity, Runtrace closes its pooled analytics readers and drops cached query results. For a file-backed store it checkpoints with the configured storage budget and closes the native database while holding its writer lease, releasing allocations outside DuckDB's buffer budget as well. Idle quota and request-cost jobs open the database with up to 256 MB and one DuckDB worker. Idle peer writes use the configured storage budget with one worker so their commits can checkpoint. Collection uses the configured storage budget and four workers, with the quota sampler allowed to use a separate connection to the same instance. The first catch-up uses larger batches even while the dashboard is idle. A running request keeps the service active until its work finishes.

On Windows, collection checks host CPU and available physical RAM before opening the database. A memory deferral retries within a minute. After two minutes of pressure, the default RAM threshold can fall to the configured database budget plus 512 MB, with a 2 GiB minimum. Once admitted, collection checks for 512 MB of remaining headroom between projects. An explicitly configured RAM threshold remains in effect. Readiness reports whether a collector round or quota refresh is waiting or running, when it started, and any failure. The service logs long runs and timeouts.

The service interrupts database work when it reaches the job time limit. The first source catch-up gets up to one hour, and later idle source scans get up to three minutes. Archive maintenance has its own five-minute limit and reports its outcome separately from the source sync. Quota sampling gets 75 seconds, and an idle request-cost scan gets 20 seconds. Committed batches and sampling offsets survive a retry.

While idle, the collector waits `source.idle_poll_seconds` between rounds, 15 minutes by default. It uses one DuckDB worker, smaller write batches and short pauses between projects and batches. On Windows the idle collector thread also runs below normal priority. Waking queues a catch-up poll and restores the normal `source.poll_seconds` schedule. The wake poll keeps the CPU and RAM admission checks and can run while there is keyboard or mouse input. Quota sampling continues at its usual cadence.

`GET /health/ready` reports `memory_mode` (`active` or `idle`), `last_use_at` (UTC, or `null` before the first request), `duckdb_memory_limit_mb`, and the current collector interval in `poll_seconds`. The reported limit is `null` when the database is closed between jobs. Runtrace checks whether DuckDB accepts a 32 MB budget when entering idle. If DuckDB refuses, `duckdb_idle_limit_error` gives the reason. An in-memory store keeps an open connection and aims for a 32 MB limit between jobs. The service log records the cause of a failed collector round. Health probes do not reset the quiet period. A dashboard left open can keep the service active through its regular API refreshes. Set `server.idle_release_minutes = 0` to keep the active budget.

### Database wake recovery

A parked database is healthy. Probes leave it parked. If a foreground request cannot reopen it, `GET /health/ready` returns HTTP 503 with `ready: false` and the UTC timestamp `database_wake_failed_at`. Liveness remains independent. The browser homepage offers Retry and API requests return `database_unavailable`. Check storage availability and service logs. A normal dashboard request retries opening the database. Readiness returns to HTTP 200 after the read succeeds. A probe alone cannot establish recovery. Use the matching CLI for degraded status detection. The JSON status report separates process state from readiness. A missing database file prevents identity verification, so the CLI reports the occupied port without claiming ownership until the file returns.

## Settings and environment

`--config` selects the settings file explicitly. Otherwise Runtrace checks `RUNTRACE_CONFIG`, then `config/default.toml` in the current directory, then `config.toml` in the per-user Runtrace directory. Restart after editing the file. The [checkout example](../config/default.toml) lists the supported keys.

| Table | Keys and purpose |
| --- | --- |
| `server` | `host` and `port` for the loopback API and dashboard. `allowed_hosts` adds exact authorities for a trusted proxy without changing the bind address. `idle_release_minutes` defaults to 5. Set it to 0 to disable idle release. |
| `dashboard` | `assets_path` is the filesystem fallback for a build without embedded assets. `timezone` remains accepted for compatibility. The browser stores the display time zone. |
| `storage` | `duckdb_path`, `archive_path`, `hot_retention_days`, `content_retention_days`, `zstd_level`, `memory_limit_mb` and optional `purge_ledger_path`. The ledger defaults beside the TOML database path before any environment override. `memory_limit_mb` is a DuckDB engine budget. It defaults to 512 if omitted and is set to 2,048 in generated installation and checkout settings. |
| `capture` | `default_policy` accepts `redacted_only`, `metadata_only`, `full_encrypted` and `disabled`. `store_stream_chunks` remains accepted for old settings files and has no effect on projection capture. |
| `source` | `instance_id`, `display_name`, `sqlite_path`, `poll_seconds`, `idle_poll_seconds`, `collect_on_serve` and optional `justrunit_sqlite_path`. The idle collector interval defaults to 900 seconds and accepts values from 5 seconds. An empty `sqlite_path` resolves to the current user's T3 database. |
| `source.background` | `enabled`, `idle_seconds`, `max_cpu_percent` and optional `min_available_memory_mb` control Windows scheduled collection. |
| `quota` | `checks` enables external harness checks. `notifications` enables native Windows limit warnings. Optional `early_notice_used_pct` sets the reminder threshold. `muted_providers` lists providers to silence. |
| `update` | `check`, `repo`, `api_base`, `health_startup_seconds` and `health_grace_seconds`. |
| `budget` | `estimate_margin_pct`, `forecast_safety_pct`, `max_quota_age_seconds`, `max_spend_age_seconds`, `reservation_seconds` and optional `limits`. Each limit has `period`, `resource`, `limit` and, where applicable, `provider` and `window`. A policy saved through the dashboard takes precedence. [Budget contract](dashboard-contract.md#spend-budgets) |
| `sync` | `share`, `listen`, `token` and optional `peers`. Each peer has a `name`, `url` and `token`. Use the `runtrace sync` commands to manage them. [Remote machines](remote-machines.md) |

Older files may contain `mcp.enabled`, `mcp.redacted_content_only`, `quota.normal_interval_seconds`, `quota.near_reset_interval_seconds`, `quota.near_reset_window_minutes` or `quota.waste_threshold_percentage`. The current loader ignores these entries.

| Environment variable | Purpose |
| --- | --- |
| `RUNTRACE_HOME` | Override the per-user Runtrace directory. |
| `RUNTRACE_CONFIG` | Override the settings file. |
| `RUNTRACE_DB`, `RUNTRACE_SOURCE` | Override the analytics database and T3 SQLite paths. Use a complete settings file when moving the archive or purge ledger as well. |
| `RUNTRACE_NO_UPDATE_CHECK` | Any nonempty value disables scheduled update checks. |
| `RUST_LOG` | Set the Rust log filter, for example `runtrace=info`. |
| `RUNTRACE_TEST_FIXTURES`, `RUNTRACE_NOW`, `RUNTRACE_REQUEST_USAGE_ROOT` | Fixture processes set `RUNTRACE_TEST_FIXTURES=1` to enable either override. `RUNTRACE_NOW` takes an RFC 3339 instant. `RUNTRACE_REQUEST_USAGE_ROOT` redirects agent-log discovery for request pricing to a fixture directory. |
| `RUNTRACE_SUPERVISOR_INTENT`, `RUNTRACE_SUPERVISOR_TRIAL` | Internal handoff from the launcher to its supervisor. |
| `RUNTRACE_NOTIFY_TITLE`, `RUNTRACE_NOTIFY_BODY` | Internal variables passed to the Windows notification helper. |
| `RUNTRACE_TEST_UPDATE_VERSION` | Compile-time version override for builds with the non-default `update-test-fixtures` feature. Faults are selected by an executable trailer and require the updater's dedicated scratch path and ports. |
| `RUNTRACE_TEST_BACKUP_WAL_PATH`, `RUNTRACE_TEST_ARCHIVE_CRASH_STAGE`, `RUNTRACE_TEST_ARCHIVE_CRASH_ROOT` | Compiled test subprocess inputs for backup and archive crash tests. |

The `T3UI_` prefix remains a fallback for the `HOME`, `CONFIG`, `DB`, `SOURCE`, `NO_UPDATE_CHECK`, `NOW` and `REQUEST_USAGE_ROOT` suffixes. Standard system environment and directory discovery also apply. Agent-log discovery uses the user's home and reads `USERPROFILE` or `HOME` for quota files. External quota checks search `PATH`. Peer sharing uses `COMPUTERNAME` or `HOSTNAME` as a suggested name. On Unix, the platform directory resolver uses the home directory and `XDG_DATA_HOME` where applicable. Cargo supplies `CARGO_PKG_VERSION`, `TARGET`, `CARGO_CFG_TARGET_OS`, `CARGO_CFG_TARGET_ENV` and `CARGO_MANIFEST_DIR` during build and `CARGO_BIN_EXE_runtrace` for CLI integration tests. The build script sets `RUNTRACE_TARGET` from `TARGET`. `PROPTEST_CASES` and `SOAK_PROFILE` apply only to the property test and soak runner respectively.

## Quota notifications

Windows warnings show the expected local time at the limit and a band for
faster and slower usage. Click the balloon to open the dashboard. While the
notification icon is visible, its context menu offers **Open dashboard** and
**Snooze 30 min**. To snooze directly, run `runtrace quota-notify --snooze claude`.
Snooze suppresses new claims for that provider for 30 minutes. A notice the
service already claimed for that window stays claimed after snooze or restart.

Set `early_notice_used_pct` under `[quota]` to a value from 1 to 99 to get a
reminder when a fresh reading reaches that percentage used. The reminder is
off by default. Each window can get one early reminder and one forecast warning.
If both are due at the same check, the forecast warning takes precedence.
Set `muted_providers = ["claude", "codex"]` to silence both notice types for
those providers. Provider identifiers come from `/api/v1/quota/current` and
match case-insensitively. Set `notifications = false` to disable native notices.
The dashboard's Settings › Quota notifications edits the same three options
and snoozes a provider. Options saved there are stored in the database and win
over these config values until **Use config.toml again** removes them.

## Backup, restore and purge

`archive run` now creates a complete normalized Zstandard Parquet snapshot: records, events, checkpoints, privacy settings, tombstones and source revision cache. It verifies every column bidirectionally against hot tables, records SHA-256 checksums, writes a manifest and atomically publishes the directory. Old event-only archive manifests remain verifiable. No hot rows are deleted, and native DuckDB remains the query store.

`archive verify` checks manifests, file checksums and counts. Restore with `archive restore --path <snapshot-directory>` into an empty database selected through T3UI_DB. Encryption keys are not included; encrypted content still needs the original OS keychain entry. Keep the current data/purges.jsonl ledger with any restore: it is applied to older snapshots so locally purged conversations do not reappear. Backups moved to another installation need that current ledger too. Set storage.purge_ledger_path to its explicit location; T3UI_DB overrides keep the original installation ledger by default. Old archive bytes are not physically rewritten by logical purge; remove obsolete external backups/exports for complete physical removal.

For an ordinary file backup, stop the service and copy data/, config/ and the current purge ledger. Do not copy a live DuckDB file independently of its active writer. For source T3 backups use SQLite's backup API; never copy only a live SQLite main file while its WAL is active.

`runtrace retention run` clears expired text from native prompt, answer, tool and agent records. Scheduled retention also refreshes the derived read model. Query-time retention masks expired text in logical reads, including reads from older cold segments. Metadata remains. Backup snapshots stay as written. Export returns a bounded redacted page.

## Upgrade and removal

A release install updates with `runtrace update` or from the dashboard. A source-built install updates by running scripts/install.ps1 again: it builds the dashboard and the release program, stops the running service, swaps the program, keeps settings and data, and starts it again. Current source schemas are inspected and source SQLite is always read-only.

### Windows upgrade from 0.2.4 to 0.3.0

Use a reviewed 0.3.0 executable containing the legacy index migration. Run PowerShell with the staged executable as `$candidate`. This procedure is for `D:\Code\Runtrace`, including its database WAL, archive and purge ledger. Use a disk with room for the full stopped backup and any DuckDB spill files. Keep the dashboard closed for the idle check.

```powershell
$ErrorActionPreference = 'Stop'
$root = 'D:\Code\Runtrace'
$exe = 'D:\Code\Runtrace\bin\runtrace.exe'
$config = 'D:\Code\Runtrace\config\default.toml'
$candidate = 'D:\path\to\reviewed\runtrace.exe'
$backup = Join-Path "$root\backups" ('pre-0.3.0-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))

function Copy-VerifiedTree($from, $to) {
    robocopy $from $to /E /XJ /R:1 /W:1
    if ($LASTEXITCODE -ge 8) { throw "Backup copy failed for $from" }
    $source = @(Get-ChildItem -LiteralPath $from -File -Recurse -Force)
    $dest = @(Get-ChildItem -LiteralPath $to -File -Recurse -Force)
    if ($source.Count -ne $dest.Count) { throw "File count differs for $from" }
    foreach ($file in $source) {
        $copy = Join-Path $to ([IO.Path]::GetRelativePath($from, $file.FullName))
        if ((Get-FileHash -LiteralPath $file.FullName).Hash -ne (Get-FileHash -LiteralPath $copy).Hash) {
            throw "Checksum differs for $($file.Name)"
        }
    }
}

Get-Item -LiteralPath $candidate | Out-Null
& $exe stop --config $config
if ($LASTEXITCODE) { throw 'Runtrace did not stop' }
if ((& $exe status --json --config $config | ConvertFrom-Json).state -ne 'stopped') {
    throw 'The Runtrace port is still in use'
}
New-Item -ItemType Directory -Path $backup | Out-Null
foreach ($name in 'data', 'config', 'bin') {
    Copy-VerifiedTree "$root\$name" "$backup\$name"
}
Write-Host "Verified rollback backup at $backup"

Copy-Item -LiteralPath $candidate -Destination $exe -Force
$settings = Get-Content -LiteralPath $config -Raw
$settings = $settings -replace '(?m)^memory_limit_mb\s*=.*$', 'memory_limit_mb = 2048'
Set-Content -LiteralPath $config -Value $settings -Encoding utf8 -NoNewline
& $exe migrate --config $config --memory-limit-mb 8192
if ($LASTEXITCODE) { throw 'Migration failed. Use the rollback below.' }
& $exe start --config $config
if ($LASTEXITCODE) { throw 'Startup failed. Use the rollback below.' }
& $exe status --json --config $config
Invoke-RestMethod 'http://127.0.0.1:4310/health/ready' |
    Select-Object version, ready, collector, memory_mode, duckdb_memory_limit_mb
```

Confirm the collector reaches `synced` and the dashboard loads. If Windows background admission returns `deferred`, let the machine settle and check readiness again. Rollback restores the backed-up database and keeps the latest purge ledger. Use the same PowerShell session or set `$root`, `$exe`, `$config`, `$backup`, and `Copy-VerifiedTree` as above. Move the failed installation aside before restoring so an upgraded WAL cannot be paired with the old database.

```powershell
& $exe stop --config $config
if ($LASTEXITCODE) { throw 'Runtrace did not stop' }
if ((& $exe status --json --config $config | ConvertFrom-Json).state -ne 'stopped') {
    throw 'The Runtrace port is still in use'
}
foreach ($name in 'data', 'config', 'bin') {
    Get-Item -LiteralPath "$backup\$name" | Out-Null
}
$failed = Join-Path "$root\backups" ('failed-0.3.0-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Path $failed | Out-Null
foreach ($name in 'data', 'config', 'bin') {
    Move-Item -LiteralPath "$root\$name" -Destination "$failed\$name"
    Copy-VerifiedTree "$backup\$name" "$root\$name"
}
if (Test-Path -LiteralPath "$failed\data\purges.jsonl") {
    Copy-Item -LiteralPath "$failed\data\purges.jsonl" -Destination "$root\data\purges.jsonl" -Force
}
& $exe start --config $config
if ($LASTEXITCODE) { throw "Rollback files were restored but startup failed. See $failed and $backup" }
& $exe status --json --config $config
```

Uninstall by stopping the runtime, removing D:/Code/Runtrace and any external backups/exports, then removing the optional OS credential entry t3-usage-intelligence/content-key-v1 if encrypted capture was enabled. Remove the source checkout separately if desired. Original T3 history is unaffected.

The source checkout data directory is a Windows junction to the installed D: data directory. This keeps legacy relative archive paths working without leaving an analytics database on C:. The earlier prototype is preserved under backups/source-checkout-data. Remove the junction itself separately if removing the source checkout; its target is the live installed data directory.

The explicit maintenance configuration at D:/Code/Runtrace/config/maintenance.toml uses a 4,096 MB DuckDB budget for full snapshot verification; the normal service retains 512 MB. Run expensive maintenance offline. Live queries use the normal configuration again after start.ps1.

Older snapshot restores rebuild missing search data.

Full snapshots stream native row order with insertion-order preservation and verify every column in bounded ranges before publication. Unexpected ordering/schema/value differences fail closed. Replay of the current purge ledger precedes cache hydration. The completed-dataset snapshot and restore are qualified using the existing offline 4 GB maintenance budget; normal serving stays at 512 MB. See history/hill-climb-20261106.md for measured durations.
