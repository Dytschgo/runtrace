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
