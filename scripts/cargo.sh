#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if command -v pkg-config >/dev/null; then
    exec cargo "$@"
fi

# The T3 Code box has no GUI libraries, and docker resolves paths on the host, not in the box
host_home=$HOME/.local/share/t3-code/home
docker image inspect unidb-dev >/dev/null 2>&1 || docker build -q -t unidb-dev -f scripts/dev.Dockerfile scripts >/dev/null

mounts=()
for dir in "$HOME/.cargo" "$HOME/.rustup" "$PWD"; do
    mounts+=(-v "$host_home${dir#"$HOME"}:$dir")
done
exec docker run --rm --init --network host --user "$(id -u):$(id -g)" \
    "${mounts[@]}" -w "$PWD" -e HOME -e "PATH=$HOME/.cargo/bin:/usr/bin:/bin" \
    -e UNIDB_TEST_POSTGRES -e UNIDB_TEST_MYSQL unidb-dev cargo "$@"
