FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    adwaita-icon-theme dbus gnome-keyring grim imagemagick jq libfontconfig1 libfreetype6 libsecret-tools \
    openssh-client \
    libvulkan1 libwayland-client0 libxcb1 libxkbcommon0 libxkbcommon-x11-0 mesa-vulkan-drivers \
    fonts-inter fonts-jetbrains-mono procps python3-minimal sqlite3 sway wl-clipboard wtype \
    xdg-desktop-portal xdg-desktop-portal-gtk \
    && rm -rf /var/lib/apt/lists/*
