# Runtrace budget checks in agent CLIs

Start the local Runtrace service, add the stdio registration, then copy the
[budget instructions](agent-instructions.md) into your project rules. Restart
the agent and verify that its MCP tools include `can_i_spend`, `report_spend`
and `release_spend`. Instructions and hooks describe separate levels of control.
Instructions ask the agent to check expensive steps. The optional hook gates a
submitted prompt before the agent runs it.

## MCP registration

Merge the server entry into your user or project configuration. Use an absolute
path to the Runtrace executable when the agent cannot find it on its PATH.
If Runtrace uses a custom configuration, make the argument list
`["--config", "/absolute/path/to/runtrace.toml", "mcp", "serve"]`.

| Agent | Snippet and user settings | Reference |
| --- | --- | --- |
| Claude Code | [JSON](claude.mcp.json) in `~/.claude.json`. A project can use `.mcp.json` at its root. Put instructions in `CLAUDE.md`. | [Claude Code MCP](https://code.claude.com/docs/en/mcp) |
| Codex CLI | [TOML](codex.mcp.toml) in `$CODEX_HOME/config.toml` or `~/.codex/config.toml`. Put instructions in `AGENTS.md`. | [Codex MCP](https://developers.openai.com/codex/mcp/) |
| Gemini CLI | [JSON](google.mcp.json) in `~/.gemini/settings.json`. Put instructions in `GEMINI.md`. | [Gemini CLI MCP](https://geminicli.com/docs/tools/mcp-server/) |
| Antigravity CLI | [JSON](google.mcp.json) in `~/.gemini/config/mcp_config.json` or `.agents/mcp_config.json` in the workspace. Put instructions in the workspace rules. | [Antigravity MCP](https://antigravity.google/docs/mcp) |
| Grok Build | [TOML](grok.mcp.toml) in `$GROK_HOME/config.toml` or `~/.grok/config.toml`. Put instructions in `AGENTS.md`. | [Grok MCP](https://docs.x.ai/build/features/mcp-servers), [Grok settings](https://docs.x.ai/build/settings) |
| Muse Code | [JSON](muse.mcp.json) in `~/.config/muse/settings.json`. The optional server mode lets Muse continue with a warning when the server cannot start. Put instructions in `AGENTS.md`. | [Muse configuration](https://dev.meta.ai/docs/muse-code/configuration), [Muse MCP](https://dev.meta.ai/docs/muse-code/extending) |

On Windows the agent's home is normally `%USERPROFILE%`. The checked-in
snippets register Runtrace's read tools as well as spend tools. For budgets,
use the provider key from `quota_live` and supply the requested units. Runtrace
can deny a provider whose quota or spend inputs are missing or stale. See the
[tool arguments and call order](../docs/mcp.md#spend-tools).

## Preview and apply one registration

```powershell
runtrace integrations install --agent codex --dry-run
runtrace integrations install --agent codex --apply
```

Choose `claude`, `codex`, `gemini`, `antigravity`, `grok`, or `muse`. The
command previews by default and prints the added stanza before writing with
`--apply`. It preserves existing settings and TOML comments. JSON files are
reformatted on write. It refuses to replace a different `runtrace` entry, and
it uses the absolute path of the executable running the command. Close the
agent before applying so it does not save an older copy of its settings.
To remove the registration, delete just the `runtrace` entry.

On a connected computer that only has `runtrace-agent` installed, run
`"<path to runtrace-agent>" mcp install` instead to register all detected
installed agents (pass `--dry-run` to preview or `--agent <name>` for one
program).

## Optional per-prompt hooks

1. Keep the [hook script](budget_hook.py) in a stable local directory with Python 3.
2. Merge [Claude's hook](claude.hooks.json) into `.claude/settings.local.json`,
   or [Codex's hook](codex.hooks.json) into `.codex/hooks.json`. Substitute the
   absolute script path and quote it if needed for your shell. Adjust the token
   and quota estimates and supply `--usd` when the budget requires dollars.
   Use `--port` for a non-default Runtrace listener.
3. Enable the hook in the agent. In Codex use `/hooks` to review and trust the
   exact command. Submit a small prompt to check the integration.

The synchronous `UserPromptSubmit` hook forwards only the agent name, provider,
session ID, and configured estimate to loopback. Runtrace records admissions and
denials for the live budget view. A valid denial blocks the prompt and shows
the reason. When Runtrace is unreachable or the check fails, the hook displays
a warning and lets the prompt continue. If it receives a reservation, it passes
the ID and expiry to the agent so the agent can settle against real usage.
Hooks run after you submit a prompt and cannot infer measured costs from it.
The manual instruction covers additional controlled steps and settlement.
See [Claude Code hooks](https://code.claude.com/docs/en/hooks#userpromptsubmit)
and [Codex hooks](https://developers.openai.com/codex/hooks/#userpromptsubmit).
