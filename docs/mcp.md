# Analytics and spend budgeting over MCP

Run `runtrace mcp serve` for newline-delimited JSON-RPC over stdio (protocol version 2024-11-05). Logs go to stderr. Stop with EOF. It opens the database directly when free and falls back to the local HTTP analytics API when the server owns DuckDB's writer lock. Start the server first for concurrent dashboard and MCP access.

A [connected computer](agent.md#query-the-hub-from-a-connected-computer) uses `runtrace-agent mcp` instead, once the hub allows it (`runtrace device allow-mcp <name>`). Run `"<path to runtrace-agent>" mcp install` there to register it with installed coding agents (`--dry-run` to preview, `--agent <name>` for one program). Startup and discovery are answered locally from the same protocol definitions as the hub, and tool calls reuse an HTTPS connection to the hub.

```json
{"mcpServers":{"runtrace":{"command":"runtrace","args":["mcp","serve"]}}}
```

The server registers 24 analytics tools, three spend tools, eight prompts, static resources and project, thread and agent resource templates. Analytics tools accept `since`, `until` (RFC 3339), `project`, `instance`, `model`, `provider`, `harness`, `id`, `q`, `offset`, `cursor` for supported lists and `limit`. Tool schemas advertise a page limit of 500. `include_content=true` is refused. Unknown arguments are rejected. Null means unavailable.

The [agent integrations](../integrations/README.md) include ready-to-merge MCP
registrations for Claude Code, Codex CLI, Gemini CLI, Antigravity CLI, Grok Build
and Muse Code, a project instruction block, and optional per-prompt hooks for
Claude Code and Codex. On the hub, run `runtrace integrations install --agent codex` to
preview the registration and add `--apply` to write it. On an agent-only computer,
run `runtrace-agent mcp install` (using the installed agent path) to register all
installed coding agents at once.

usage_by_project and compare_projects now aggregate actual prompt/run/tool/agent/token observations by project. usage_by_machine currently groups by configured instance identity; physical-machine discovery is still partial. Model summaries include normalized per-turn token observations and latency percentiles with explicit coverage. They do not establish task quality or individual model-call counts. get_agent_tree returns observed agent records; interactive full recursive graph traversal remains unfinished. Do not interpret these aliases as implemented efficiency calculations.

When the database is locked, the MCP process verifies the running service's canonical database identity against its own configuration before proxying a query.

## Model turn cost

`thread_cost` takes the thread `id` and optional `instance`, time filters,
`limit`, and `offset`. It returns the estimated USD token cost of the whole
filtered thread and a paged breakdown of model turns, tools and runs with retry
counts. Use `list_model_turns` to read individual costs and their
`cost_status`, or `get_thread_timeline` to see them alongside other records.

`analytics_overview`, `usage_by_model`, `usage_by_project`,
`usage_by_machine`, and `usage_by_hour` include cost totals and counts of
priced, local, estimated-tier, and unpriced turns. Thread and project listings
and detail tools also include these fields. The
[dashboard contract](dashboard-contract.md#model-turn-cost) describes how
the reference rates apply to captured telemetry.

## Compare two runs

`compare_runs` takes the ids of two threads (`id` and `other`, from `list_threads`) and returns both with the second minus the first: uncached and cached input, output, cost, working time, turns, tool calls by name and file reads. A thread is one whole conversation, which for `codex exec` or `claude -p` is one task. Add `instance` or `other_instance` only when several computers have a thread with that id.

- **Null means unknown.** A change is null when either run is not fully recorded, for example when one turn reported no tokens.
- **Uncached input** is input minus cached input, so it includes cache writes.
- **File reads are an estimate** for agents such as Codex that open files with shell commands. Runtrace counts the files named to `cat`, `sed`, `head`, `tail`, `nl`, `awk`, `Get-Content` and similar. A loop counts once, and searches such as `rg` do not count.
- **Sub-agents** with their own thread are counted, but their tokens and cost are not included.
- **A difference is not a cause.** Runs of the same task vary on their own, so compare several of each.

The dashboard shows the same comparison: open a thread and choose **Compare**. The HTTP route is `GET /api/v1/compare/threads?id=<first>&other=<second>`.

## Spend tools

These tools use the running local service so HTTP and MCP callers share the same reservations.

1. Call `can_i_spend` before starting expensive work. For example, pass `{"provider":"codex","agent":"codex","estimate":{"tokens":2000,"quota_pct":0.15},"session_id":"example"}`. Supply every unit required by the applicable limits. `quota_pct` is the expected change in percentage points. Use the largest estimate across the provider's applicable windows.
2. Start only when `allowed` is true, and complete the step by `expires_at`. The response includes a reservation ID, the binding constraint, budget headroom after the padded estimate, quota readings and forecast, and a smaller estimate when one can fit. Missing, stale or incomplete data denies the request.
3. Call `report_spend` with `reservation_id` and `actual` as soon as the spend is known. Include all estimated units, even when the actual is zero. If you supplied `thread_id`, include the normalized model-turn `record_id` to reconcile the report with the imported turn. If the ID becomes available later, repeat the report with the same amounts and include the ID. Call `release_spend` with the reservation ID when the work never ran.

Reports and releases can be retried with identical arguments. A check creates a new reservation each time it grants one. If the response is lost, its hold still expires. A late report still records spend. A reservation is advisory and depends on agents honoring amounts and deadlines. See the [dashboard contract](dashboard-contract.md#spend-budgets) for policy and accounting details.
