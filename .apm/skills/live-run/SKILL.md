---
name: live-run
description: Running unidb for real in a container with a headless compositor and driving it with screenshots, keys, clicks, drags and scrolls through scripts/live.sh, and dogfooding a whole stage. Use whenever you run or launch the app, check a change live, dogfood, measure frames, or screenshot unidb.
---

# Live run

unidb runs only in the `unidb-live` container: headless `sway`, the GPU, a scratch `$HOME`, no
keyring and no desktop. Never start it on the user's desktop. Inside the T3 Code box `wayland-mcp`
does not start, so everything goes through `scripts/live.sh`.

## Steps

1. **Build first** with `just build`, so the wait for a build slot is not inside the launch.
   A pull request run in CI also uploads its Linux build:
   `gh run download RUN -n unidb-debug -D var/bin/NAME`.
2. **Start**: `scripts/live.sh start 1280 800`. `-s NAME` before the command names a second sandbox.
3. **Give it data** under `var/live`: a scratch SQLite file, or a throwaway server in a container
   named `unidb-test-*`. Never a database the user runs. The container uses the host network.
4. **Launch**: `scripts/live.sh run [NAME=VALUE...] /unidb/target/debug/unidb ARGS`. Paths are
   relative to `var/live`; output goes to `var/live/app.log`, read it after every session.
5. **Drive**: `click X Y [2 middle | 3 right]`, `double`, `drag X1 Y1 X2 Y2`, `scroll down 5`,
   `type TEXT`, `key ctrl shift p`, `size 800 600`.
6. **Look**: `shot NAME` writes `var/live/shots/NAME.png`. Read every screenshot you take.
   Each `type` and `key` call is a new keyboard, so the window has no focus between them: caret,
   selection and focus rings show only while one `wtype` process still runs.
7. **Compare with the mockup.** Render the same state of `docs/mockups/index.html` with the
   `mockup` skill and compare layout, sizes, spacing, colours, type, icons and copy. Dark and
   light, 800x600 and wide, and one pass with the keyboard only.
8. **Measure** a release build with `UNIDB_FRAME_STATS=1`: p99 at most 8.3 ms.
9. **Keyring and file dialogs** need a session bus:
   `scripts/live.sh run WAYLAND_DISPLAY=wayland-1 BIN=/unidb/target/debug/unidb dbus-run-session /unidb/scripts/live-session.sh ARGS`.
   The keyring under `var/live/home` stays between runs; delete it to start empty.
10. **Tear down**: `scripts/live.sh stop`, remove the servers and the screenshots.

## Dogfood

After each stage, use the app as its user would, with the `dogfood` skill's taxonomy and severities:
one pass per row of that stage in `docs/features.md`, against its mockup and `docs/plan.md`. Write
every finding down at once with its steps and screenshot in `var/live/report.md`, fix all of them,
then repeat the pass that found them.
