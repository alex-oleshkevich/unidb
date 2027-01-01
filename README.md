<img src="assets/icon.svg" width="64" height="64" alt="">

# unidb

A desktop client for PostgreSQL, MySQL/MariaDB and SQLite, written in Rust with GPUI.

Projects are folders. Each project keeps its connections, SQL files and query tabs, and each connection can be read-only.

![unidb showing the orders table with its database tree and filter](assets/screenshot.png)

The screenshot is the design mockup in `docs/mockups/index.html`, not a running build. The current version and what changed in it are on the [releases page](https://github.com/alex-oleshkevich/unidb/releases); the version itself is in `Cargo.toml`. What is planned next is in [docs/features.md](docs/features.md).

## Features

- One window per project, with databases of any supported engine side by side.
- Read-only connections. Staging and production start read-only, local ones can write.
- Passwords in the system keyring, never in a file.
- Tables open in pages of 500 rows.
- `WHERE` and `ORDER BY` fields with completion of columns, operators and enum values.
- A side panel with the selected value (up to 8 MiB), its row and the related rows.
- SSH tunnels through your own `ssh`: its config, agent, known hosts and jump hosts.
- SQLite files on a server: read live through its `python3`, or downloaded as a copy.


## Requirements

- Linux with Wayland. X11 is not supported. Release archives also exist for macOS on Apple silicon (aarch64): they are built and tested on each release, but not yet run live.
- Rust 1.100.0, installed by `rustup` from `rust-toolchain.toml`.
- [`just`](https://github.com/casey/just) to run the project recipes.
- OpenSSH 8.5 or later for connections through SSH.
- A system keyring (GNOME Keyring, KWallet or similar).

## Build and run

```sh
just build            # debug build
just run              # run the app
just build --release  # release build, for frame times
```

Run `just` alone to list all recipes. Tests run with `just test`.

## Layout

- `src/`: the app.
- `tests/`: integration tests.
- `docs/plan.md`: design decisions and how read-only works for each engine.
- `docs/mockups/index.html`: the interactive UI spec. Serve it with `just mockup`.

## Contributing

Work goes through a pull request into `master`. Each PR title starts with the issue key, for example `UNI-5 Browse a table page by page`.
