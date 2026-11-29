"""Compare two Runtrace binaries on the same small hot/cold fixture."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import random
import time
from urllib.parse import urlencode

from common import RUN_PORTS, config, executable, isolated_env, read_json, scratch, stage, store_path, write_json
from run import copy_fixture, get_http, health, process, stop_process
from workload import DASHBOARD, filters


def requests(fixture):
    rng = random.Random(20261129)
    for phase in (0, 2, 6, 8, 9):
        for endpoint in DASHBOARD + ("cost/prices", "cost/coverage", "cost/thread"):
            args = filters(endpoint, phase, rng, fixture)
            if endpoint == "cost/thread":
                args["id"] = "thread-0"
            if args.get("limit", 100) > 100:
                args["limit"] = 100
            yield "/api/v1/" + endpoint + "?" + urlencode({
                key: str(value).lower() if isinstance(value, bool) else value
                for key, value in args.items()
            })


def responses(binary, root, source, directory, port, fixture, routes):
    directory.mkdir()
    copy_fixture(root, source, directory)
    paths = config(directory, port, collect=False)
    env = dict(isolated_env(directory), RUNTRACE_NOW=fixture["as_of"])
    with (directory / "server.log").open("wb") as log:
        server = process(binary, paths, env, log, "serve")
        try:
            deadline = time.monotonic() + 60
            while True:
                try:
                    health(port, server.pid)
                    break
                except OSError:
                    if server.poll() is not None or time.monotonic() >= deadline:
                        raise
                    time.sleep(.25)
            return [get_http(port, route, 60) for route in routes]
        finally:
            stop_process(server)


def differing_fields(before, after):
    try:
        before, after = json.loads(before), json.loads(after)
    except ValueError:
        return ["unparsed"], []
    if isinstance(before, dict) and isinstance(after, dict):
        changed = sorted(key for key in before.keys() | after.keys()
                         if key not in before or key not in after or before[key] != after[key])
        reordered = [key for key in changed
                     if isinstance(before.get(key), list) and isinstance(after.get(key), list)
                     and Counter(json.dumps(row, sort_keys=True) for row in before[key])
                     == Counter(json.dumps(row, sort_keys=True) for row in after[key])]
        return changed, reordered
    return ["response"], []


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True)
    parser.add_argument("--after", type=Path, required=True)
    parser.add_argument("--label", required=True)
    parser.add_argument("--port", type=int, required=True, choices=RUN_PORTS[1:])
    parser.add_argument("--threads", type=int, default=214, choices=range(1, 1001), metavar="1-1000")
    args = parser.parse_args()
    root = scratch()
    source = store_path(root, args.threads)
    fixture = read_json(source / "fixture.json")
    directory = stage(root, args.label)
    directory.mkdir()
    routes = list(dict.fromkeys(requests(fixture)))
    before = responses(executable(root, args.before), root, source, directory / "before",
                       args.port, fixture, routes)
    after = responses(executable(root, args.after), root, source, directory / "after",
                      args.port, fixture, routes)
    results = []
    for route, (before_status, old), (after_status, new) in zip(routes, before, after, strict=True):
        changed, reordered = differing_fields(old, new) if old != new else ([], [])
        results.append({
            "route": route, "status_before": before_status, "status_after": after_status,
            "before_sha256": hashlib.sha256(old).hexdigest(), "after_sha256": hashlib.sha256(new).hexdigest(),
            "identical": before_status == after_status and old == new,
            "different_json_fields": changed, "array_order_only": reordered,
        })
    write_json(directory / "results.json", results)
    differences = [row for row in results if not row["identical"]]
    print(f"{len(results) - len(differences)}/{len(results)} byte-identical responses")
    print(directory / "results.json")
    for row in differences:
        print(row["route"], row["status_before"], row["status_after"],
              row["different_json_fields"], "array order only", row["array_order_only"])


if __name__ == "__main__":
    main()
