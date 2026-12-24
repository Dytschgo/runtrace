"""Prepare a private pairing folder. Never print credentials or edit a live hub."""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
from urllib.parse import urlsplit


def pair(name, url, folder):
    origin = urlsplit(url)
    if not re.fullmatch("[a-z0-9][a-z0-9-]{0,31}", name):
        raise ValueError("Use a short lowercase machine ID with digits or dashes")
    if (origin.scheme != "https" or not origin.hostname or origin.username is not None
            or origin.path not in ("", "/") or origin.query or origin.fragment):
        raise ValueError("Expected an HTTPS origin")
    folder.mkdir(mode=0o700)
    credential = f'name = "{name}"\ntoken = "{secrets.token_hex(32)}"\n'
    (folder / "hub.toml").write_text("[[sync.agents]]\n" + credential, encoding="utf-8")
    (folder / "agent.toml").write_text(
        credential + f'display_name = "{name}"\nurl = {json.dumps(url.rstrip("/"))}\n'
        'policy = "redacted_only"\nexclude_projects = []\n', encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("name")
    parser.add_argument("url")
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    pair(args.name, args.url, args.folder)
    print("Append hub.toml to the private hub configuration. Give only agent.toml to the device.")
