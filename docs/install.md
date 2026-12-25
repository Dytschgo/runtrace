# Installation guide

One computer is the **hub**: it has the database and the dashboard. Pick one that is usually on. Every other computer only runs a small background agent. With a single computer, step 1 is all you need.

T3 Code is not required on any of them, and nothing needs administrator rights except installing Tailscale.

## 1. Install the hub

**Windows** (PowerShell)

```powershell
irm https://github.com/Dytschgo/runtrace/releases/latest/download/install.ps1 | iex
```

**macOS or Linux**

```sh
curl -fsSL https://github.com/Dytschgo/runtrace/releases/latest/download/install.sh | sh
```

The dashboard opens at <http://127.0.0.1:4310> and fills in while your history is read. Then let it start at login:

```sh
runtrace autostart on
```

Check: `runtrace status` says it is running. If the command is not found, open a new terminal; on macOS and Linux the program is `~/.local/bin/runtrace`.

## 2. Put your computers on one Tailscale network

The agents reach the hub over HTTPS. [Tailscale](https://tailscale.com) gives your computers a private network and the hub a certificate; the free plan is enough. Do this on the hub and on every other computer, signing in to the **same account**:

- **Windows and macOS** — install it from <https://tailscale.com/download> and sign in from its tray or menu bar icon.
- **Linux** — `curl -fsSL https://tailscale.com/install.sh | sh`, then `sudo tailscale up`, and open the link it prints.

Check, on any of them:

```sh
tailscale status
```

Every computer must be listed, without `offline`. On macOS, if the command is not found, use `/Applications/Tailscale.app/Contents/MacOS/Tailscale status`. To test one connection, run `tailscale ping <computer name>`; it should answer `pong`.

## 3. Give the hub its private address

On the hub:

```sh
tailscale serve --bg --https=12443 http://127.0.0.1:4310
```

On Linux put `sudo` in front, or run `sudo tailscale set --operator=$USER` once. If HTTPS is not enabled for your network yet, the command prints a link to turn it on; do that and run it again.

It prints the hub's address, such as `https://my-hub.example.ts.net:12443`. `tailscale serve status` shows it again, and must say **tailnet only**. The dashboard has no login, so never use `tailscale funnel`, which would put it on the public internet.

## 4. Connect each computer

On the **hub**, open the dashboard at <http://127.0.0.1:4310>, go to **Settings › Connected computers** and choose **Add a computer**. Type a name, copy the command and paste it into a terminal on the other computer. The page says when it has connected. If Tailscale is not ready, the page says what is missing.

This works only in a browser on the hub itself. Or do the same in a terminal there, once per computer:

```sh
runtrace device add mac-mini
```

It finds the address from step 3 by itself; pass `--url https://…` for another one. Add `--allow-mcp` if agents on that computer may query the hub.

It prints one command for macOS and Linux and one for Windows, with a code inside. Paste the right one into a terminal on the **other computer**. For example:

| | Command |
|---|---|
| macOS, Linux | `curl -fsSL https://github.com/Dytschgo/runtrace/releases/latest/download/install-agent.sh \| sh -s -- rtc1-…` |
| Windows (PowerShell) | `& ([scriptblock]::Create((irm https://github.com/Dytschgo/runtrace/releases/latest/download/install-agent.ps1))) rtc1-…` |

When it worked, it says so and lists what it found:

```text
Connected to https://my-hub.example.ts.net:12443 as "mac-mini".
Reading this computer's history for the first time...
Up to date. Last sync: …
  claudeAgent: 5 history files
  codex: 47 history files

It starts by itself when you log in.
```

The code is like a password for that one computer. On a Linux server where nobody logs in, also run `loginctl enable-linger` once.

## 5. Check that everything is connected

| Where | Command | What you should see |
|---|---|---|
| Hub | `runtrace device list` | a recent `last contact` for each computer |
| Hub | Dashboard, **Settings** | the same under *Connected computers*; the machine filter lists each name |
| Other computer | `runtrace-agent status` | `Hub accepts this computer` and `Up to date` |

The agent is not on your `PATH`. The installer prints its full path:

| | Program |
|---|---|
| Windows | `%LOCALAPPDATA%\RuntraceAgent\runtrace-agent.exe` |
| macOS | `~/Library/Application Support/RuntraceAgent/runtrace-agent` |
| Linux | `~/.local/share/runtrace-agent/runtrace-agent` |

### If a computer does not appear

Work from the network up, on that computer:

1. `tailscale status` — is the hub listed and not `offline`? If not, start Tailscale on both and check that they use the same account.
2. `tailscale ping <hub name>` — no `pong` means Tailscale itself has no connection.
3. `curl https://my-hub.example.ts.net:12443/health/live` (`curl.exe` on Windows) — it should print `{"status":"live"}`.
   - Could not connect: run `tailscale serve status` and `runtrace status` on the hub.
   - `invalid_host`: the hub does not know this address. Run `runtrace device add <name> --url` with exactly this address.
4. `runtrace-agent status` — it names the reason. If the code is not accepted, run `runtrace device add <name> --renew` on the hub and paste the new command.

## 6. Let your agents ask Runtrace (optional)

On the hub, `runtrace integrations install --agent claude` previews the registration, and `--apply` writes it.

On a connected computer, allow it from the hub with `runtrace device allow-mcp <name>` (or `--allow-mcp` when adding the computer), then register the agent in your installed coding agents (Claude Code, Codex, Gemini CLI, Antigravity, Grok and Muse) with:

```sh
"<path of the agent program>" mcp install
```

Add `--dry-run` to preview without writing, or `--agent <name>` to write one program's config. If MCP was already allowed when you ran the agent installer (or when you update it), `connect` runs this registration automatically. Restart your coding agents afterwards.

Then ask, for example, "How many tokens did I use per project this week?" More: [MCP](mcp.md).

## Update or remove

| | Hub | Connected computer |
|---|---|---|
| Update | the **Update** button in the dashboard, or `runtrace update` | run the install command again, without a code |
| Remove | [Uninstall](../README.md#uninstall) | `runtrace-agent disconnect`, and `runtrace device remove <name>` on the hub |

Update the hub first.
