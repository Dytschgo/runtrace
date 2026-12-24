# Architecture and decisions

Runtrace collects T3 projections through read-only SQLite transactions. The default first import pins parallel readers to one consistent WAL snapshot. Decoding and Parquet encoding overlap with ordered commits. A later collection pass picks up changes committed after the snapshot. Incremental collection uses indexed source revisions and project checkpoints. A T3 event cursor would need to respect the projection commit watermark and detect pruned gaps.

DuckDB holds current records, revision events and derived analytics. Parquet holds immutable cold segments. A writer records file ownership before staging, then publishes the manifest and evicts hot rows in one transaction after verification. Readers hold a consistent logical view of hot and committed cold records. Retention and tombstones apply to that view. Whole superseded segments can be reclaimed after readers and protected update backups release them.

The read model stores searchable redacted text signatures, hourly rollups, counters and turn costs. An upgrade builds missing tables before serving and publishes a version marker with the rebuild. Record updates, corrections and purges refresh the affected rows and buckets. Request evidence collected from local agent logs can update turn costs after import. The service's response cache observes committed changes to matching record scopes.

Raw text is redacted by default. Encrypted capture uses XChaCha20-Poly1305 and an OS-keychain key. Structured tool output is redacted before serialization. Normalized source data and explicit telemetry coverage distinguish recorded relationships, retries and usage from missing information.

The CLI starts the loopback HTTP service with separate connections for collection and consistent query snapshots. The quota sampler runs independently. The dashboard is a bundled React/Vite app with local fonts and assets. The stdio MCP server exposes the same analytics plus spend reservations through the local service. Spend budgets combine local imported usage, quota readings and forecasts with a persisted reservation ledger.

Without T3 Code, or beside it, `native` reads the files each agent CLI keeps and produces the same records. The hub runs it in its collector; `runtrace-agent` compiles the same source and pushes the records to `/sync/v1/push`.

Peers share their own hot and cold records through a separate token-protected listener. The hub commits each imported page with its cursor. Its local write path updates the read model for those records. Peer storage files, account quota, per-request cost evidence and spend reservations stay with their respective installations. [Remote machines](remote-machines.md) describes the protocol and qualification.

The workspace contains the core library, the CLI and the synthetic soak runner. The core separates import orchestration from projection decoding, cold-file publication from reader views and backup detachment, and analytics routing from pricing and quota queries.
