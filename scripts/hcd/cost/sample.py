"""Draw a repeatable, uniform 50-turn sample for independent arithmetic review."""

import random
import re
from datetime import datetime, timezone
from decimal import Decimal, ROUND_HALF_UP

from api import arguments, get, write

SAMPLE_SIZE = 50
PAGE_SIZE = 20_000
FIELDS = (
    "model", "resolved_model", "provider", "usage_source", "input_tokens", "cached_input_tokens",
    "cache_write_tokens", "output_tokens", "reasoning_tokens", "total_tokens", "price_tier",
    "price_tier_is_estimated", "request_reconciliation", "request_pricing_used",
    "cache_write_ttl_minutes", "cache_write_ttl_is_estimated",
    "cost_status", "cost_usd", "cost_input_usd", "cost_cached_input_usd", "cost_cache_write_usd",
    "cost_output_usd", "cost_reasoning_usd",
)

def validate_request(request: dict, prices: dict) -> int:
    model = re.sub(r"-(minimal|low|medium|high|xhigh|max|none)$", "", request["model"].strip().lower())
    model = re.sub(r"-(20[0-9]{2}-[0-9]{2}-[0-9]{2}|20[0-9]{6})$", "", model)
    date = datetime.fromisoformat(request["at"]).astimezone(timezone.utc).date().isoformat()
    row = max(
        (row for row in prices.values()
         if (model == row["model"] or model in row.get("aliases", [])) and row["effective_from"] <= date),
        key=lambda row: row["effective_from"],
    )
    if row.get("effective_until") and date >= row["effective_until"]:
        raise ValueError("Request price row has expired")
    threshold = row.get("long_context", {}).get("min_input_tokens")
    gross = request["input_tokens"]
    long = threshold is not None and gross >= threshold
    if request["price_tier"] != ("long" if long else "standard"):
        raise ValueError("Request tier differs from catalog tier")
    rates = (row["long_context"] if long else row)["usd_per_million"]
    reads, writes = request["cached_input_tokens"], request["cache_write_tokens"]
    reasoning = request["reasoning_tokens"]
    hour = request["priced_cache_write_1h_tokens"]

    def units(tokens, category):
        return int(tokens * Decimal(str(rates[category])) * 10 ** 4) if tokens else 0

    expected = [
        units(gross - reads - writes, "input"),
        units(reads, "cache_read"),
        units(writes - hour, "cache_write") + units(hour, "long_cache_write"),
        units(request["output_tokens"] - reasoning, "output"),
        units(reasoning, "output"),
    ]
    if expected != request["cost_units"]:
        raise ValueError("Request component costs differ from catalog arithmetic")
    return sum(expected)

def aggregate_cost(turn: dict) -> Decimal:
    row = turn["price_row"]
    rates = row["usd_per_million"]
    reads = turn["cached_input_tokens"] or 0
    writes = turn["cache_write_tokens"] or 0
    ttl = turn["cache_write_ttl_minutes"]
    counts = {
        "input": turn["input_tokens"] - reads - writes,
        "cache_read": reads,
        "long_cache_write" if ttl == 60 else "cache_write": writes,
        "output": turn["output_tokens"],
    }
    return sum((Decimal(str(rates[key])) * count for key, count in counts.items() if count),
               Decimal(0)) / 10 ** 6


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
            record["record_id"] = row["id"]
            record["price_row"] = prices.get((turn["price_model"], turn["price_effective_from"]))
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
    cents = Decimal("0.01")
    request_count = 0
    for turn in sample:
        turn["requests"] = get(args.base, "cost/requests", id=turn.pop("record_id"))["data"]
        if turn["request_pricing_used"]:
            if not turn["requests"]:
                raise ValueError("Reconciled turn has no request rows")
            for key in ("input_tokens", "cached_input_tokens", "cache_write_tokens", "output_tokens", "reasoning_tokens"):
                if sum(request[key] for request in turn["requests"]) != (turn[key] or 0):
                    raise ValueError(f"Request {key} does not reconcile")
            units = sum(validate_request(request, prices) for request in turn["requests"])
            expected = Decimal(units) / 10 ** 10
            request_count += 1
        else:
            expected = aggregate_cost(turn)
        turn_cost = Decimal(str(turn["cost_usd"])).quantize(cents, rounding=ROUND_HALF_UP)
        if expected.quantize(cents, rounding=ROUND_HALF_UP) != turn_cost:
            raise ValueError("Catalog arithmetic does not match the turn price")
    write(args.out, {
        "seed": args.seed, "priced_population": seen, "price_version": catalog["version"],
        "currency": catalog["currency"], "audited_to_cent": len(sample),
        "request_priced_sample": request_count, "sample": sample,
    })


if __name__ == "__main__":
    main()
