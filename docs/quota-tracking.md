# Quota tracking

Quota is what the coding agents and T3 Code report about their limits. Nothing is estimated: a figure is a reading, and anything worked out from readings, such as a pace, is labelled as a projection.

## Sources

While serving, a separate serial worker reads these sources independently of imports. It waits at most 60 seconds after each completed pass (`poll_seconds`, a minute by default). Standalone collection also reads them. Code: `crates/core/src/quota_sources.rs`.

| Source | Harnesses | What it gives | Stored as `source` |
|---|---|---|---|
| T3 Code's usage cache, `.t3/caches/<harness>.json` | Every harness T3 can ask: Claude Code, Codex, Grok… | Each window's percentage used and reset, reset credits, or why the harness reports nothing | `t3_usage_cache` |
| Runtrace's own checks (below) | Harnesses T3 does not check: Antigravity, Muse | The same, from the harness's own program | `runtrace_check` |
| Codex session logs, `.codex*/sessions/**/*.jsonl` | Codex and its other homes | A reading with every turn, and the plan | `codex_session_log` |
| `~/.claude.json` `cachedUsageUtilization` | Claude Code | Its latest reading of each window | `claude_usage_cache` |
| Claude Code session logs, `~/.claude/projects/**/*.jsonl` | Claude Code | Every refusal for a reached limit, with the window and reset | `claude_session_log` (events) |
| Muse session logs, `~/.local/share/muse/sessions/**/*.jsonl` | Muse | Every refusal for an exhausted subscription, with its reset | `muse_session_log` (events) |

T3 asks each harness for its limits every few minutes and after turns. Its cache folder sits next to the folder that holds its database, so it is found from `source.sqlite_path`.

- A T3 reading is kept when it changed, and otherwise at least every 15 minutes, so a window's readings show it was watched the whole time.
- Claude Code's account is stored as `claude` and every other harness under its T3 name (`codex`, `grok`, `codex-ollama`…), so older history stays one line.
- Windows are named the same whatever the source: `five_hour`, `seven_day`, `seven_day_<model>`, and `weekly` or `daily` from the window's length. A window T3 gives only as weekly is stored as 10,080 minutes.
- Resets reported a few minutes apart are the same reset.
- Nothing about the account, such as its sign-in, is copied from T3's cache.

## Runtrace's own checks

For a harness T3 does not check, Runtrace asks the harness's own program itself, every 5 minutes, the way T3 does. Code: `crates/core/src/quota_checks.rs`.

| Harness | How it is asked | What comes back |
|---|---|---|
| Antigravity | `agy -p /usage --output-format json` | What is left of each model group's weekly limit (Gemini; Claude and GPT) and its reset |
| Muse | `muse serve`, then `initialize` and `usage/refresh` | The subscription tier and, when Meta sends it, the 5-hour and weekly windows |

- A check runs only when the program is installed and T3 reports no windows for that harness.
- Each check has a minute to answer. A check that fails says why on the Quota page.
- Muse's own update launcher is skipped: the newest `muse-bin-*.exe` beside it is run directly.
- Nothing about the sign-in is read; the programs use their own.
- The answers are saved in the `quota:checks` setting. Set `[quota] checks = false` to turn the checks off.
- A limit nobody has used yet has no running reset (Antigravity shows one a full week out that moves with every check), so it is shown as unused and not stored as a reading.

Harnesses with nothing to show are listed under **No limits to show** with the reason:
- A Codex home whose provider is on this machine (Ollama, LM Studio, or a `base_url` on localhost) runs local models and has no limit.
- Muse is subscribed, but Meta sends no usage numbers yet.
- T3 or Runtrace marks a failed check (`probeFailed`) or an unsupported one.

## Live view

Each quota pass also saves T3's whole answer, with Runtrace's own checks, as one snapshot. `quota/live` returns one row per enabled harness, and per disabled harness that still has limits, with these fields:
- `harness`, `quota_key`, `checked_at` (when it was asked), `checked_by` (`t3` or `runtrace`), `read_at` (when Runtrace read it), `plan`
- `windows`
- `credits` (reset credits and their options)
- `unavailable`
- `reports_limits`

On the Quota page everything is shown as **what is left**, not what was used:
- **One card per harness.** Each window shows the percentage left, a bar of what is left, and when it resets. It shows the newer of the check's figure and the agent's own reading.
- **Little left:** a window with 20% or less left is marked, here and in the navigation on every page.
- **Pace:** from recent readings, when the window would run out, or that it lasts until the reset. It is a projection and labelled as one.
- **Freshness:** a dot pings while live (under 10 minutes), dims for older checks and returns to high contrast after an hour with “not checked since” text. All three states use monochrome tones.
- **No live answer:** a harness T3 does not know keeps its stored readings.

## Windows

`quota/windows` has one row per reset. It gives the highest reading, which is at least what was used, and the last reading before the reset, which is at most what was left. The page shows the second as **Left**, marked `≤`.

A finished window is **complete** when readings no more than 20 minutes apart cover it from its start (reset minus length) to its reset, or to the moment it ended early, as after a reset credit. Anything less is **partial**: more may have been used between readings.

Running windows are partial until they end. Past windows from before a source existed cannot be reconstructed.

Every row in `quota/windows` includes `coverage_reasons` and exact `gaps`; complete windows have empty arrays. Missing readings are distinguished from a running window or an unreported window length. The history chart breaks across gaps longer than 20 minutes and across resets, hatches unobserved spans and exposes the interval details; it no longer extends an old reading six hours forward.

The observer reads only paired sleep/wake timestamps from Windows Power-Troubleshooter resume events, at most hourly and over the previous 31 days. Previously recorded pairs are retained when Windows prunes its event log. An overlapping recorded interval is labelled **observer asleep**, with its times. Silence alone is never called sleep. If events were never captured or are inaccessible, the gap says its cause was not recorded. This identifies the observer's sleep, not the work another device might have done.

## Windows warnings

`[quota] notifications = true` is the default. Set it to `false` to disable native warnings independently of quota checks. A window can display one **“At this pace you will hit the limit at HH:MM”** warning in local time. A recent reading and sustained observed growth must support a crossing within two hours and before reset. Readings over 20 minutes old cannot trigger a warning. `runtrace quota-notify` checks the latest stored readings. `quota/notifications` reports delivery state, display failures and the last check time.

Runtrace stores the claim in DuckDB before calling Windows, keyed by provider, window kind and normalized reset instant. The previous 20% and 5% claims also suppress delivery for their windows after an upgrade. A crash between claiming and displaying can lose a warning. Runtrace reports failed or unconfirmed claims during subsequent eligible checks and does not retry them. Platforms other than Windows report unsupported.

The helper uses Windows Forms `NotifyIcon` and waits for `BalloonTipShown`, then keeps the icon alive briefly. Reference: [Microsoft NotifyIcon documentation](https://learn.microsoft.com/en-us/dotnet/api/system.windows.forms.notifyicon).

`python scripts/verify_quota_notifications.py --exe target/debug/runtrace.exe --native` checks display acknowledgment, config-off and separate-process restart deduplication in a temporary database. Omit `--native` to check config-off without displaying a test notification. The core tests cover stale, expired and invalid readings, a new reset, delivery failure and deduplication after reopening the database.

## Server forecast

Both quota endpoints and their MCP tools expose a `forecast` object on each numeric, active window with sufficient inputs. Each point estimates used percentage at one hour, three hours or reset, with the time and a heuristic low/high range. The object also gives the projected limit time in UTC, the warning support flag, the method, and the number and span of readings. The [dashboard contract](dashboard-contract.md#quota-forecast) defines the fields.

The model combines damped growth over the past hour with a weighted median from comparable completed windows of the same provider, kind and duration. It uses at most 32 completed windows from the previous 28 days. Near a limit, sustained growth can raise the projection and support a warning. Each projection starts at the observed peak, stops at reset, and is capped at 100% used. Capture gaps and abrupt workload changes can reduce accuracy. The [quota replay](../scripts/hcd/quota/README.md) measures forecasts and alert dispatch against frozen exports.

## Replay limits

In the scored frozen export, the three-hour forecast had 18.62 percentage points of window-mean absolute error. Native-warning replay warned at least five minutes before the limit in 8 of 12 limit windows, with no false alarms. A separate, slightly newer export measured 19.09 percentage points, 9 of 13 and one false alarm.

Workload bursts are hard to predict from current readings. Some historical readings are too far apart to observe a crossing with enough warning time, and the tuning split contained only two limit windows. The worker can run every minute today, subject to pass duration. These results describe the exports tested. [Round log](history/hill-climb-delusional-log.md) · [Replay commands](../scripts/hcd/quota/README.md)

Quota sources describe accounts. Machine and run-status filters keep quota visible with the installation-wide label.

`health/ready.quota_sampler.last_successful_refresh_at` means the sampling pass completed. For individual coverage, inspect each provider's `checked_at`, readings and unavailable reason. Capture pause leaves the sampler running. Setting `source.collect_on_serve = false` disables it.
