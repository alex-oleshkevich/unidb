---
name: work-loop
description: How to carry a change in unidb from start to hand-back. Group related tasks into batches, build and verify each batch together, lint and test, run the real app, security-review what touches secrets, read-only mode or the network, fix findings, iterate at most three times, then stop for the user. Use for every implementation task, before writing the first line and before saying anything is done.
---

# Work loop

## 1. Batch

Group tasks that touch the same code, share a contract, or can only be verified together. Read the
stage in `docs/features.md` and the parts of `docs/plan.md` it rests on. A new decision goes into
`docs/plan.md` the moment it is made.

## 2. Build the batch

Do every task in the batch before verifying any of it. Make surgical edits.

## Hand-off checklist

Run it against your own diff before reporting.

- Every string from a server or a file is capped before it reaches the screen.
- Hostile collections are capped before they are built: `.take(MAX)` before `.map`.
- Derived data rebuilds when its inputs change, not on every keystroke or frame.
- A state change shows without further input.
- Every control is reachable by Tab, shows a focus ring and activates with Enter or Space.
- Text wraps inside its own column at 800x600.
- No SQL built from a bare string where a parameter or the quoting function belongs.
- No path that writes on a read-only connection, and none that runs a query twice.
- No helper copied from another module; no dead item; no comment the code already says.

## 3. Verify the batch

1. **Format, lint, tests**: `just fmt`, `just lint`, `just test`. Zero warnings. A change to a
   database module also runs its `#[ignore]` tests against a throwaway server.
2. **Run the real app** per the `live-run` skill and exercise every screen, key and state the
   change touches. A UI change without a screenshot is not done.
   **Every stage ends with a visual review of all its screens**: go through its rows in
   `docs/features.md` and `docs/plan.md` one by one, put each screenshot beside its mockup, light
   and dark, at 800x600 and at 1280x800, and list what is missing, what differs and what looks
   wrong. Record the frame times (target: 8.3 ms at p99).
3. **Security review** for every change to secrets, read-only mode, SQL building, `ssh`, imports or
   the assistant.
4. **Record findings**: every failure, wrong output, rough edge or gap.

## 4. Fix and iterate

Fix every finding, then run step 3 again on the whole batch. **At most three rounds.**

## 5. Hand back

- **Still failing after three rounds: stop.** Report what fails, what was tried and your best
  hypothesis.
- **Clean round: report.** The changed files, what each round found and fixed, the evidence from
  the final round, and the manual list. Fix any document the change made false. Commit only when
  the user asks.
