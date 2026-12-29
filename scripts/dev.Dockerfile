FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates clang cmake git pkg-config python3 \
    libdbus-1-dev libfontconfig-dev libfreetype-dev libssl-dev libwayland-dev \
    libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    && rm -rf /var/lib/apt/lists/*
