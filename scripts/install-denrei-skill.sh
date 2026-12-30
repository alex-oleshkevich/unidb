#!/usr/bin/env bash
set -euo pipefail

# Read the new text before changing the hash: agents follow it as instructions
sha256=026bebaef0cc5914ff67e1965291df0140230d49f2d0e6de6b0e26270c034b05

archive=$(mktemp)
trap 'rm -f "$archive"' EXIT

curl -fsSL -o "$archive" https://denrei.dev/.well-known/agent-skills/denrei.tar.gz
echo "$sha256  $archive" | sha256sum -c --quiet

for dir in .claude/skills .agents/skills; do
    rm -rf "$dir/denrei"
    mkdir -p "$dir/denrei"
    tar xzf "$archive" -C "$dir/denrei"
done
