"""Export forecast activity from a frozen T3 SQLite snapshot, without identifiers."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import sqlite3


TERMINAL = {"completed", "failed", "cancelled", "interrupted", "rolled_back"}
PROVIDERS = {
    "claudeAgent": "claude",
    "claude": "claude",
    "codex": "codex",
    "grok": "grok",
    "antigravity": "antigravity",
    "muse": "muse",
}
TOKEN_KEYS = ("inputTokens", "cachedInputTokens", "cacheCreationTokens", "outputTokens")
TURN_QUERY = """
    SELECT json_extract(r.payload_json, '$.providerInstanceId'),
           p.provider_thread_id, p.thread_id, p.started_at, p.completed_at, p.status,
           json_extract(p.payload_json, '$.turnTokenUsage')
    FROM orchestration_v2_projection_provider_turns p
    LEFT JOIN orchestration_v2_projection_nodes n ON p.node_id = n.node_id
    LEFT JOIN orchestration_v2_projection_runs r ON n.run_id = r.run_id
"""


def epoch_ms(value):
    if value:
        return int(datetime.fromisoformat(value).timestamp() * 1000)
    return None


def interval(start, end, status, cutoff):
    start, end = epoch_ms(start), epoch_ms(end)
    if start is None or start > cutoff:
        return None
    if end is not None and end < start:
        return None
    if end is None and status != "running":
        return None
    return start, end if end is not None and end <= cutoff else None


def turn_rows(db):
    for provider, native_thread, thread, started, completed, status, usage in db.execute(TURN_QUERY):
        if not provider:
            match = re.search(r"(?:^|:)provider:([^:]+)", native_thread or "")
            match = match or re.search(r"(?:^|:)provider:([^:]+)", thread or "")
            provider = match.group(1) if match else ""
        yield PROVIDERS.get(provider), started, completed, status, usage


def export_continuation(db, cutoff):
    # Use observed turn timestamps as a conservative watermark for the snapshot.
    providers = {}
    observed_through = None
    for provider, started, completed, _, _ in turn_rows(db):
        start, end = epoch_ms(started), epoch_ms(completed)
        for at in (start, end):
            if at is not None:
                observed_through = at if observed_through is None else max(at, observed_through)
        if not provider or start is None or start >= cutoff:
            continue
        if end is not None and end < start:
            continue
        # A start is evidence in its own slice. An unfinished snapshot row
        # does not establish how long the turn actually remained active.
        providers.setdefault(provider, []).append([start, min(end, cutoff) if end is not None else start])
    if observed_through is None:
        raise ValueError("The snapshot has no model turn timestamps")
    for turns in providers.values():
        turns.sort()
    return {"version": 1, "through": min(cutoff, observed_through), "turns": providers}


def export(db, cutoff):
    providers = {}
    for provider, started, completed, status in db.execute("""
        SELECT json_extract(payload_json, '$.providerInstanceId'),
               json_extract(payload_json, '$.startedAt'), completed_at, status
        FROM orchestration_v2_projection_runs
    """):
        provider = PROVIDERS.get(provider)
        span = interval(started, completed, status, cutoff)
        if provider and span:
            providers.setdefault(provider, {"runs": [], "turns": []})["runs"].append(span)

    for provider, started, completed, status, usage in turn_rows(db):
        span = interval(started, completed, status, cutoff)
        if not provider or not span or span[1] is None or status not in TERMINAL:
            continue
        usage = json.loads(usage) if usage else {}
        fields = [None] * len(TOKEN_KEYS)
        if usage.get("usageScope") == "main_agent" and usage.get("usageStatus") != "unavailable":
            fields = [
                count if type(count := usage.get(key)) is int and 0 <= count < 2**63 else None
                for key in TOKEN_KEYS
            ]
        providers.setdefault(provider, {"runs": [], "turns": []})["turns"].append((*span, *fields))

    for activity in providers.values():
        for rows in activity.values():
            rows.sort(key=lambda row: row[0])
    return {"version": 1, "through": cutoff, "providers": providers}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("quota_samples", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--continuation", action="store_true", help="export only model-turn spans")
    args = parser.parse_args()
    with args.quota_samples.open(encoding="utf-8-sig") as stream:
        cutoff = max(epoch_ms(row["sampled_at"]) for row in json.load(stream)["data"])
    with sqlite3.connect(args.snapshot.resolve().as_uri() + "?mode=ro&immutable=1", uri=True) as db:
        data = export_continuation(db, cutoff) if args.continuation else export(db, cutoff)
    with args.output.open("w", encoding="utf-8") as stream:
        json.dump(data, stream, separators=(",", ":"))
    print(json.dumps({
        "through": datetime.fromtimestamp(data["through"] / 1000, timezone.utc).isoformat(),
        "providers": {
            provider: {key: len(rows) for key, rows in activity.items()}
            for provider, activity in data["providers"].items()
        } if not args.continuation else {provider: len(turns) for provider, turns in data["turns"].items()},
    }))


if __name__ == "__main__":
    main()
