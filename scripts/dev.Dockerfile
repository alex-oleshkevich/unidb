FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential ca-certificates clang cmake git openssh-client pkg-config procps python3 \
    libdbus-1-dev libfontconfig-dev libfreetype-dev libssl-dev libwayland-dev \
    libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    && rm -rf /var/lib/apt/lists/*
# ssh refuses to start for a user without a passwd entry
ARG USER_ID=1000
RUN useradd --create-home --uid "$USER_ID" dev
