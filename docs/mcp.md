# Analytics and spend budgeting over MCP

Run `runtrace mcp serve` for newline-delimited JSON-RPC over stdio (protocol version 2024-11-05). Logs go to stderr. Stop with EOF. It opens the database directly when free and falls back to the local HTTP analytics API when the server owns DuckDB's writer lock. Start the server first for concurrent dashboard and MCP access.

A [connected computer](agent.md#query-the-hub-from-a-connected-computer) uses `runtrace-agent mcp` instead, once the hub allows it (`runtrace device allow-mcp <name>`). Run `"<path to runtrace-agent>" mcp install` there to register it with installed coding agents (`--dry-run` to preview, `--agent <name>` for one program). Startup and discovery are answered locally from the same protocol definitions as the hub, and tool calls reuse an HTTPS connection to the hub.

```json
{"mcpServers":{"runtrace":{"command":"runtrace","args":["mcp","serve"]}}}
```

The server registers 23 analytics tools, three spend tools, eight prompts, static resources and project, thread and agent resource templates. Analytics tools accept `since`, `until` (RFC 3339), `project`, `instance`, `model`, `provider`, `harness`, `id`, `q`, `offset`, `cursor` for supported lists and `limit`. Tool schemas advertise a page limit of 500. `include_content=true` is refused. Unknown arguments are rejected. Null means unavailable.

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

## Spend tools

These tools use the running local service so HTTP and MCP callers share the same reservations.

1. Call `can_i_spend` before starting expensive work. For example, pass `{"provider":"codex","agent":"codex","estimate":{"tokens":2000,"quota_pct":0.15},"session_id":"example"}`. Supply every unit required by the applicable limits. `quota_pct` is the expected change in percentage points. Use the largest estimate across the provider's applicable windows.
2. Start only when `allowed` is true, and complete the step by `expires_at`. The response includes a reservation ID, the binding constraint, budget headroom after the padded estimate, quota readings and forecast, and a smaller estimate when one can fit. Missing, stale or incomplete data denies the request.
3. Call `report_spend` with `reservation_id` and `actual` as soon as the spend is known. Include all estimated units, even when the actual is zero. If you supplied `thread_id`, include the normalized model-turn `record_id` to reconcile the report with the imported turn. If the ID becomes available later, repeat the report with the same amounts and include the ID. Call `release_spend` with the reservation ID when the work never ran.

Reports and releases can be retried with identical arguments. A check creates a new reservation each time it grants one. If the response is lost, its hold still expires. A late report still records spend. A reservation is advisory and depends on agents honoring amounts and deadlines. See the [dashboard contract](dashboard-contract.md#spend-budgets) for policy and accounting details.
