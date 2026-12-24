# Known limitations

## Integration and telemetry

- Collection reads T3 Code's SQLite projections and the files the CLIs keep themselves. These formats are not published, so a CLI update can change them; a file that cannot be read is counted in the collection report and skipped.
- Not captured: Amp (its history is on Amp's servers), Cursor chats typed in the editor, OpenCode's newer second set of tables, and Craft Agent. Copilot CLI and Crush sessions have no token counts. Copilot, OpenCode, Crush and Qwen Code were implemented from their public sources and checked against synthetic files, not a long real history.
- A session is left to T3 Code when T3 knows it or its parent. T3 leaves the requests Codex makes to compact a conversation out of its totals; sessions read directly include them.
- Provider-turn usage is the normalized total for a turn. Resolved model is available when the projection or turn-usage metadata supplies it. Some turns have incomplete telemetry or an unpublished price. Cost is a standard API list-price estimate. Per-request pricing requires reconciliation to the turn totals, and ambiguous long-context tiers or cache-write durations are marked estimated. First-token time, provider-internal retries and native-subagent token breakdowns remain unavailable.
- Historical messages without a terminal run are withheld. Missing historical tool capture is reported as partial. Attempt counts depend on explicit run-attempt ordinals. Just Run It correlation uses matching T3 thread IDs when the optional database is configured.
- The first per-request pricing scan of local session logs took 3,317 seconds (about 55 minutes) on the Round 2 machine. This was timed separately from the first T3 import. Pricing coverage improves as evidence arrives. [Round 2 measurements](history/hill-climb-delusional-log.md)
- Quota coverage depends on each harness's reported readings. Muse may report a subscription without usage numbers. Finished windows need readings no more than 20 minutes apart for complete coverage. The scored replay measured 18.62 percentage points of mean absolute error on the three-hour forecast and 8 of 12 limit windows warned at least five minutes ahead, with zero false alarms. Sudden workload bursts and sparse readings limit accuracy. A crash after an alert claim can lose the native notification. [Quota tracking](quota-tracking.md)

## Storage, privacy and operations

- First import has completed all 40 projects on the frozen source at a 112 MB DuckDB budget, with a measured peak working set of 663–666 MiB on the Round 2 candidate. Subsequent baseline and cleanup trials at that budget both failed while building search postings, with DuckDB unable to pin another 256 KiB. Both trials ran alongside other local checks. The earlier whole-process 400 MB goal remains unqualified. [Performance and compression](performance-and-compression.md)
- An existing store can need a one-time analytics rebuild after an upgrade. Readiness follows the rebuild. Later starts reuse the published layout and pricing version while they perform ordinary startup checks. [Operations](operations.md#startup-and-import)
- Cold file recovery handles owned staging files and retired segments. Unknown files and files needed by protected update backups can remain on disk. Expiry and purges hide obsolete content in the logical view. Partial segments and older external copies can retain bytes. Keep the current purge ledger with every restore.
- Pattern and entropy redaction can miss personal information. Use metadata-only capture for especially sensitive projects. Encrypted originals require the originating OS keychain entry.
- A same-timestamp source correction can require `import --repair`. Standalone maintenance requires the service to be stopped. The real sign-in, reboot and sleep/resume cycle and cross-platform keychain operation remain unqualified.
- Network peer sharing requires a trusted network and each peer's bearer token. Physical-machine LAN and tailnet testing, firewall behavior, long outages and full-history pull at scale remain open. A peer's purge does not retract copies already held on the hub. [Remote machines](remote-machines.md)

## API, MCP and dashboard

- The HTTP API has stable, bounded lists and a documented dashboard contract. Published OpenAPI and comprehensive query cancellation, timeout and route/filter coverage remain open. Some aggregates cap distinct groups at 500.
- MCP exposes 23 analytics tools and three spend tools. Spend reservations depend on agents calling the tools and honoring the result. Full-content requests fail closed. Tree and comparison tools expose observed data with coverage limits.
- Agent trees and observed critical paths use recorded links and timings. Causal waits and unrecorded sibling dependencies remain unavailable. Environment and quality filters remain incomplete. Quota, physical storage and collection reports can be installation-wide even when the dashboard applies other filters elsewhere.
- Tool rankings and latency aggregates query matching calls. Individual charts and content details may use bounded samples and disclose coverage. The browser suite and automated accessibility checks cover the dashboard. A manual screen-reader audit remains open.
- Cargo audit and cargo-deny ran locally with the CI commands for the climb candidate. Hosted CI and the full 24-hour soak remain unqualified in the recorded climb results. [Round log](history/hill-climb-delusional-log.md)
