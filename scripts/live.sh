#!/usr/bin/env bash
# Runs the window in a container with a headless compositor; $HOME, the keyring and the desktop stay out of reach
set -euo pipefail
cd "$(dirname "$0")/.."
name=unidb-live
[ "${1:-}" = -s ] && { name=unidb-live-$2; shift 2; }
command=${1:-}; shift || true
shots=var/live/shots

sway() { docker exec "$name" swaymsg -q "$@"; }
move() { sway "seat - cursor set $1 $2"; sleep .08; }

case $command in
start) # [WIDTH HEIGHT]
    mkdir -p "$shots" var/live/home
    docker build -q -t unidb-live -f scripts/live.Dockerfile scripts >/dev/null 2>&1
    host_home=$HOME
    # Docker resolves paths on the host, not in the T3 Code box
    command -v pkg-config >/dev/null || host_home=$HOME/.local/share/t3-code/home
    # A debug build reads its icons from the registry of the machine that built it, here or in CI
    registry=.cargo/registry
    gpu=()
    docker run --rm -v /dev:/host:ro debian:trixie-slim test -e /host/dri/renderD128 && gpu=(--device /dev/dri)
    docker run -d --rm --init --name "$name" --network host "${gpu[@]}" --user "$(id -u):$(id -g)" \
        $(docker run --rm -v /dev:/host:ro debian:trixie-slim stat -c '--group-add %g' /host/dri/renderD128 2>/dev/null) \
        -v "$host_home${PWD#"$HOME"}:/unidb" -w /unidb/var/live --tmpfs "/run/user:mode=1777" \
        -v "$host_home/$registry:$HOME/$registry:ro" -v "$host_home/$registry:/home/runner/$registry:ro" \
        -e HOME=/unidb/var/live/home -e XDG_RUNTIME_DIR=/run/user/live -e WAYLAND_DISPLAY=wayland-1 \
        -e SWAYSOCK=/run/user/live/sway.sock -e WLR_BACKENDS=headless -e WLR_LIBINPUT_NO_DEVICES=1 \
        -e WLR_RENDER_DRM_DEVICE=/dev/dri/renderD128 \
        unidb-live sh -c '
            mkdir -m 700 -p /run/user/live
            printf "%s\n" "output HEADLESS-1 resolution '"${1:-1280}x${2:-800}"'" "default_border none" \
                "seat * hide_cursor 0" "xwayland disable" > /run/user/live/config
            exec sway -c /run/user/live/config 2>sway.log' >/dev/null
    for _ in $(seq 50); do docker exec "$name" swaymsg -t get_outputs >/dev/null 2>&1 && break; sleep .2; done
    # dbus refuses to start for a user without a passwd entry
    docker exec -u 0 "$name" sh -c "echo 'live:x:$(id -u):$(id -g)::/unidb/var/live/home:/bin/sh' >>/etc/passwd"
    docker exec -d "$name" python3 /unidb/scripts/live-pointer.py; sleep .5
    ;;
run) # ENV=VALUE... BINARY ARGS...
    docker exec -d "$name" sh -c 'exec env "$@" >>app.log 2>&1' sh "$@"; sleep 3 ;;
size) sway "output HEADLESS-1 resolution $1x$2"; sleep .5 ;;
move) move "$1" "$2" ;;
click) # X Y [1 left, 2 middle, 3 right]
    move "$1" "$2"; sway "seat - cursor press button${3:-1}"; sleep .04
    sway "seat - cursor release button${3:-1}"; sleep .3 ;;
double) move "$1" "$2"; for _ in 1 2; do sway "seat - cursor press button1"; sway "seat - cursor release button1"; done; sleep .3 ;;
drag) # X1 Y1 X2 Y2
    docker exec "$name" python3 /unidb/scripts/live-pointer.py "$@"; sleep .3 ;;
scroll) # up|down TIMES
    button=button5; [ "$1" = up ] && button=button4
    for _ in $(seq "$2"); do sway "seat - cursor press $button"; sway "seat - cursor release $button"; done; sleep .3 ;;
type) docker exec "$name" wtype -s 80 -d 8 "$1"; sleep .3 ;;
key) # ctrl shift p
    held=(); released=()
    for part in "$@"; do case $part in
        ctrl | shift | alt) held+=(-M "$part"); released+=(-m "$part") ;;
        *) held+=(-k "$part") ;;
    esac; done
    docker exec "$name" wtype -s 80 "${held[@]}" "${released[@]}"; sleep .3 ;;
shot) docker exec "$name" grim "/unidb/$shots/$1.png"; echo "$PWD/$shots/$1.png" ;;
stop) docker rm -f "$name" >/dev/null ;;
*) grep -E '^[a-z]+\)' "$0"; exit 2 ;;
esac
