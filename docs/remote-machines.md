# Several computers

Use the [outbound agent](agent.md) for a computer that only sends its history. It is the simpler choice. The hub runs the dashboard and owns the analytics database. The rest of this guide describes the older full installation on both computers. Never configure both transports for one machine ID.

## Full installations

One Runtrace (the **hub**) can show the T3 history of several computers. Each other computer (a **peer**) runs its own Runtrace, which keeps collecting even when the hub is off, and shares its history with the hub over your network. The hub pulls from each peer on the normal collection schedule and stores what it reads under the name you gave that peer, so the dashboard's machine filter shows every computer.

## Set it up

On each computer whose history the hub should show:

```sh
runtrace sync share
```

This turns sharing on, creates a token and prints the command to run on the hub, for example:

```sh
runtrace sync add laptop http://laptop:4311 3f9c…
```

Run that on the hub. It checks the peer answers before saving it, restarts Runtrace and starts the first pull, which reads the peer's whole history and can take a few minutes. Open **Settings** to see the last successful pull and whether the record counts match. From a terminal, check progress with:

```sh
runtrace sync status
```

Use the peer's Tailscale name or LAN address in the URL if the hub cannot reach it by its computer name. On Windows, allow Runtrace on private networks when asked.

Other commands: `runtrace sync unshare` stops sharing (the token is kept), and `runtrace sync remove <name>` stops pulling from a peer (what was already pulled stays; `runtrace purge` removes it).

## How it works

- The peer opens a second listener, by default on port 4311 (`[sync] listen` in its settings). It answers only three read-only routes, all behind the token: who it is, a page of its records, and how many records of each kind it holds. The dashboard and its API stay on 127.0.0.1.
- A peer shares only its own history, never records it pulled from somewhere else, so computers cannot loop.
- The hub writes each page and its position in one transaction, so a pull that stops resumes where it left off. Each pull starts 15 minutes before that position, to catch records the peer committed late. Rewriting an unchanged record does nothing.
- After each pull the hub compares record counts by kind. If the peer holds more of any kind, the hub tries one more incremental pull to catch records written during the first pull. It makes one full pass only if the deficit persists against unchanged peer counts. If counts keep changing, the next scheduled pull resumes from the saved position. If counts still differ in either direction, the pull is incomplete. Extra records on the hub stay there. An incomplete or failed attempt retains the last successful pull time for this service session.
- If a peer starts answering as a different installation than before (it has a permanent machine id), the hub stops pulling from it instead of mixing two computers' history under one name.
- A peer that cannot be reached is retried with a growing wait, up to an hour, without holding up the hub's own collection or other peers.

## What stays on each computer

- **Encrypted content.** With `full_encrypted` capture, conversation text is encrypted with that computer's keychain key, which never leaves it. The hub receives the record without the encrypted text.
- **Quota.** Quota belongs to the account, not the computer, so each Runtrace reads it on its own and it is not pulled.
- **Derived tables.** The hub refreshes its rollups, search data and turn cost estimates from the records it pulls. Per-request billing evidence stays where the session logs were captured, so estimated cost coverage can differ between a peer and the hub. Budgets and spend reservations stay local. Cold manifests, cleanup records and files also stay local. The hub applies its own retention and compaction.
- **Purges.** Purging on the hub removes the history there and keeps it from coming back on the next pull. Purging on a peer does not yet remove what the hub already pulled; purge it on the hub as well.

## Security

Anyone who has a peer's token and can reach its sharing port can read that peer's history (with secrets removed, as stored). The token is 32 random bytes, compared in constant time.

The connection is plain HTTP. Use it over [Tailscale](https://tailscale.com) or another network you trust: Tailscale encrypts the traffic, and `runtrace sync share --listen <tailscale-ip>:4311` keeps the listener off other networks. Do not expose the sharing port to the internet.

## Offline snapshot (no network)

Without a network connection between the computers, copy a consistent backup of the other computer's T3 database (made with SQLite's backup API, never just the main file of a live database) and import it under its own identity with a separate settings file that sets `source.instance_id`, `source.display_name` and `source.sqlite_path`, running imports one at a time against the same Runtrace database.

## Checking a sync problem

A successful pull means the hub received the peer’s stored history and the counts agree. The peer’s own collector can still be paused or waiting for resources. Run `runtrace status` on the sharing computer if recent work is missing.

For a local regression check, build the release binary and run `python scripts/verify_peer_sync.py target/release/runtrace` from the repository root (append `.exe` on Windows). The check uses a disposable database with collection off and a loopback peer that sends malformed pages, stalls a cursor and changes its counts. The hub should reject invalid responses and preserve the time of the last successful pull.

## Multi-device qualification

- Run a peer and hub on separate computers over LAN and Tailscale. Check the private-network firewall prompt, bind address, token refusal, and detection of a changed peer identity or protocol version.
- Pull a full history with both hot and cold records while the peer collects, compacts and retires segments. Compare instance-scoped counts and tokens on the hub, including threads whose source IDs overlap with local history.
- Interrupt an initial pull and restart both processes. Check that failed pages leave their cursor unchanged, overlapping repeats add no duplicates, and late records and an outage are recovered.
- Upgrade each side separately, then repeat the pulls. Verify that migrated rollups, thread details, search and cost summaries reflect the pulled rows. Verify the expected difference in cost coverage when request evidence stays on the peer.
- Check that quota, billing evidence, spend reservations and cold-file ownership stay local. Confirm that pulls preserve hub purges and that peer purges still need a separate action on the hub.
