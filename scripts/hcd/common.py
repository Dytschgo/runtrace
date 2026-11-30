"""Isolation and file conventions shared by the scale harness commands."""

import datetime as dt
import json
import os
from pathlib import Path
import re


INSTANCE = "synthetic"
POLL_SECONDS = 5
WINDOW_DAYS = 30
CONTENT_DAYS = 90
MEMORY_MB = 2048  # config/default.toml
ZSTD_LEVEL = 8
REPOSITORY = Path(__file__).resolve().parents[2]
SOURCE = Path("profile/.t3/userdata/statev2.sqlite")
RUN_PORTS = (*range(4410, 4420), *range(4480, 4490), *range(4495, 4500))


def scratch():
    base = Path("D:/Scratch/Runtrace")
    temp = Path(os.environ.get("TMP", "."))
    root = temp.parent
    if (root.parent != base or temp.name != "tmp" or root.resolve() != root
            or temp.resolve() != temp or not re.fullmatch(r"hcd-perf[\w-]*", root.name)):
        raise RuntimeError("Dot-source scripts/scratch-env.ps1 with an hcd-perf task name first")
    return root


def inside(root, path):
    path = Path(path).absolute()
    if not path.is_relative_to(root) or not path.resolve().is_relative_to(root):
        raise ValueError(f"Path must stay inside {root}: {path}")
    return path


def stage(root, label):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", label):
        raise ValueError("Use letters, numbers, hyphens or underscores for the run label")
    return inside(root, root / label)


def store_path(root, threads):
    return inside(root, root / ("store10m" if threads == 100_000 else f"store-{threads}"))


def executable(root, path):
    path = path or Path(os.environ["CARGO_TARGET_DIR"]) / "release/runtrace.exe"
    return inside(root, path).resolve(strict=True)


def iso(at):
    return at.astimezone(dt.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


def utcnow():
    return dt.datetime.now(dt.timezone.utc)


def write_json(path, value):
    pending = path.with_suffix(path.suffix + ".tmp")
    pending.write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")
    pending.replace(path)


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def config(directory, port, collect):
    if port not in RUN_PORTS:
        raise ValueError("Use a dedicated harness port in 4410-4419, 4480-4489 or 4495-4499")
    # TOML basic strings accept JSON's escaping for these paths.
    def setting(name):
        return json.dumps((directory / name).as_posix(), ensure_ascii=False)

    path = directory / "runtrace.toml"
    path.write_text(f"""[server]
host = "127.0.0.1"
port = {port}
[dashboard]
assets_path = ""
[storage]
duckdb_path = {setting('synthetic.duckdb')}
archive_path = {setting('archive')}
hot_retention_days = {WINDOW_DAYS}
content_retention_days = {CONTENT_DAYS}
zstd_level = {ZSTD_LEVEL}
memory_limit_mb = {MEMORY_MB}
[capture]
default_policy = "redacted_only"
store_stream_chunks = false
[source]
instance_id = "{INSTANCE}"
display_name = "Synthetic workstation"
sqlite_path = {setting(SOURCE)}
poll_seconds = {POLL_SECONDS}
collect_on_serve = {str(collect).lower()}
[source.background]
enabled = false
[update]
check = false
[quota]
checks = false
notifications = false
""", encoding="utf-8")
    return path


def isolated_env(directory):
    env = {key: value for key, value in os.environ.items()
           if not key.upper().startswith(("RUNTRACE_", "T3UI_"))}
    profile = directory / "profile"
    profile.mkdir(exist_ok=True)
    # Quota and request billing read separate agent-log roots on Windows.
    return dict(env, RUNTRACE_HOME=str(profile), USERPROFILE=str(profile), HOME=str(profile),
                RUNTRACE_TEST_FIXTURES="1", RUNTRACE_REQUEST_USAGE_ROOT=str(profile))


def sql_string(value):
    return "'" + str(value).replace("'", "''") + "'"
