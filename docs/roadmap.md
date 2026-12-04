# Next implementation increments

The climb branch includes resumable parallel first import, registered cold-file recovery, transaction-maintained rollups and redacted search, turn pricing with request evidence, quota forecasts and warnings, spend reservations, and health-checked update rollback. [The round log](hill-climb-delusional-log.md) records measured results and qualification gaps.

1. Qualify physical peer and hub machines over LAN and Tailscale. Exercise mixed binaries, long outages, cold history, concurrent collection and recovery after interrupted pulls. [Multi-device checklist](remote-machines.md#multi-device-qualification)
2. Improve quota replay evidence with consistently sampled held-out windows, including more truly limited windows and providers. Measure warning lead time and false alarms before changing the rule.
3. Publish an OpenAPI description and extend request cancellation, timeouts and stable filter coverage. Continue performance qualification on realistic and scaled stores.
4. Improve provider-call and model evidence where source data supports it. Retain explicit coverage for unpriced or estimated turns, native subagents, retries and migrations.
5. Run the full 24-hour soak, final forced-kill archive qualification and hosted dependency checks before release. Verify a real sign-in, reboot and sleep/resume cycle when that work resumes.
6. Investigate an event-watermark cursor or an authenticated source adapter when a concrete reconnect or scale requirement warrants one. Preserve read-only source access and detect gaps before advancing checkpoints.

The frozen-source first import now completes. The earlier whole-process memory goal remains open and memory tuning is paused.
