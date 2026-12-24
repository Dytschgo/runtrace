# Runtrace roadmap

Use [known limitations](known-limitations.md) for product boundaries and the [documentation index](README.md) for completed experiments.

## Next release

| Area | Owner role | Completion evidence |
| --- | --- | --- |
| Release checks | Release maintainer | Hosted smoke checks pass on a pull request and the full Linux browser suite passes against the embedded release binary. Verify a real restart and sleep/resume cycle on a test installation. |
| Sustained load | Storage maintainer | Complete a 24-hour isolated soak. Compare at least 100 serial and concurrent reads during collection and peer catch-up. Record p95, peak memory, errors and result parity. |
| Accessibility | Dashboard maintainer | Complete the pricing and Activity journeys at 320 and 390 px with touch and a screen reader. Check focus returns and content after retry. |

## Further qualification

- **Storage** — rehearse interrupted offline rewrites and rollback on disposable copies. Compare schema, fingerprints and API results before considering automated reclamation. Keep first-import memory work paused.
- **Sync** — run the [multi-device checklist](remote-machines.md#multi-device-qualification) across outages, version differences and interrupted pulls. Consider a watermark or authenticated adapter if measured gaps justify it.
- **Analytics** — expand held-out quota windows, report warning lead time and false alarms, and retain coverage for provider pricing, retries and subagents.
- **API** — publish an OpenAPI description and test cancellation, deadlines and filter parity against it.
