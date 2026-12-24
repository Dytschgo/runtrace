"""Build and exercise ten faulty candidates against a local release fixture on Windows."""

import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request


FAULTS = {
    "exit-at-start": ("exited during verification", False),
    "panic-after-ready": ("during verification", None),
    "never-ready": ("did not become ready", None),
    "wrong-version": ("readiness reported", None),
    "hang-after-ready": ("stopped answering readiness", None),
    "exit-during-grace": ("during verification", None),
    "migration-failure": ("exited during verification", True),
    "truncated-download": ("published checksum", False),
    "health-500": ("did not become ready", None),
    "interrupt-updater": ("update was interrupted", True),
}
PORT = 4451
RELEASE_PORT = 4458
NOW = "2026-11-08T13:37:00Z"
VERSION = "99.0.0"
ASSET = "runtrace-x86_64-pc-windows-msvc.exe"
ROUTES = ("overview", "threads?limit=50", "quota/windows", "usage/tools")
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))
ENV = {key: value for key, value in os.environ.items() if not key.startswith(("RUNTRACE_", "T3UI_"))}
ENV["RUNTRACE_NOW"] = NOW
ENV["RUNTRACE_TEST_FIXTURES"] = "1"


class Release(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


def hash_file(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def read(route):
    with HTTP.open(f"http://127.0.0.1:{PORT}{route}", timeout=3) as response:
        return json.load(response)


def digests():
    return {
        route: hashlib.sha256(
            json.dumps(read(f"/api/v1/{route}"), sort_keys=True, separators=(",", ":")).encode()
        ).hexdigest()
        for route in ROUTES
    }


def ready(version, within=30):
    deadline = time.monotonic() + within
    while time.monotonic() < deadline:
        try:
            health = read("/health/ready")
        except OSError:
            time.sleep(0.2)
            continue
        if health["ready"] and health["version"] == version:
            return health
        time.sleep(0.2)
    raise AssertionError(f"Runtrace {version} did not become ready")


def build(root, candidate=False):
    args = ["cargo", "build", "-p", "runtrace"]
    env = ENV.copy()
    if candidate:
        args += ["--features", "update-test-fixtures"]
        env["RUNTRACE_TEST_UPDATE_VERSION"] = VERSION
    name = "candidate-template" if candidate else "previous"
    with (root / f"build-{name}.log").open("w") as log:
        subprocess.run(args, env=env, stdout=log, stderr=log, check=True)
    exe = root / f"{name}.exe"
    shutil.copy2(Path(env["CARGO_TARGET_DIR"]) / "debug/runtrace.exe", exe)
    return exe


def package_fault(template, root, fault):
    exe = root / f"{fault}.exe"
    shutil.copy2(template, exe)
    name = fault.encode("ascii")
    assert len(name) <= 32
    with exe.open("ab") as binary:
        binary.write(b"\nRUNTRACE_UPDATE_FIXTURE\0" + name.ljust(32, b"\0"))
    return exe


def local_release(directory, candidate, truncated):
    directory.mkdir()
    data = directory / ASSET
    if truncated:
        with candidate.open("rb") as source:
            data.write_bytes(source.read(128))
    else:
        shutil.copy2(candidate, data)
    (directory / "SHA256SUMS").write_text(f"{hash_file(candidate)}  {ASSET}\n")
    base = f"http://127.0.0.1:{RELEASE_PORT}"
    endpoint = directory / "repos/neutral/fixture/releases/latest"
    endpoint.parent.mkdir(parents=True)
    endpoint.write_text(json.dumps({
        "tag_name": f"v{VERSION}",
        "assets": [
            {"name": name, "browser_download_url": f"{base}/{name}"}
            for name in [ASSET, "SHA256SUMS"]
        ],
    }))
    handler = functools.partial(Release, directory=directory)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", RELEASE_PORT), handler)
    worker = threading.Thread(target=server.serve_forever)
    worker.start()
    return server, worker


def prepare_install(root, old, grace=4):
    root.mkdir()
    for directory in ["bin", "data", "config"]:
        (root / directory).mkdir()
    exe = root / "bin/runtrace.exe"
    shutil.copy2(old, exe)
    shutil.copy2("scripts/start.ps1", root / "start.ps1")
    settings = root / "config/default.toml"
    config = Path("config/default.toml").read_text()
    for original, replacement in [
        ("port = 4310", f"port = {PORT}"),
        ("./data/t3-usage.duckdb", (root / "data/fixture.duckdb").as_posix()),
        ("./data/archive", (root / "archive").as_posix()),
        ('sqlite_path = ""', f'sqlite_path = "{(root / "absent.sqlite").as_posix()}"'),
        ("collect_on_serve = true", "collect_on_serve = false"),
        ("checks = true", "checks = false"),
        ("notifications = true", "notifications = false"),
    ]:
        assert original in config, original
        config = config.replace(original, replacement)
    config += (
        '\n[update]\ncheck = false\nrepo = "neutral/fixture"\n'
        f'api_base = "http://127.0.0.1:{RELEASE_PORT}"\n'
        "health_startup_seconds = 20\n"
        f"health_grace_seconds = {grace}\n"
    )
    settings.write_text(config)
    return exe, settings


def command(root, program, settings, name, *args, expect=0):
    output = root / f"{name}.log"
    with output.open("w") as log:
        cmd = [program, *args, "--config", settings]
        code = subprocess.run(cmd, env=ENV, stdout=log, stderr=log, timeout=240).returncode
    result = output.read_text()
    assert (code == 0) == (expect == 0), (name, code, result)
    return result


def qualify(root, old, candidate, old_version, fault, seed):
    exe, settings = prepare_install(root, old, 30 if fault == "interrupt-updater" else 4)
    shutil.copy2(seed, root / "data/fixture.duckdb")
    seed_wal = seed.with_suffix(".duckdb.wal")
    if seed_wal.is_file():
        shutil.copy2(seed_wal, root / "data/fixture.duckdb.wal")

    def cli(name, *args, program=exe, expect=0):
        return command(root, program, settings, name, *args, expect=expect)

    with socket.socket() as unused:
        unused.bind(("127.0.0.1", PORT))
    server, worker = local_release(root / "release", candidate, fault == "truncated-download")
    try:
        cli("compact", "archive", "compact")
        stats = json.loads(cli("storage", "storage", "stats"))
        assert stats["cold_segments"] > 0, stats
        cli("start", "start")
        before = ready(old_version)
        before_data = digests()
        old_hash = hash_file(old)
        began = time.monotonic()
        if fault == "interrupt-updater":
            with (root / "update.log").open("w") as log:
                update = subprocess.Popen(
                    [exe, "update", "--yes", "--config", settings],
                    env=ENV,
                    stdout=log,
                    stderr=log,
                )
                try:
                    ready(VERSION, within=60)
                    assert exe.with_suffix(".update.json").is_file()
                    assert update.poll() is None, "The updater finished before the interruption"
                    update.kill()
                    update.wait(timeout=10)
                    assert before_data != digests(), "The interrupted candidate did not change logical data"
                finally:
                    if update.poll() is None:
                        update.kill()
                        update.wait(timeout=10)
            with (root / "recover.log").open("w") as log:
                subprocess.run(
                    ["powershell.exe", "-NoProfile", "-NonInteractive", "-File", root / "start.ps1"],
                    env=ENV, stdout=log, stderr=log, check=True, timeout=240,
                )
        else:
            cli("update", "update", "--yes", expect=1)
        after = ready(old_version)
        final_data = digests()
        assert before_data == final_data, (before_data, final_data)
        assert hash_file(exe) == old_hash, "The previous executable was not restored"
        assert ready(old_version)["pid"] == after["pid"], "The restored process did not remain up"
        status = json.loads(cli("status", "status", "--json"))
        report = status["update"]
        assert read("/api/v1/update")["installation"] == report
        assert report["pending"] is None, report
        outcome = report["last"]
        reason, db_restored = FAULTS[fault]
        assert reason in outcome["reason"], outcome
        assert outcome["state"] == ("rejected" if fault == "truncated-download" else "rolled_back"), outcome
        assert outcome["target"] == VERSION and outcome["previous"] == old_version, outcome
        if db_restored is not None:
            assert outcome["database_restored"] == db_restored, outcome
        if fault == "truncated-download":
            assert before["pid"] == after["pid"], "Checksum rejection restarted the original"
        else:
            assert before["pid"] != after["pid"], "The original was never restarted"
        return {
            "passed": True,
            "seconds": round(time.monotonic() - began, 3),
            "candidate_sha256": hash_file(candidate),
            "api_digests": final_data,
            "outcome": outcome,
        }
    finally:
        try:
            cli("stop", "stop", program=old)
        finally:
            server.shutdown()
            server.server_close()
            worker.join(timeout=5)


def main():
    scratch = Path(r"D:\Scratch\Runtrace\hcd-updater").resolve()
    assert os.name == "nt" and Path(os.environ["TMP"]).resolve() == scratch / "tmp"
    assert Path(os.environ["CARGO_TARGET_DIR"]).resolve().parent == scratch
    assert Path(os.environ["CARGO_HOME"]).resolve() == scratch / "cargo-home"
    with tempfile.TemporaryDirectory(prefix="qualification-", dir=scratch) as run:
        return run_cases(Path(run))


def run_cases(root):
    print(json.dumps({"raw_output": str(root)}), flush=True)
    old = build(root)
    old_version = subprocess.check_output([old, "--version"], env=ENV, text=True).split()[-1]
    template = build(root, candidate=True)
    seed_root = root / "seed"
    seed_exe, seed_settings = prepare_install(seed_root, package_fault(template, root, "seed"))
    command(seed_root, seed_exe, seed_settings, "fixture", "fixture", "--now", NOW)
    seed = seed_root / "data/fixture.duckdb"
    attempts = []
    hashes = set()
    for fault in FAULTS:
        try:
            candidate = package_fault(template, root, fault)
            digest = hash_file(candidate)
            assert digest not in hashes, "The fault build is identical to another candidate"
            hashes.add(digest)
            attempt = qualify(root / fault, old, candidate, old_version, fault, seed)
        except (AssertionError, OSError, subprocess.SubprocessError, ValueError, KeyError) as error:
            attempt = {"passed": False, "error": str(error)}
        attempt["fault"] = fault
        attempts.append(attempt)
        print(json.dumps(attempt), flush=True)
        passed = sum(case["passed"] for case in attempts)
        totals = {"passed": passed, "attempted": len(attempts), "score": f"{passed}/10", "attempts": attempts}
        (root / "results.json").write_text(json.dumps(totals, indent=2) + "\n")
    print(json.dumps(totals), flush=True)
    return 0 if totals["passed"] == len(FAULTS) else 1


if __name__ == "__main__":
    raise SystemExit(main())
