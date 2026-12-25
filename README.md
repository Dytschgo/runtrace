# Runtrace

**See where your coding agents' work goes.** Runtrace reads the history your coding agent CLIs already keep on your computers (Claude Code, Codex, Antigravity, Cursor, Grok, Muse, Gemini CLI, Qwen Code, OpenCode and more) and turns it into one dashboard: tokens over time by model, provider and project, every turn and tool call, sub-agent trees, and how much quota each agent has left before it resets. Your history stays on your own computers.

[T3 Code](https://github.com/pingdotgg/t3code) is not required. If you use it, Runtrace reads its history too and counts each session once.

![Runtrace overview: tokens per day by model over the last 30 days](docs/screenshots/overview.png)

<sub>Screenshots are from a real installation with about 40 projects and 6,000 threads. Project names and thread titles are replaced with neutral labels.</sub>

## Install in one line

Runtrace finds the agent CLIs you use by itself; there is nothing to configure. To see several computers in one dashboard, install Runtrace on one of them (the hub), then [connect the others](#connect-your-other-computers).

**Windows** (PowerShell):

```powershell
irm https://github.com/Dytschgo/runtrace/releases/latest/download/install.ps1 | iex
```

**macOS and Linux**:

```sh
curl -fsSL https://github.com/Dytschgo/runtrace/releases/latest/download/install.sh | sh
```

That's it. The installer:

1. downloads the program for your system and checks it against the release's published checksums (nothing installs if they differ),
2. starts Runtrace in the background,
3. opens the dashboard at **http://127.0.0.1:4310**.

The first start reads your whole history. With a large history this takes a few minutes and keeps the CPU busy; the dashboard fills in project by project while it works. After that, Runtrace picks up new activity every minute.

To start Runtrace automatically when you log in, run `runtrace autostart on`.

<details>
<summary>Install by hand instead</summary>

Download the file for your system from the [latest release](https://github.com/Dytschgo/runtrace/releases/latest), check it against `SHA256SUMS`, put it somewhere on your `PATH` as `runtrace` (`runtrace.exe` on Windows), and run `runtrace start --open`.

| System | File |
|---|---|
| Windows (x64) | `runtrace-x86_64-pc-windows-msvc.exe` |
| macOS (Apple silicon) | `runtrace-aarch64-apple-darwin` |
| macOS (Intel) | `runtrace-x86_64-apple-darwin` |
| Linux (x64, glibc 2.35+, e.g. Ubuntu 22.04 or newer) | `runtrace-x86_64-unknown-linux-gnu` |

</details>

## Which agents it reads

| Agent | Turns, prompts and tools | Tokens |
|---|---|---|
| Claude Code, Codex, Antigravity, Grok, Muse, Pi, Gemini CLI, Qwen Code, OpenCode | yes | yes, where the CLI recorded them |
| Cursor | agent runs, not chats typed in the editor | where recorded |
| GitHub Copilot CLI, Crush | yes | no: their history has no usable token counts |
| Amp | no: its history is kept on Amp's servers | no |
| Anything run through T3 Code | yes | yes |

Runtrace only reads these files and never opens the CLIs' credential files. Set `native = false` under `[source]` in the settings to read T3 Code's history only. [What is not captured](docs/known-limitations.md#integration-and-telemetry)

## What you get

| | |
|---|---|
| ![Models: share of tokens and a ledger per model](docs/screenshots/models.png) | ![Projects: tokens, threads, prompts and tool calls per project](docs/screenshots/projects.png) |
| **Models**: which models did the work, how much of their input was cached, and how long a turn takes. | **Projects**: where the tokens went, with a daily trend per project. |
| ![Agent Trees: threads that delegated work to sub-agents](docs/screenshots/agent-trees.png) | ![Quota and Resets: remaining quota per agent and when it resets](docs/screenshots/quota.png) |
| **Agent Trees**: which threads handed work to sub-agents, how wide and deep, and what each tree cost. | **Quota and Resets**: what is left of each agent's 5-hour and weekly quota, when it resets and whether you'll run out first. |

![Activity: weekly rhythm heatmap and prompts per day](docs/screenshots/activity.png)

There are also pages for harnesses, threads, tool calls, storage and data quality. The Cost page shows list-price estimates and pricing coverage. Thread detail shows which observed turns contributed to a thread's cost. Settings includes spend budgets and a headroom check.

**Runtrace never shows a guess as a fact.** A value that wasn't recorded is drawn hatched instead of as zero. A total that is missing some turns is marked as a lower bound (≥). See [what the numbers mean](docs/metrics.md).

## Everyday use

```sh
runtrace open            # open the dashboard (starts Runtrace if needed)
runtrace status          # running or not, version, and where settings, data and logs are
runtrace stop            # stop the background service
runtrace start           # start it again; add --open to open the dashboard too
runtrace autostart on    # start when you log in (off to undo)
runtrace --help          # every command
```

## Updating

Runtrace looks for a new release about once a day. When one exists, an **Update** button appears in the dashboard's top bar. Nothing installs until you click it. Then Runtrace:

1. downloads the new version and checks it against the release checksums,
2. stops the service and **backs up your database** (in the `backups` folder next to it),
3. replaces the program, starts the new version and updates the database for it,
4. reloads the page.

If the backup fails, the old version keeps running and nothing changes.

From a terminal: `runtrace update --check` tells you whether there is a newer version, and `runtrace update` installs it. Running the install command again also updates. To turn the daily check off, set `check = false` under `[update]` in the settings file.

An update keeps the previous executable alongside the installed one and backs up the database before starting the replacement. The replacement has 60 seconds to report ready with the expected version. The same process must stay ready for another 30 seconds. You can set `health_startup_seconds` and `health_grace_seconds` under `[update]` to change these times. If verification fails, Runtrace restores the previous executable. It uses the backup if the database, its write-ahead log, or a registered cold segment changed. It then restarts the previous version and checks readiness. The latest result is in `runtrace status --json` under `update.last`.

After an interrupted update, `runtrace start` recovers the installation before starting the service. On Windows, the installed `start.ps1` can use the saved executable if the swap was interrupted. With an older launcher script, run `bin/runtrace.previous.exe start --config config/default.toml` from the install folder to recover.

### Nightly builds

To try new work before it is released, install the [nightly build](https://github.com/Dytschgo/runtrace/releases/tag/nightly). It is rebuilt every night the code changes, and its page lists the install commands. A nightly install moves to the next stable release through the normal Update button.

## Where things live

| | Windows | macOS | Linux |
|---|---|---|---|
| Settings, data, logs, backups | `%LOCALAPPDATA%\Runtrace` | `~/Library/Application Support/Runtrace` | `~/.local/share/runtrace` |
| Program | `%LOCALAPPDATA%\Runtrace\bin` | `~/.local/bin` | `~/.local/bin` |

`runtrace status` prints the exact paths. Settings are in `config.toml` there, with comments; restart Runtrace after you change it.

## Privacy

- Runtrace opens T3's database **read-only** and never changes it. It never reads T3's credentials. The agent CLIs' own files are also only read, never changed.
- The dashboard binds to a loopback address. Peer sharing uses a separate listener. Other computers reach it only through an HTTPS proxy you set up, such as Tailscale's.
- Conversation text is stored **with secrets removed** (`redacted_only`, the default). Set `default_policy = "metadata_only"` to keep no text at all, or `full_encrypted` to keep it encrypted with a key in your system's keychain. You can set a different policy per project with `runtrace project privacy <id> <policy>` while Runtrace is stopped.
- Runtrace checks GitHub for releases when update checks are enabled. If you configure peers, the hub also connects to those peers to pull the history they share.
- Pause collection with `runtrace capture pause`. To delete what was stored, stop Runtrace and run `runtrace purge thread <id>`, `runtrace purge project <id>` or `runtrace purge before <date>`.

Details: [security](docs/security.md), [threat model](docs/threat-model.md).

## Troubleshooting

| Problem | What to do |
|---|---|
| The dashboard doesn't open | Run `runtrace status`. It says whether Runtrace is running and where its log is. |
| `status` says the port is in use | Another program is on port 4310. Set `port` under `[server]` in `config.toml`, then `runtrace start`. |
| The dashboard is empty | One of the [agents it reads](#which-agents-it-reads) must have been used on this computer by the same user. Check the log that `runtrace status` names for a source error. |
| A connected computer does not appear | Run `runtrace-agent status` there. It says whether the hub accepts it and why the last sync failed. |
| The first import is slow | A large source backfill can take several minutes. The first separate scan of local agent logs for per-request pricing can take longer. Cost coverage improves as that scan completes. |
| The first start after an upgrade takes longer | Existing stores may need a one-time rebuild of the dashboard's derived tables. See [operations](docs/operations.md#startup-and-import). |
| Something else | Run `runtrace stop`, then `runtrace doctor` for a health report. Open an [issue](https://github.com/Dytschgo/runtrace/issues) with it and the log from `runtrace status`. |

## Connect your other computers

The other computers run a small background agent instead of the whole of Runtrace. It has no window, database or open port; it sends new history to the hub over HTTPS, and catches up by itself after being offline.

1. **On the hub, once:** give it an HTTPS address that your other computers can reach. With [Tailscale](https://tailscale.com) on each of them:

   ```sh
   tailscale serve --bg --https=12443 http://127.0.0.1:4310
   ```

2. **On the hub, for each computer:** open **Settings › Connected computers** in the dashboard and choose **Add a computer**, or run `runtrace device add mac-mini`. It gives you one command for macOS and Linux and one for Windows.
3. **On the other computer:** paste that command. It installs the agent, starts it now and at every login, and says what it found.

`runtrace device list` on the hub shows when each computer last spoke to it. On a connected computer, `runtrace-agent status` shows its side and `runtrace-agent disconnect` removes it. **[Step by step for Windows, macOS and Linux, with Tailscale](docs/install.md)** · [Agent details](docs/agent.md) · [Two full installations instead](docs/remote-machines.md)

## Ask your agents about it (MCP)

Runtrace includes a stdio MCP server with 23 analytics tools, eight analysis prompts and three tools to reserve, report or release spend. Spend tools require the running local service.

```json
{ "mcpServers": { "runtrace": { "command": "runtrace", "args": ["mcp", "serve"] } } }
```

Connected computers can ask the hub too: allow the computer on the hub (`runtrace device allow-mcp <name>`, or `--allow-mcp` when adding it), then run `runtrace-agent mcp install` (or re-run the agent installer) on that computer to register `runtrace-agent mcp` in your installed coding agents. Full conversation content is never available through MCP. See [MCP details](docs/mcp.md).

## Uninstall

```sh
runtrace autostart off
runtrace stop
```

Then delete the program and the folder `runtrace status` names. Your agents' own history is not affected. On a connected computer, run `runtrace-agent disconnect`.

## Build from source

You need Rust (stable) and Node.js 24.

```sh
cd dashboard && npm ci && npm run build && cd ..   # the program embeds the built dashboard
cargo build --release                              # target/release/runtrace and runtrace-agent
```

Tests: `cargo test --workspace`, and in `dashboard/`: `npm test` (unit) and `npx playwright test` (browser, against a synthetic database with a pinned clock). See [development](docs/development.md) and [architecture](docs/architecture.md).

### Publishing a release

Bump `version` in `Cargo.toml`, commit, then tag and push: `git tag v0.5.2 && git push origin v0.5.2`. The release workflow builds every platform, runs each build once, writes `SHA256SUMS`, and publishes the release that installers and `runtrace update` read. The same workflow replaces the `nightly` pre-release every night the default branch has new commits; run it by hand from Actions > Release > Run workflow.

## More

[Documentation index](docs/README.md) · [Metrics](docs/metrics.md) · [Data model](docs/data-model.md) · [Quota tracking](docs/quota-tracking.md) · [Operations](docs/operations.md) · [Known limitations](docs/known-limitations.md) · [Roadmap](docs/roadmap.md)

## License

MIT
