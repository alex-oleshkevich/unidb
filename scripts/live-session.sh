#!/bin/sh
printf '\n' | gnome-keyring-daemon --unlock --components=secrets >/dev/null
export XDG_CURRENT_DESKTOP=sway GTK_A11Y=none
mkdir -p $HOME/.config/xdg-desktop-portal
printf '[preferred]\ndefault=gtk\n' > $HOME/.config/xdg-desktop-portal/portals.conf
dbus-update-activation-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_RUNTIME_DIR HOME
exec "$BIN" "$@"
