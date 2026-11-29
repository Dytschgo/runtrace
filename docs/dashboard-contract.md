# Dashboard implementation contract (2026-11-06)

Source workspace: this repository. Production runtime/data: D:/Code/Runtrace. Backend coordinator owns crates, migrations, config, scripts and data. Dashboard implementer exclusively owns dashboard/** and docs/dashboard-design.md; do not modify production data or runtime.

Keep React/TypeScript/Vite/TanStack Query/Recharts. Existing local API envelope stays compatible: `{data:[], capture_quality, limit, offset, timezone, null_semantics}`. Entity rows contain id, source_id, kind, instance_id, project_id, thread_id, run_id, occurred_at, capture_quality and data. Optional new data fields include duration_ms and per-turn tokens; absent/null remain unknown. Existing endpoints: overview (kind/count records), activity/hourly (hour/prompts), models (model/observed_runs/calls=null), projects, threads, agents, tool-calls, timeline, search, storage, data-quality, quota/current/windows/resets. Dynamic thread timeline uses /threads/{source_id}/timeline or timeline?id=<source-id>. Filters: project, model, instance, since, until, q, id, limit<=500, offset. New analytics additions must degrade gracefully when unavailable. Backend may add richer aggregate fields while retaining data arrays.

Need premium dark analytics app with meaningful real-data navigation and drilldown, polished responsive layout, explicit unknowns, understandable empty/error/loading states, URL filters, keyboard access and no remote services/fonts/analytics. No fabricated totals or demo data in production. Agent tree should represent explicit child_thread_id/parent links only; do not fabricate edges. Show historical quota as unavailable until snapshots exist. Primary page aliases are insufficient: use data to make each page useful.

Current production API is loopback port4310. Test API can run port4311 against an isolated DB. Browser verification must avoid changing the source T3 state or captured data. Coordinator performs final integrated build/deployment. No commit, push, PR or subdelegation requested.

## Quota forecast

`/api/v1/quota/current` attaches `forecast` to each quota row. `/api/v1/quota/live` attaches it to each entry in the harness row's `windows` array. MCP tools `quota_current` and `quota_live` return the same data.

| Field | Meaning |
| --- | --- |
| `as_of` | UTC forecast time. |
| `current_used_percentage` | Highest valid usage reading seen so far in the window, capped at 100. |
| `at_1h`, `at_3h`, `at_reset` | Each point provides UTC `at`, `used_percentage`, `lower_used_percentage` and `upper_used_percentage`. The one- and three-hour horizons stop at reset if it comes first. |
| `limit_hit_at` | UTC projected crossing before reset, or null when the projection does not cross or the limit is already reached. |
| `limit_hit_supported` | Whether fresh, sustained usage supports a warning within two hours and before the reset. |
| `method` | `recent_pace_and_window_history`. |
| `coverage` | `samples`, UTC `first_sample_at` and `last_sample_at`, and the count of completed `historical_windows` used. |

The band is a heuristic range of plausible scenarios. The entire `forecast` is null when the window is expired or the data needed to project it is unavailable. Convert usage to remaining with `100 - used_percentage` and reverse the band endpoints.

## Model turn cost

Model-turn records include `cost_usd`, `cost_input_usd`, `cost_cached_input_usd`,
`cost_cache_write_usd`, `cost_output_usd`, and `cost_reasoning_usd` in `data`.
They also include `cost_status`, `price_version`, `price_model`, `price_effective_from`,
`price_tier`, and `price_tier_is_estimated`. The breakdown sums to the total at
USD precision of 0.0000000001. `GET /api/v1/cost/prices` returns the versioned
catalog, source URLs and retrieval dates. Effective dates are evaluated at
midnight UTC. Resolved turn models take precedence over requested models.

| `cost_status` | Meaning |
| --- | --- |
| `priced` | Complete turn telemetry can be valued at the matching list rate. |
| `local` | The catalog identifies a local model with zero provider token cost. |
| `no_usage` | Turn usage is missing, partial, or fails token consistency checks. Hourly session-log blocks also have this status. |
| `unpriced_model` | The named model or a reported token category has no applicable public rate on that date. |
| `unknown_model` | The turn has no usable model identity. |

The figures estimate global standard API token costs. They exclude subscription
charges, tool and storage charges, regional pricing, and service-tier or plan
adjustments. Runtrace subtracts cache-read and cache-write tokens from T3's
inclusive input tokens, then values each category separately. Reasoning tokens
are valued at the output rate and removed from visible output before pricing.
The telemetry includes aggregate cache writes. It does not split them by
duration, so the estimate uses 5-minute writes for Claude and 30-minute writes
for OpenAI. Missing cache or reasoning counts contribute zero to the estimate.
Where a rate has a per-request long-context threshold, the turn's aggregate
input is the available proxy. Long-rate estimates set
`price_tier_is_estimated` to true because requests within the turn may span
multiple tiers.

`models`, `overview`, `activity/hourly`, `usage/projects`, and `usage/machines`
include costs and the counts `priced_turns`, `local_turns`, and
`unpriced_turns` on each aggregate row. `projects` and `threads` include
these fields under `data` per instance and project or thread. Aggregate cost
sums observed priced and local turns, excluding hourly session-log blocks.
It is null when no priced or local turns were observed. `GET /api/v1/cost/coverage`
counts every model-turn record by status, including missing usage and model
identities and legacy session-log blocks.

T3 imports resolve models from the provider-turn model or a single model
reported with turn usage. Run and unlinked-thread selections remain available
as requested or fallback identities. A provider session's current model can
change between turns. It cannot establish a historical model on its own.
The frozen Grok projections contain neither numeric `turnTokenUsage` nor a
legacy `tokenUsage` object. The session-log importer reads an older,
hourly-grouped Codex and Claude usage cache and has no Grok turn mapping.

`GET /api/v1/threads/{id}/cost` or `GET /api/v1/cost/thread?id={id}` returns a
paged list of turn costs, related tool calls, and runs with retry counts. The
`summary` covers the entire filtered thread. Use `instance` when the same
thread ID appears on multiple machines. Rows relate through `run_id` and,
where captured, `provider_turn_id` and `attempt_ordinal`. Tool cost is null
because the source supplies tool metadata and status without billing.

## List pagination

`projects`, `threads`, `agents`, `tool-calls`, `model-turns`, `search` and
`timeline` accept `cursor=start` for the first keyset page. Reuse the same
filters and pass the returned `next_cursor` for the next page. A null cursor
marks the end. A cursor cannot be combined with a nonzero offset.
