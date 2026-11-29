"""Read local Runtrace API responses without a system proxy."""

import argparse
import json
from pathlib import Path
from urllib.parse import urlencode, urlsplit
from urllib.request import ProxyHandler, build_opener


def arguments(description: str) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--base", default="http://127.0.0.1:4460", help="Loopback Runtrace URL")
    parser.add_argument("--out", type=Path, required=True, help="Output JSON file")
    return parser


def get(base: str, route: str, **query: object) -> dict:
    url = urlsplit(base)
    if url.scheme != "http" or url.hostname not in ("127.0.0.1", "::1", "localhost"):
        raise ValueError("Use a loopback Runtrace URL")
    if url.username or url.password or url.path not in ("", "/") or url.query or url.fragment:
        raise ValueError("Pass the service origin, without a path or credentials")
    opener = build_opener(ProxyHandler({}))
    with opener.open(f"{base.rstrip('/')}/api/v1/{route}?{urlencode(query)}", timeout=120) as response:
        return json.load(response)


def write(path: Path, result: dict) -> None:
    path.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n", encoding="utf-8")
