"""Draw a repeatable, uniform 50-turn sample for independent arithmetic review."""

import random

from api import arguments, get, write

SAMPLE_SIZE = 50
PAGE_SIZE = 20_000
FIELDS = (
    "model", "resolved_model", "provider", "usage_source", "input_tokens", "cached_input_tokens",
    "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens", "price_tier",
    "price_tier_is_estimated",
    "cost_status", "cost_usd", "cost_input_usd", "cost_cached_input_usd", "cost_cache_write_usd",
    "cost_output_usd", "cost_reasoning_usd",
)


def main() -> None:
    parser = arguments(__doc__)
    parser.add_argument("--seed", type=int, default=7)
    args = parser.parse_args()
    catalog = get(args.base, "cost/prices")
    prices = {(row["model"], row["effective_from"]): row for row in catalog["rates"]}
    rng = random.Random(args.seed)
    sample = []
    seen = 0
    offset = 0
    while True:
        rows = get(args.base, "model-turns", limit=PAGE_SIZE, offset=offset, shape="lean")["data"]
        for row in rows:
            turn = row["data"]
            if turn["cost_status"] != "priced":
                continue
            seen += 1
            position = seen - 1 if seen <= SAMPLE_SIZE else rng.randrange(seen)
            if position >= SAMPLE_SIZE:
                continue
            if turn["price_version"] != catalog["version"]:
                raise ValueError("Price catalog changed during sampling")
            record = {key: turn.get(key) for key in FIELDS}
            record["occurred_at"] = row["occurred_at"]
            record["price_row"] = prices[turn["price_model"], turn["price_effective_from"]]
            if seen <= SAMPLE_SIZE:
                sample.append(record)
            else:
                sample[position] = record
        if len(rows) < PAGE_SIZE:
            break
        offset += PAGE_SIZE
    if len(sample) < SAMPLE_SIZE:
        raise ValueError(f"Need {SAMPLE_SIZE} priced model turns, found {seen}")
    expected = next((row["count"] for row in get(args.base, "cost/coverage")["data"]
                     if row["cost_status"] == "priced"), 0)
    if seen != expected:
        raise ValueError(f"Model turn coverage changed while paging ({seen} vs {expected})")
    write(args.out, {
        "seed": args.seed, "priced_population": seen, "price_version": catalog["version"],
        "currency": catalog["currency"], "sample": sample,
    })


if __name__ == "__main__":
    main()
