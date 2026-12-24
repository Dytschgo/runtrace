# Runtrace Agent

Run the full Runtrace service on the hub. On each other computer the agent reads T3 SQLite in read-only mode and makes outbound HTTPS requests. It has no listening port, dashboard, DuckDB database or keychain access. Use the dashboard machine filter to check the machine ID. The old `sync status` command reports pull peers only.

## Prepare a pairing on the hub

1. Build a compatible hub locally with `cargo build --release --locked -p runtrace`. The hub must have the push receiver in this revision. Keep the existing private TLS proxy, Host allowance and loopback binding. Ensure the proxy forwards POST requests to `/sync/v1/push`.
2. Run the following in a private directory using the path to this checkout's script. Use a unique lowercase ID, up to 32 letters, digits or dashes. The folder must be new.

   ```sh
   python3 scripts/pair_agent.py laptop https://hub.example.ts.net:12443 ~/laptop-pair
   ```

3. Review the capture policy. The default sends redacted text up to 90 days old and older metadata. Redaction cannot guarantee removal of every secret. For no conversation bodies choose `policy = "metadata_only"`. Titles, project aliases, identifiers and usage metadata can still travel. List sensitive T3 project IDs in `exclude_projects` before the first scan. Local capture overrides and purges from another full installation are **not** automatically transferred. The receiver respects hub purges and its own retention limit.
4. Append the contents of the generated `hub.toml` to the hub's private configuration and restart that service during the approved deployment. Each token grants write access to one machine ID. Keep both files private. Transfer only `agent.toml` over a trusted channel. To revoke access remove that entry and restart the hub. To rotate the token replace it in both files and restart both processes. Keep one active sender per ID.

## Install on a device

Build on the target OS with `cargo build --release --locked -p runtrace-agent`, or supply the matching trusted executable from `target/release`. A prebuilt agent needs neither Rust nor the Runtrace checkout. By default it looks for `.t3/userdata/statev2.sqlite` in the user's home. Set `sqlite_path` to an absolute path in the pairing file for another T3 profile.

- **Windows** — Place `agent.toml` beside `runtrace-agent.exe` and double-click the executable. It installs per user under `%LOCALAPPDATA%\RuntraceAgent`, registers the GUI executable directly under the Run value `RuntraceAgent`, and starts it. Check `installed.txt` and `agent.status` there. Double-click a new build to stage it for the next sign-in. It keeps the existing pairing. Remove obsolete versioned executables only once they are no longer running. To disable login remove the Run value and sign out. The separate full CLI's older login entry needs a fresh `runtrace autostart on` after updating that CLI. Its hidden launcher requires Windows Script Host and VBScript. The agent has no such dependency.
- **Linux with systemd or macOS** — Run `python3 scripts/install_agent.py ./runtrace-agent ./agent.toml` as the signed-in user. The installer enables and starts a systemd user service or a LaunchAgent. For updates omit the pairing argument. Files live under `~/.local/share/runtrace-agent` or `~/Library/Application Support/RuntraceAgent`. Disable with `systemctl --user disable --now runtrace-agent.service` on Linux. On macOS boot out `gui/$UID/ch.runtrace.agent` with launchctl and remove the matching plist under `~/Library/LaunchAgents`.

After verifying the installation, remove redundant pairing files from transfer locations. Keep the installed directory private. Inspect `agent.status` for the last scan time and `synced` or `retrying`. This file records scans, not continuous reachability. Compare counts and a recent thread on the hub.

## Recovery and limits

- The agent checks SQLite and its WAL every minute and rescans on changes or a new UTC day. Network and source failures retry after 5 seconds, backing off to 5 minutes. An unchanged scan may send nothing. A status of retrying can also mean the pairing is invalid on the hub. Check the URL, token, service availability, T3 schema and source path.
- The cache beside the installed pairing holds source IDs, revision hashes and at most one pending batch. It grows with the number of records. The agent commits the batch and its revision changes together, retries those bytes before continuing, and clears them only on a matching receipt. The hub upserts by machine, kind and source ID. Keep the source history while offline. Changes removed from T3 before scanning or queuing cannot be recovered. Active projects only are scanned. Deletions in T3 do not delete hub history.
- A page normally ends at 1,000 rows or about 4 MiB of content. A serialized page over 64 MiB stops progress. A damaged source project may also interrupt a scan. With the service stopped, run `runtrace-agent --once /path/to/agent.toml` for one pass or `--repair` for a complete reread after restoring a hub or correcting source data without changing timestamps. Drain outstanding work before changing hub, source, ID or policy. Those changes require a new cache. Retain the previous cache privately until reconciled.
- No agent upload of session logs, local quota samples, JustRunIt requests or encrypted content. Historical records already on the hub remain there. Keep the full installation if these new local measurements are required.

## Mainframe cutover checklist

Keep the current pull and full installation until a Windows test has exercised login, no-focus Git launches, restart, offline catch-up and upgrade. Test with a synthetic profile and separate hub first. Compare a representative history with an isolated hub copy before production. Reconcile exclusions and prior purges. Record counts by kind and newest thread per machine. For the actual switch, finish a final pull, stop the old sender and disable its login, then replace its entire `[[sync.peers]]` entry with `[[sync.agents]]` using **local** as the name. Do not use a second ID. Restart the hub and enable the paired agent. Compare counts and current activity again. Keep the original database, configuration and backups. To reverse, stop the agent, restore the saved pull entry in place of the pairing, restart the hub and re-enable the previous full installation.
