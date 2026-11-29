"""Measure M7 coverage over all model-turn records."""

from api import arguments, get, write


def main() -> None:
    args = arguments(__doc__).parse_args()
    counts = dict.fromkeys(("priced", "local", "unpriced_model", "unknown_model", "no_usage"), 0)
    for row in get(args.base, "cost/coverage")["data"]:
        counts[row["cost_status"]] = row["count"]
    total = sum(counts.values())
    covered = counts["priced"] + counts["local"]
    write(args.out, {
        "model_turns": total,
        "priced_or_local_turns": covered,
        "coverage": covered / total if total else None,
        "by_status": counts,
    })


if __name__ == "__main__":
    main()
