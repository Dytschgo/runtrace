# Dashboard API contract

The local analytics API serves `/api/v1/*`. Lists use an envelope with `data`, `capture_quality`, `limit`, `offset`, `timezone` and `null_semantics`. Entity rows include `id`, `source_id`, `kind`, `instance_id`, `project_id`, `thread_id`, `run_id`, `occurred_at`, `capture_quality` and `data`. Absent or null telemetry means unavailable. Read a thread's timeline at `/api/v1/threads/{source_id}/timeline` or `/api/v1/timeline?id={source_id}`.

Filters include project, model, provider family, harness, instance, containing-run status, time range and search where supported. The general preview limit is 20,000, and the full-content limit is 500. Individual routes can cap a page further. The dashboard keeps its time zone in browser settings while the response envelope uses UTC.

The dashboard loads data from the local service and represents agent-tree edges using recorded relationships. It loads fonts and assets from the same installation.

## Usage totals and series

The aggregate routes accept inclusive RFC 3339 `since` and `until`, `instance`
for the dashboard's machine choice, `run_status` for the containing run,
`project`, `model`, `harness` and `provider`. Omit both date bounds for all
history. The input is the same lean model-turn data used by Overview and
Harnesses. The Harnesses UI can omit `model` to show every model as it does today.

| Route | Rows |
| --- | --- |
| `GET /api/v1/usage/harnesses` | One row per `harness`, ordered by provider turns descending and then harness key. A missing harness is `not-recorded`. |
| `GET /api/v1/usage/threads` | One row per `(instance_id, thread_id)`, newest `last_at` first. Supports `id` for an exact source thread ID plus `limit` and `offset` for paging. |
| `GET /api/v1/usage/series` | One row per populated `(bucket_ms, group)`, ordered by UTC bucket start in Unix milliseconds and group. |

Totals rows include `records`, provider `turns`, `turns_with_usage`,
`parts_only_records`, `first_at`, `last_at`, `cost_usd`, and `costed_turns`.
The token fields are `total_tokens`, `input_tokens`, `uncached_input_tokens`,
`cached_input_tokens`, `cache_write_tokens`, `output_tokens`, and
`reasoning_tokens`. A token field is null when no row reported it. Only complete
totals contribute to `total_tokens`. `uncached_input_tokens` subtracts reported
cache reads and writes on each row and floors that row at zero. `complete_parts`
sums the same fields for rows that report a complete total. `reported` is
the count of contributing rows per token field. `reported_turns` counts only
provider turns. Session-log rows contribute tokens and coverage to `records`.
They contribute zero turns and are excluded from provider-turn cost. The
estimate sums known catalog prices. `costed_turns` gives its coverage.

For the series, set `group_by` to `model` (default), `harness`, `provider`,
or `project`. Unnamed models, providers and harnesses use `not-recorded` and
unassigned projects use `none`. Set `bucket_minutes` to `5`, `15`, `60`,
`360`, `1440` (default), or `10080`. The bucket grid defaults to UTC with
weeks starting Monday. `bucket_offset_minutes` anchors the grid at that offset
from Unix epoch, in multiples of five minutes. For local-day or local-week
charts spanning a clock change, request slices aligned to the zone's midnight
and combine them in the browser using its calendar boundaries.

Set `series_metric` to a token field (default `total_tokens`) or `turns`. Each
row then gives `value`, `reported`, `reported_turns`, `records`, `turns`,
`has_usage`, `first_at` and `last_at`. A null value marks an active group
without a report for that measure. A positive `reported` below `records` marks
a partial bucket. Fill absent buckets on the chart using capture coverage.
Sum the grouped values and counts before applying line ranking, selected groups,
or cumulative display. Use `series_metric=all` for the full totals fields per
bucket. These routes combine maintained five-minute rollups and exact slices at
the requested time edges.

## Quota forecast

`/api/v1/quota/current` attaches `forecast` to each quota row. `/api/v1/quota/live` attaches it to each entry in the harness row's `windows` array. MCP tools `quota_current` and `quota_live` return the same data.

| Field | Meaning |
| --- | --- |
| `as_of` | UTC forecast time. |
| `current_used_percentage` | Highest valid usage reading seen so far in the window, capped at 100. |
| `at_1h`, `at_3h`, `at_reset` | Each point provides UTC `at`, `used_percentage`, `lower_used_percentage` and `upper_used_percentage`. The one- and three-hour horizons stop at reset if it comes first. |
| `limit_hit_at` | UTC projected crossing before reset, or null when the projection does not cross or the limit is already reached. |
| `limit_hit_band` | UTC `earliest_at` and `latest_at` at 125% and 75% of forecast burn. A null `latest_at` means the slower scenario does not reach the limit before reset. The band is null without a central crossing. |
| `limit_hit_supported` | Whether fresh, sustained usage supports a warning within two hours and before the reset. |
| `if_pace_continues_at_reset_used_percentage` | Project the smoothed recent pace through the reset, capped at 100. Null when fewer than two readings establish a pace. |
| `method` | `recent_pace_and_window_history`. |
| `coverage` | `samples`, UTC `first_sample_at` and `last_sample_at`, and the count of completed `historical_windows` used. |

The band is a heuristic range of plausible scenarios. The entire `forecast` is null when the window is expired or the data needed to project it is unavailable. Convert usage to remaining with `100 - used_percentage` and reverse the band endpoints.

`POST /api/v1/quota/notifications/snooze` accepts `{"provider":"claude"}` and
returns `provider` and UTC `snoozed_until`. Snooze lasts 30 minutes and
survives restarts. Existing window claims remain in effect. See the
[Windows notification settings](operations.md#quota-notifications) for the
early reminder and mute settings.

`GET /api/v1/quota/notifications/settings` returns the options in effect:
`notifications`, `early_notice_used_pct` (1–99 or null), `muted_providers`,
`source` (`config` or `saved`), `snooze_minutes` and `snoozed`, the providers
still snoozed with UTC `snoozed_until`. `PUT` with the first three fields saves
them in the local database (400 on an out-of-range percentage or an invalid
provider) and returns the same report. Saved options take precedence over
`[quota]` in config.toml, as a saved budget policy does. `DELETE` removes them
and returns to the configuration.

## Spend budgets

`GET /api/v1/budget` returns the effective policy. `PUT /api/v1/budget` replaces it with a validated JSON policy persisted in the local database. A `[budget]` TOML table and repeated `[[budget.limits]]` entries provide startup defaults. Once saved through the API, the stored policy takes precedence. An empty `limits` array uses the built-in quota ceilings alone.

```toml
[budget]
estimate_margin_pct = 30
forecast_safety_pct = 50
max_quota_age_seconds = 180
max_spend_age_seconds = 900
reservation_seconds = 300

[[budget.limits]]
provider = "codex"
period = "day"
resource = "tokens"
limit = 100000

[[budget.limits]]
provider = "codex"
period = "quota_window"
resource = "quota_pct"
window = "five_hour"
limit = 80 # Keep 20 percentage points free.
```

Daily limits reset at UTC midnight. `day`, `thread` and `session` accept `tokens` or `usd`. Omit `provider` to share those limits across providers. Thread and session limits require the corresponding request ID and accumulate over that ID's lifetime. Session limits measure reports made against that session. Day and thread limits also include local imported turns and require a fresh local collector checkpoint. Imported USD uses the same catalog pricing as model-turn analytics. USD constraints report `estimated_cost_turns` when the spend total is available. Missing prices or incomplete usage deny the check.

Quota limits require a provider and a sampler window key. All reported windows have a ceiling of 100% unless set lower. Use the quota key from `/quota/live`. The shortcuts `openai` and `anthropic` resolve to `codex` and `claude`. The check accounts for current window readings, open holds, reported quota charges since each reading, and forecast background usage through reservation expiry or the window reset, whichever comes first. Set `forecast_safety_pct` from 0 for the expected forecast to 100 for the upper forecast. The default uses the midpoint. The response includes the forecast point and projected usage used for the decision. The quota sampler publishes readings and history together. The check uses the most recent stored samples for providers without a live snapshot. Imported spend may be cached for up to three seconds. Each decision applies the freshness limits and the current reservation ledger.

The quota forecast also holds room for a recent meter increase that settled reports cannot explain. Sessions that have used their equal share of the quota can borrow additional room after preserving the unused shares of recently active peers. These peer shares use the same time horizon as the reservation. The quota response includes both hold values.

The configured `estimate_margin_pct` is a floor. Each resource's multiplier can rise to match the largest actual-to-estimate ratio in the past 24 hours for the same provider and model. The response includes these multipliers. Supply conservative estimates for each applicable budget and quota window.

For providers with one reported window, the forecast omits the recent-pace contribution of actual charges Runtrace received between readings. This keeps completed local work from inflating the forecast of future background usage. The measured usage, historical forecast component and sustained warning rate still apply.

| Endpoint | JSON contract |
| --- | --- |
| `GET /api/v1/budget/status` | Live holds, current headroom and recent decisions. Optional `thread_id`, `session_id` and decision `limit` (0–100, default 20). |
| `POST /api/v1/budget/can-i-spend` | `provider`, `estimate` with `tokens`, `usd` and/or `quota_pct`. Optional `agent`, `thread_id`, `session_id`, `model`, `purpose`. |
| `POST /api/v1/budget/report-spend` | `reservation_id`, `actual` with every estimated unit, optional normalized model-turn `record_id`. |
| `POST /api/v1/budget/release` | `reservation_id` for work that never ran. |

Budget endpoints return JSON objects directly. A valid check returns HTTP 200, including on denial. Read `allowed`, `reason`, `constraints`, `binding_constraint`, `quota` with reading ages and forecasts, `spend_data_age_seconds`, `suggested_smaller_estimate`, `reservation_id` and `expires_at`. A missing measurement leaves headroom null. A negative `remaining` shows how far a padded estimate is over the limit. Invalid input returns 4xx and unavailable accounting returns 503.

An allowed estimate holds budget until settlement or expiry, including across service restarts. Successful reports replace holds with actuals and repeated identical settlements are idempotent. A linked import with the same provider and thread contributes the greater of the reported and observed amounts within the same accounting period. Unlinked reports and imported turns count separately. Runtrace retains ledger entries for lifetime budgets and idempotency. Native database backups and snapshot format 5 retain the ledger.

Status returns UTC `as_of`, the requested scope IDs, `spend_data_age_seconds`
and four arrays. `reservations` contains active holds with `reservation_id`,
`agent`, `provider`, `model`, `thread_id`, `session_id`, the requested
`estimate`, padded `held` amounts and `expires_at`. `budgets` returns the
current day, thread and session policy limits with `headroom` in each limit's
`resource`. Supply scope IDs to calculate thread and session headroom.
`quota_windows` provides quota constraints with provider, window, reset,
projected usage and headroom in percentage points. A `problem` explains null
headroom. `decisions` returns recent allowed and denied checks newest first,
with time, provider, agent, session, estimate and reason. It keeps up to 100
decisions in memory since service start. Reservation and decision lists cover
the installation. The optional IDs select the scope used to calculate headroom.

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
| `estimated_tier` | The model has a long-context tier, and the turn total could include a long request. The estimate applies the long rate to the turn. |
| `estimated_cache_ttl` | Cache-write duration affects the price, and the recorded evidence does not establish the predominant duration. |
| `local` | The catalog identifies a local model with zero provider token cost. |
| `no_usage` | Turn usage is missing, partial, or fails token consistency checks. Hourly session-log blocks also have this status. |
| `unpriced_model` | The named model or a reported token category has no applicable public rate on that date. |
| `unknown_model` | The turn has no usable model identity. |

The figures estimate global standard API token costs. They exclude subscription
charges, tool and storage charges, regional pricing, and service-tier or plan
adjustments. Runtrace subtracts cache-read and cache-write tokens from T3's
inclusive input tokens, then values each category separately. Reasoning tokens
are valued at the output rate and removed from visible output before pricing.
Runtrace collects token counts from local Codex rollouts, Claude Code logs, and
Muse journals. For Codex, it checks requests with a direct native turn ID, the
full native group (including root-linked requests), rollout task IDs, and the
closed provider session window as separate sources. Claude uses the closed session window,
excludes sidechain entries, and deduplicates cumulative assistant usage by
message and request ID.
Muse attribution requires a matching native run ID and terminal record.
When all five token counts match the turn totals exactly, it prices the requests
individually and sums the costs. A turn can have a `standard`, `long`, or
`mixed` price tier. Claude requests use recorded 5-minute and 1-hour cache
writes. Where the split is unavailable and the catalog has separate duration
rates, pricing uses the duration with the most observed write tokens in
reconciled requests for the same instance and harness. A duration is treated as
exact when it accounts for at least 99% of those tokens. With no observations the
estimate uses the 5-minute rate. `cache_write_ttl_minutes` shows the inferred
duration and `cache_write_ttl_is_estimated` flags estimates independently of the
context tier. Missing cache or reasoning counts contribute zero.

`request_reconciliation` records whether the request rows matched the turn
totals and `request_pricing_used` identifies turns priced from those rows.
For a model with a long-context tier, an aggregate below the threshold
establishes that all requests were standard. At or above the threshold, unresolved
turns have `price_tier_is_estimated` set to true. To audit the arithmetic, use
`GET /api/v1/cost/requests?id={record_id}` with the record's top-level `id`.
The audit returns per-request timestamps, token counts, tiers, the observed and
priced 1-hour write counts, and component
costs in units of $0.0000000001. Components appear in input, cache read, cache
write, output, and reasoning order.

`models`, `overview`, `activity/hourly`, `usage/projects`, and `usage/machines`
include costs and the counts `priced_turns`, `local_turns`,
`estimated_tier_turns`, `estimated_cache_ttl_turns`, and `unpriced_turns` on each aggregate row. The last
count includes both estimate statuses. `projects` and `threads` include
these fields under `data` per instance and project or thread. Aggregate cost
sums priced, local, and estimated turns, excluding hourly session-log
blocks. It is null when no turn has a cost. `GET /api/v1/cost/coverage`
counts every model-turn record by status, including missing usage and model
identities and legacy session-log blocks. Each status row includes
`session_log_blocks` within its `count`. Subtract these blocks for the provider
breakdown. The Cost headline and priced fraction both use the overview row.
Count priced, local and both estimated categories in the numerator. Omit the
percentage when there are no provider turns. A legacy-only window can
therefore have coverage records and no provider turns.

Use `GET /api/v1/cost/progress` to track the local request-evidence scan.
`GET /health/ready` includes the same object as `request_usage`. HTTP
readiness and T3 import status are independent of the scan.

| Field | Meaning |
| --- | --- |
| `state` | `disabled` when scheduled collection or capture is disabled, `pending` before the first source round, `scanning` while filling evidence, `complete` after the current inventory, `paused` when capture is paused, `retrying` after a scan or write failure, or `failed` if the worker could not start. |
| `files_done`, `files_total`, `files_failed` | Matching files with current committed cursors, matching files planned this pass, and files that could not be read this pass. |
| `bytes_done`, `bytes_total` | On-disk sizes of the corresponding file sets, including compressed log sizes and files resumed from committed cursors. |
| `oldest_covered_at` | UTC timestamp. While filling in, it is the end of the newest turn still waiting on a file. While complete, it is the start of the earliest attributable turn with a matching file. It is null until a file has been processed. |
| `turns_exactly_priced` | Current local turn count priced using reconciled request rows and an exact cache-write duration where applicable. |
| `eta_seconds` | Estimated seconds for this pass based on committed file bytes. Null until there is a sample or when the pass is paused or retrying. |

Coverage describes matching agent logs. Use `cost/coverage` for counts by
pricing status, including turns with missing logs or incomplete telemetry.
The service revisits appended logs and newly imported turns after later
source rounds. An offline `import` finishes after T3 collection. Use
`collect-request-usage` for an explicit synchronous evidence scan.

T3 imports resolve models from the provider-turn model or a single model
reported with turn usage. Run and unlinked-thread selections remain available
as requested or fallback identities. A provider session's current model can
change between turns. It cannot establish a historical model on its own.
Grok turns with no usable token telemetry retain `no_usage`. The older
hourly-grouped usage cache remains a separate source of historical totals.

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

## Analytics storage

Runtrace builds derived analytics tables on the first `serve` or `migrate`
after an upgrade. They cover current logical records across DuckDB and the
cold archive. Record corrections refresh the old and new partitions in the
writer transaction. Eviction moves the source record without changing its
summary. Purge removes it from search and summaries. Snapshot restore refreshes
existing derived tables in its transaction. A fresh restore builds the derived
tables before the service starts serving analytics.

Hourly summaries retain duration samples for exact median and p95 values.
Queries with partial hours read matching facts in the boundary hours. Turn
costs are stored in integer units of $0.0000000001. New request evidence
refreshes affected turns, including turns whose inferred cache-write duration
can change. The response cache checks changed record scopes against each
query's filters. An unrelated commit can leave a cached response usable.

Search uses signatures of retained redacted text to narrow substring matches.
The final match uses the same case-insensitive SQL pattern as before. Full
pages use selected record IDs to read only the applicable archive segments.
