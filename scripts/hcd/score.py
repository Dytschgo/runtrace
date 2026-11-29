"""Score raw scale runs and show the pooled per-route and per-tool distributions."""

import argparse
from collections import Counter, defaultdict
import math
from statistics import median

from common import inside, read_json, scratch, stage, write_json


ANCHORS = {"M2": (50.0, 2000.0), "M3": (100.0, 3000.0)}


def score(metric, ms):
    best, worst = ANCHORS[metric]
    return max(1, min(10, 1 + 9 * (worst - ms) / (worst - best)))


def summarize(rows):
    if not rows:
        raise ValueError("Missing benchmark samples")
    times = sorted(row["effective_ms"] for row in rows)
    status = Counter(f"http_{row['detail']}" if row["status"] == "http_error" else row["status"] for row in rows)
    return dict(samples=len(rows), failures=len(rows) - status["ok"], status=dict(status),
                **{f"p{p}_ms": times[math.ceil(len(times) * p / 100) - 1] for p in (50, 95, 99)})


def results(raw):
    overall = []
    pooled = defaultdict(list)
    for run in raw:
        rows = run["requests"]
        info = run["run"]
        cycles = info["collector_cycles"]
        metrics = {}
        operations = {}
        for metric in ANCHORS:
            group = [row for row in rows if row["metric"] == metric]
            metrics[metric] = summarize(group)
            by_operation = defaultdict(list)
            for row in group:
                pooled[(metric, row["operation"])].append(row)
                by_operation[row["operation"]].append(row)
            operations[metric] = {name: summarize(samples) for name, samples in sorted(by_operation.items())}
        http_expected = set(info["http_routes"])
        tools_expected = set(info["tools"])
        http_counts = Counter(row["operation"] for row in rows if row["metric"] == "M2")
        tool_counts = Counter(row["operation"] for row in rows if row["metric"] == "M3")
        planned = (metrics["M2"]["samples"] >= 500 and http_expected == set(http_counts)
                   and tools_expected == set(tool_counts) and min(tool_counts.values()) >= 20)
        collecting = bool(cycles and max(cycles.values()) > 0 and not info["source_writer_errors"])
        bounded = any(row["status"] in {"startup_failure", "server_exit", "run_deadline", "timeout"} for row in rows)
        overall.append({"label": run["label"], "logical_events": run["fixture"]["inventory"]["logical_tables"]["events"],
                        "seconds": info["workload_seconds"], "collector_cycles": len(cycles), "collecting": collecting,
                        "coverage": planned, "bounded": bounded, "metrics": metrics, "operations": operations})
    median_p99 = {metric: median(run["metrics"][metric]["p99_ms"] for run in overall) for metric in ANCHORS}
    return {"runs": overall, "median_p99_ms": median_p99,
            "scores": {metric: score(metric, value) for metric, value in median_p99.items()},
            "operations": {metric: {op: summarize(rows) for (group, op), rows in sorted(pooled.items())
                                    if group == metric} for metric in ANCHORS}}


def display(report):
    print("| Run | Logical events | Elapsed (s) | Collector cycles | M2 p99 (ms) | HTTP failures | M3 p99 (ms) | MCP failures | Basis |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |")
    for run in report["runs"]:
        http, mcp = (run["metrics"][metric] for metric in ("M2", "M3"))
        basis = []
        if run["logical_events"] != 10_000_000 or not run["coverage"]:
            basis.append("smaller fixture or workload")
        if not run["collecting"]:
            basis.append("collection unconfirmed")
        if run["bounded"]:
            basis.append("bounded")
        print(f"| {run['label']} | {run['logical_events']:,} | {run['seconds']:.2f} | {run['collector_cycles']} | "
              f"{http['p99_ms']:.2f} | {http['failures']}/{http['samples']} | "
              f"{mcp['p99_ms']:.2f} | {mcp['failures']}/{mcp['samples']} | {', '.join(basis) or 'observed'} |")
    print("\n| Metric | Median run p99 (ms) | Score |\n| --- | ---: | ---: |")
    for metric, ms in report["median_p99_ms"].items():
        print(f"| {metric} | {ms:.2f} | {report['scores'][metric]:.2f} |")
    for metric, operations in report["operations"].items():
        print(f"\n| {metric} operation | Samples | Failures | p50 (ms) | p95 (ms) | p99 (ms) | Failure status counts |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | --- |")
        for name, row in operations.items():
            detail = ", ".join(f"{key}={value}" for key, value in sorted(row["status"].items()) if key != "ok")
            print(f"| {name} | {row['samples']} | {row['failures']} | {row['p50_ms']:.2f} | "
                  f"{row['p95_ms']:.2f} | {row['p99_ms']:.2f} | {detail} |")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("labels", nargs="+")
    parser.add_argument("--output", help="Write the JSON summary as this label under the runs directory")
    args = parser.parse_args()
    if len(set(args.labels)) != len(args.labels):
        parser.error("Pass each run label once")
    root = scratch()
    runs = inside(root, root / "runs")
    report = results([read_json(inside(runs, stage(runs, label) / "raw.json")) for label in args.labels])
    if args.output:
        write_json(inside(runs, stage(runs, args.output).with_suffix(".json")), report)
    display(report)


if __name__ == "__main__":
    main()
