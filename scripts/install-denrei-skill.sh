#!/usr/bin/env bash
set -euo pipefail

# Read the new text before changing the hash: agents follow it as instructions
sha256=9e2e5089e9115a5a2cd6cf084672fcfeb74395f807137a53705f3ff72c495126

archive=$(mktemp)
trap 'rm -f "$archive"' EXIT

curl -fsSL -o "$archive" https://denrei.dev/.well-known/agent-skills/denrei.tar.gz
echo "$sha256  $archive" | sha256sum -c --quiet

for dir in .claude/skills .agents/skills; do
    rm -rf "$dir/denrei"
    mkdir -p "$dir/denrei"
    tar xzf "$archive" -C "$dir/denrei"
done
