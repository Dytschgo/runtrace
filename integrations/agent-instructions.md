## Check Runtrace before expensive work

Before a large step such as spawning an agent, starting a long build loop, or
analyzing a sizable input, call Runtrace's `can_i_spend` with the provider and a
conservative estimate in each applicable unit. Include stable session and thread
IDs when available. Use the quota provider key from `quota_live`.

Proceed only when `allowed` is true. Keep the reservation ID and finish before
`expires_at`. If denied, stop the planned step, tell the user why, and ask before
trying a smaller scope.

After the step, call `report_spend` with the reservation ID and measured actuals
in every estimated unit. If usage is unavailable, leave the reservation to expire.
Call `release_spend` only if the step never ran. If a local Runtrace hook already
reserved the same work and its reservation still covers the step, use that ID.
