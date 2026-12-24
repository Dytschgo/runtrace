"""Exercise pairing, login files and updates without registering a real service."""
import os
from pathlib import Path
import plistlib
import tempfile
import tomllib
from unittest.mock import patch

import install_agent
import pair_agent


def check(home, platform):
    root = home / "private"
    pair_agent.pair("local", "https://hub.example:12345", root)
    config = root / "agent.toml"
    agent = tomllib.loads(config.read_text())
    hub = tomllib.loads((root / "hub.toml").read_text())["sync"]["agents"][0]
    assert hub["name"] == agent["name"] == "local"
    assert hub["token"] == agent["token"] and len(hub["token"]) == 64
    if os.name != "nt":
        assert config.stat().st_mode & 0o077 == 0
    binary = home / "agent"
    binary.write_bytes(b"one")
    with (patch.object(install_agent.sys, "platform", platform),
          patch.object(Path, "home", return_value=home),
          patch.object(install_agent.os, "getuid", return_value=501, create=True),
          patch.object(install_agent.subprocess, "run") as run):
        install_agent.install(binary, config)
        binary.write_bytes(b"two")
        install_agent.install(binary, None)
        if platform == "darwin":
            plist = plistlib.loads((home / "Library/LaunchAgents/ch.runtrace.agent.plist").read_bytes())
            assert plist["RunAtLoad"] and plist["KeepAlive"]
            target, mode, cfg = plist["ProgramArguments"]
            assert mode == "--run" and Path(cfg).read_bytes() == config.read_bytes()
            assert Path(target).read_bytes() == b"two"
            assert run.call_args.args[0][:2] == ["launchctl", "bootstrap"]
        else:
            unit = (home / ".config/systemd/user/runtrace-agent.service").read_text()
            assert "WantedBy=default.target" in unit and "Restart=on-failure" in unit
            assert run.call_args.args[0] == ["systemctl", "--user", "restart", "runtrace-agent.service"]
            app = home / ".local/share/runtrace-agent"
            assert (app / "runtrace-agent").read_bytes() == b"two"
            assert (app / "agent.toml").read_bytes() == config.read_bytes()


if __name__ == "__main__":
    os.umask(0o077)
    for system in ("linux", "darwin"):
        with tempfile.TemporaryDirectory(prefix="agent install ") as directory:
            check(Path(directory), system)
    print("PASS pairing permissions, mocked Linux and macOS login and upgrade")
