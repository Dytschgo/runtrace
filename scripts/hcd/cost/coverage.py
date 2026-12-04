"""Measure M7 coverage over all model-turn records."""

from api import arguments, get, write


def main() -> None:
    args = arguments(__doc__).parse_args()
    counts = dict.fromkeys(
        ("priced", "local", "estimated_tier", "estimated_cache_ttl",
         "unpriced_model", "unknown_model", "no_usage"), 0
    )
    reconciled = unreconciled = 0
    for row in get(args.base, "cost/coverage")["data"]:
        counts[row["cost_status"]] = row["count"]
        reconciled += row["reconciled"]
        unreconciled += row["unreconciled"]
    total = sum(counts.values())
    covered = counts["priced"] + counts["local"]
    write(args.out, {
        "model_turns": total,
        "priced_or_local_turns": covered,
        "coverage": covered / total if total else None,
        "by_status": counts,
        "request_reconciliation": {
            "reconciled": reconciled,
            "unreconciled": unreconciled,
            "unavailable": total - reconciled - unreconciled,
            "rate_among_turns_with_rows": (
                reconciled / (reconciled + unreconciled) if reconciled + unreconciled else None
            ),
        },
    })


if __name__ == "__main__":
    main()
