# Runtrace agent

The hub runs the whole of Runtrace. Every other computer runs `runtrace-agent`, which reads the local history of the coding agent CLIs and of T3 Code, read-only, and sends it to the hub over HTTPS. It has no listening port, dashboard, analytics database or keychain access.

## Connect a computer

1. Give the hub an HTTPS address, for example `tailscale serve --bg --https=12443 http://127.0.0.1:4310`. Everyone who can reach that address can open the dashboard, so keep it on a private network. A different proxy must forward `/sync/v1/` with the original Host header.
2. On the hub, run `runtrace device add <name> --url https://<address>`. The name becomes the machine in the dashboard: 1 to 32 lowercase letters, digits or dashes. With Tailscale the address is found by itself, and it is remembered. Nothing here restarts Runtrace. The dashboard does the same under **Settings › Connected computers**, but only when it is opened on the hub itself: it has no login, so other computers can look and not change.
3. Run the printed command on the other computer. It downloads the agent, checks its published checksum, asks the hub whether the code is accepted, installs, starts and reports what it found.

The code contains the credential for that one machine name, and lets its holder send history under it. It ends up in the shell's history; to replace it, run `runtrace device add <name> --renew` and connect again with the new code.

With a program you built yourself (`cargo build --release --locked -p runtrace-agent`), run `runtrace-agent connect <code>`.

| | Files | Starts with |
|---|---|---|
| Windows | `%LOCALAPPDATA%\RuntraceAgent` | the `RuntraceAgent` value of the user's Run key |
| macOS | `~/Library/Application Support/RuntraceAgent` | the LaunchAgent `ch.runtrace.agent` |
| Linux | `~/.local/share/runtrace-agent` | the systemd user service `runtrace-agent.service` |

It runs while its user is logged in. On a Linux server without a login session, run `loginctl enable-linger` once. On Windows, double-clicking the program with an `agent.toml` beside it also installs it.

## Everyday use

```sh
runtrace-agent status       # the hub, the last sync, MCP status and what was found, or why it is retrying
runtrace-agent connect      # without a code: install this version over the older one
runtrace-agent mcp install  # register Runtrace MCP in installed coding agents (--agent <name>, --dry-run)
runtrace-agent disconnect   # stop it, remove the agent with all its files, and take its MCP entry out of your coding agents
```

On the hub: `runtrace device list`, `runtrace device remove <name>` (what was sent stays), `runtrace device allow-mcp <name>`.

To update, run the install command again without the code. The settings stay.

## Settings

`agent.toml` in the folder above. Run `runtrace-agent connect` after a change.

| Setting | Meaning |
|---|---|
| `policy` | `redacted_only` (default) removes recognised secrets before anything is sent and sends text of the last 90 days. `metadata_only` sends no conversation text. Titles, project names and usage are sent under both. |
| `exclude_projects` | Project IDs that are never sent |
| `native` | `false` sends only T3 Code's history |
| `sqlite_path` | Another T3 Code database. Without it, the usual place is used if it exists |

After changing `policy`, `exclude_projects` or `sqlite_path`, also delete `agent.cache.sqlite` there first: everything is then sent again under the new settings. The hub keeps one copy of each record, so nothing is counted twice.

## Query the hub from a connected computer

Allow MCP on the hub with `runtrace device add <name> --allow-mcp` or `runtrace device allow-mcp <name>` (it stays off by default).

- If MCP is already allowed when you run the agent installer or `runtrace-agent connect`, the agent automatically registers itself as the `runtrace` MCP server in any supported coding agents found on that computer (Claude Code, Codex, Gemini CLI, Antigravity, Grok and Muse), keeping existing settings intact and skipping programs that are not installed.
- If you allow MCP later, or install another coding agent afterwards, run `"<path from status>" mcp install` (pass `--dry-run` to preview or `--agent <name>` to target one program). Repeating it is harmless.

Restart your coding agents after registering. `runtrace-agent mcp` offers the same tools as [`runtrace mcp serve`](mcp.md) on the hub, for all machines, including spend reservations. Startup and tool discovery (`initialize`, `tools/list`, resources and prompts) are answered locally without waiting on the network, and tool calls reuse a pooled HTTPS connection to the hub. If MCP is not allowed, the hub is offline, or the hub needs updating, tool calls return a prompt message explaining what to run next.

## How it works

- T3 Code's sessions are read from its database, and the CLIs' own copies of them are skipped, so each session counts once. Usage that the hub already imported from this machine's session logs is not sent again.
- It looks for changed files every minute, or up to every five minutes where a pass over a long history takes longer. A turn that is still running is sent when it ends, or after 30 minutes without a change.
- At most 1,000 records are queued at a time. The queue and the note of what was sent are saved together, and cleared only when the hub confirms the exact bytes. After a failure it retries after 5 seconds, then up to every 5 minutes.
- If T3's database disappears after its history was sent, syncing stops with an error instead of counting T3's sessions a second time from the CLIs' files.
- `runtrace-agent --once <agent.toml>` makes one pass, and `--repair` sends everything again after a hub was restored. Stop the background agent first.

## Limits

- Deleting history on a computer does not delete it on the hub, and purges made elsewhere are not transferred. The hub's own purges are respected.
- Quota readings, per-request billing evidence and encrypted content are not sent. Costs of agent machines are estimated from turn totals.
- Local redaction cannot promise to find every secret.
- An older hub accepts only T3 Code's history. Update the hub first.
