---
name: work-loop
description: How to carry a change in unidb from start to hand-back. Group related tasks into batches, build and verify each batch together, lint and test, run the real app, security-review what touches secrets, read-only mode or the network, get an independent review, fix the cause of every finding, iterate at most three times. Use for every implementation task, before writing the first line, when briefing or doing a review, when fixing a finding, and before saying anything is done.
---

# Work loop

## 1. Batch

Group tasks that touch the same code, share a contract, or can only be verified together. Read the
stage in `docs/features.md` and the parts of `docs/plan.md` it rests on. A new decision goes into
`docs/plan.md` the moment it is made.

**Turn the criteria into rules before the first line.** A criterion is one example ("NULL and the
empty text differ in CSV"); the rule behind it covers all of them ("no value reads like another one,
in any format"). For each rule write down:

- every case it covers, as a grid: kinds of value, formats, engines, ways to start it, and what can
  change while it runs (a new run, a reload, another tab, a lost connection);
- the one place in the code that keeps it;
- the check that fails when it breaks: a test over the whole grid, or a live measurement at the
  limit, not in the middle of it.

A rule with no single place is a design problem. Solve it before building on it. The grid is for
rules about data, writing and safety; the label of a button needs none.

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

## 4. Review

Review your own diff against the grid of every rule first; the reviewer is for what you cannot see.
A reviewer who did not write the code then gets a brief with:

- the rules and their grids, the docs that decide, the commit, and all the code the rules rest on,
  not only the diff;
- earlier findings with the cause of each and how it was fixed, what was declined and why, and what
  nobody has checked yet;
- the order to go rule by rule through its grid, to try to break each cell, and to answer for every
  rule: holds and why, broken and how, or not checked.

A finding names the steps, the wrong result, **the cause, and every other place with the same
cause**. A list of single symptoms is not a finished review.

## 5. Fix the cause

For every finding, whoever made it:

1. Say why the code allowed it, not only where it showed.
2. Search for every neighbour: the other formats, engines, tabs, callers and states.
3. Fix the one place that makes the whole class impossible: one function that decides, a type that
   cannot hold the wrong state, a value taken once. The same check added in several places is a
   patch on the symptom.
4. Add a test over the class and see it fail without the fix.

Then run steps 3 and 4 again on the whole batch. **At most three rounds**, and:

- A finding with the cause of an earlier one means that cause was never fixed. Stop patching and
  change the design of that part.
- After the last round the same reviewer checks only the diff of its fixes: the cause is gone, no
  neighbour is left, nothing new broke. This is a check, not another round, but without it the code
  is not ready.
- A small finding that breaks no criterion becomes a Denrei issue and holds nothing up.

## 6. Hand back

- **Stop and ask the user** only if, after the last check, something serious is left (data lost or
  damaged, a way past read-only, a hang) or a cause that was already fixed came back. Report what
  fails, the cause, what was tried and your best hypothesis.
- **Clean round: report.** The changed files, what each round found and fixed, the evidence from
  the final round, and the manual list. Fix any document the change made false. Commit only when
  the user asks.
