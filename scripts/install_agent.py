"""Install or update Runtrace Agent under the current Linux or macOS account."""
import argparse
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys


def install(binary, pairing):
    mac = sys.platform == "darwin"
    if not mac and not sys.platform.startswith("linux"):
        raise SystemExit("On Windows double-click runtrace-agent.exe beside agent.toml")
    home = Path.home()
    root = home / ("Library/Application Support/RuntraceAgent" if mac else ".local/share/runtrace-agent")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    config = root / "agent.toml"
    target = root / "runtrace-agent"
    if not config.exists():
        if not pairing:
            raise SystemExit("Provide agent.toml for the first installation")
        with config.open("xb") as out:
            out.write(pairing.read_bytes())
    elif pairing and config.read_bytes() != pairing.read_bytes():
        raise SystemExit("A different pairing already exists")
    staged = root / "runtrace-agent.new"
    shutil.copyfile(binary, staged)
    staged.chmod(0o700)
    staged.replace(target)
    if mac:
        job = home / "Library/LaunchAgents/ch.runtrace.agent.plist"
        job.parent.mkdir(parents=True, exist_ok=True)
        job.write_bytes(plistlib.dumps(dict(Label="ch.runtrace.agent", RunAtLoad=True,
                                            KeepAlive=True, ThrottleInterval=30,
                                            ProgramArguments=[str(target), "--run", str(config)])))
        domain = f"gui/{os.getuid()}"
        subprocess.run(["launchctl", "bootout", domain + "/ch.runtrace.agent"], check=False,
                       stderr=subprocess.DEVNULL)
        subprocess.run(["launchctl", "bootstrap", domain, job], check=True)
    else:
        job = home / ".config/systemd/user/runtrace-agent.service"
        job.parent.mkdir(parents=True, exist_ok=True)
        job.write_text("""[Unit]
Description=Runtrace Agent
[Service]
ExecStart="%h/.local/share/runtrace-agent/runtrace-agent" --run "%h/.local/share/runtrace-agent/agent.toml"
Restart=on-failure
RestartSec=30
UMask=0077
[Install]
WantedBy=default.target
""", encoding="utf-8")
        for args in [["daemon-reload"], ["enable", job.name], ["restart", job.name]]:
            subprocess.run(["systemctl", "--user", *args], check=True)
    print(f"Check sync status in {root / 'agent.status'}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("pairing", type=Path, nargs="?")
    args = parser.parse_args()
    os.umask(0o077)
    install(args.binary, args.pairing)
