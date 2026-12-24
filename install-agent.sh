#!/bin/sh
# Connects this macOS or Linux computer to a Runtrace hub, or updates its agent. `runtrace device add <name>` on the hub
# prints the whole command, with the code:
#   curl -fsSL https://github.com/Dytschgo/runtrace/releases/latest/download/install-agent.sh | sh -s -- <code>
# Without a code it updates an agent that is already connected. No administrator rights are used.
set -eu
repo="Dytschgo/runtrace"
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=aarch64-apple-darwin ;;
  Darwin-x86_64) target=x86_64-apple-darwin ;;
  Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
  *) echo "The Runtrace agent has no release for $(uname -s) $(uname -m) yet. Build it from source: https://github.com/$repo" >&2; exit 1 ;;
esac
asset="runtrace-agent-$target"
# RUNTRACE_RELEASE_BASE exists for testing and nightly builds.
base="${RUNTRACE_RELEASE_BASE:-https://github.com/$repo/releases/latest/download}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
echo "Downloading the Runtrace agent..."
curl -fsSL -o "$tmp/$asset" "$base/$asset"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"
want="$(grep " \*\{0,1\}$asset\$" "$tmp/SHA256SUMS" | head -n1 | cut -d' ' -f1)"
if command -v sha256sum >/dev/null 2>&1; then got="$(sha256sum "$tmp/$asset" | cut -d' ' -f1)"; else got="$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)"; fi
if [ -z "$want" ] || [ "$got" != "$want" ]; then echo "The download does not match its published checksum. Nothing was installed." >&2; exit 1; fi
chmod 700 "$tmp/$asset"
"$tmp/$asset" connect "$@"
