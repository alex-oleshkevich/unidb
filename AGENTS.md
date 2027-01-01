# unidb

A desktop client for PostgreSQL, MySQL/MariaDB and SQLite in Rust on GPUI and gpui-kit, in the
spirit of Zed: projects as folders, SQL tabs, tables, read-only connections, SSH tunnels, secrets
in the system keyring, a read-only assistant. Linux is Wayland only.

Read the document for the area you touch before changing anything:

| Document | Holds |
| --- | --- |
| `docs/plan.md` | decisions, how read-only works per engine, the order of the stages, what is still unverified |
| `docs/features.md` | features by stage, each linked to its screen |
| `docs/mockups/index.html` | the interactive UI spec; the `mockup` skill says how to change and verify it |
| `docs/grilling.md` | why the decisions are what they are |
| `.impeccable.md` | design context shared with `rest-client`, `rever` and `debil` |

Skills for the rest: `testing` for tests, `locks` for shared files, `logging` for log lines,
`window-management` for windows, `mockup` for the UI spec, `work-in-team` before handing work to
workers, `live-run` for running and dogfooding the app, `tokio-patterns` for async code,
`rust-review` and `sharp-edges` for security reviews.

**Load the `karpathy-guidelines` and `code-style` skills before any code change, and follow the
`work-loop` skill for every task**, also to brief a review, to review and to fix a finding: a fix
removes the cause and every neighbour of the finding, not the one case in it. UI work also loads
`ui-rules`, `gpui-kit` and `gpui-kit-design-guides`.

## Task tracking

Track all work in Denrei, project `UNI`, with the `denrei` MCP tools and the `denrei` skill: no
markdown task lists. `docs/plan.md` and `docs/features.md` say what the product does; Denrei says
what is being done. Record a decision that later work must respect with `memory_record`, and read
`memory_list UNI` when context is missing. The API key stays in your own agent config, never in
this public repository.

## Before writing code

Search in this order and stop at the first hit:

1. **This repo.**
2. **`rever-ui`** (git, pinned): title and status bars, buttons, docks, menus, palette, pickers,
   tree, theme tokens.
3. **`~/workspace/rest-client`**, the closest app on the same stack: completion popup and
   `CompletionProvider` adapters, tab strip, fuzzy pickers, settings window, keymap, keychain,
   history. Copy what fits and cut what unidb does not need; never edit that repo from here.
4. **std, gpui-kit and the crates already in `Cargo.toml`.**
5. **A popular, maintained, secure crate**, in preference to code of our own. Read its source for the
   edge cases we rely on, then add it to the crates row in `docs/plan.md`.
6. **Only then write new code**, and only where no crate fits. `docs/plan.md` says why for the
   parts written by hand.

`gpui-kit` stays at the exact version `rever-ui` uses: two copies of GPUI break the types.

**Skills install for this project only**, through `apm`: pin them in `apm.yml` or vendor them into
`.apm/skills/`, then run `just install-skills`. `.claude/skills` and `.agents/skills` are
generated; edit the sources. Only `denrei` comes from outside `apm`: the same recipe runs
`scripts/install-denrei-skill.sh`, which pins its archive by SHA-256. Read a new archive before you
change that hash.

## Pull requests and releases

- Work on a `t3/<name>` branch off `master`. CI (`.github/workflows/ci.yml`) checks Linux on
  every pull request and on every push to `master`; a release tag also builds and tests macOS
  (aarch64) and publishes the archives. A new push to a pull request cancels its older run; every
  push to `master` keeps its own run.
- A release is the `version` in `Cargo.toml` and `Cargo.lock`, tagged
  `v<version>` on `master`: the same workflow builds both archives and publishes the GitHub
  release. A `-` in the tag marks a prerelease.
- A pull request shows screenshots of what it changes in the interface, from the `screenshots`
  branch and with invented data only, or says that the interface stays the same. Its issue in
  Denrei gets the evidence before Done.

## Performance

- Nothing slow runs on the GPUI main thread: queries, files, the keyring and `ssh` run in the
  background.
- Idle is free: nothing redraws, polls or wakes while nothing happens.
- Memory is bounded: row limits, capped cell text, virtualized grids.
- **The target is 120 Hz: a frame takes at most 8.3 ms at p99** while scrolling, resizing, dragging
  and typing. `UNIDB_FRAME_STATS=1` prints the frame times; measure a release build.
- A change on a hot path (render, row stream, completion) states its cost with a measurement.

## Tooling

**Use `just`, never raw `cargo`.** `just` alone lists recipes; fix a wrong recipe in the
`justfile`. `cargo` on this machine is a queue that lets three builds run at once: wait for a
slot, never work around it. Long commands run under `timeout`; wait on a saved PID, never on a
`pgrep -f` pattern.

## Hard rules

- **Commit only when the user asks. Always push after a deploy.**
- **Read-only holds against a user's typo and against the assistant.** Follow the table in
  `docs/plan.md`; a change there needs a test that tries to write past it on a live server.
- **A query runs once.** Nothing re-runs a user's SQL on its own.
- **Passwords live only in the system keyring**: never in a file, a log, history, an error text or
  a `Debug` output.
- **The right to write and the assistant's access are stored on this computer** and never read
  from the project file.
- **Text from servers and files is hostile**: cap its length, never let it reach a shell.
- No comments by default: one line, only for a fact the code cannot show. `GIVEN`/`WHEN`/`THEN`
  blocks above tests and `///` help on CLI types stay.
- `anyhow` in the app; `thiserror` where a caller branches on the error. No `unwrap`/`expect`
  outside tests.
- Tests and live runs use scratch directories, throwaway database servers and a scratch keyring,
  never the user's own.
