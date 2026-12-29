---
name: testing
description: Testing in unidb, covering which tier a test belongs to (pure data, project files, live databases, the GPUI view, the mockup), the GIVEN/WHEN/THEN criterion block, keeping tests away from real databases and secrets, the mutation check, and the manual list. Use when writing or judging any test, when a change has no obvious place to be tested, and before claiming a change is verified.
---

# Testing

`docs/plan.md` and `docs/features.md` give the behavior. Test what they say, and fix the document
when a test shows it is wrong.

**Tests live in `tests/*.rs` and go through the public API.** No `#[cfg(test)]` module in `src/`.

## Which tier

| The code touches | Tier |
| --- | --- |
| Nothing but data: splitting SQL, completion, quoting, URL parsing, filters, export formats | plain `#[test]` |
| Project files | temp directories; a hand comment and an unknown key survive an edit |
| SQLite | a real file in a temp directory |
| PostgreSQL, MySQL | a throwaway server in a container named `unidb-test-*`, removed afterwards; the test is `#[ignore]` and takes the address from an environment variable |
| The GUI | gpui's `TestAppContext` / `VisualTestContext` per the `gpui-kit` skill; assert on entities and dispatched actions |
| The mockup | the `mockup` skill |
| Real windows, the keyring, `ssh`, frame timing | the `live-run` skill, or a manual list |

Parsers and writers (the SQL splitter, quoting, CSV) earn a property test: round-trip and
never-panic.

## Every test states its acceptance criterion

One plain line saying what it proves, then `GIVEN`, `WHEN`, `THEN`, and `AND` per further
condition, in the test's literal values, from the user's point of view.

```rust
// tests/completion.rs
// Columns of an aliased table are offered while the query is unfinished.
// GIVEN a table orders with the columns id and total
// WHEN the caret is after "o." in "select o. from orders o"
// THEN the list is "id", "total"
#[test]
fn completes_columns_behind_an_alias() {
```

## Never touch the user's state

Scratch directories for projects, app data and settings; a scratch or fake keyring; never a
database the user runs. Never mutate the process environment in a test; pass values in.

## Few tests

A test earns its place when it fails for a defect a user would notice and no other test fails for
it. One test per criterion at the lowest tier that can show it. Write none for labels, sizes,
colors or defaults. Always keep one for each guard of read-only mode, of secrets, and of a
person's data and files.

## Test behavior, not implementation

Assert what goes in, what the server received, what comes back, what is written. Never private
fields, call counts or internal ordering.

## The mutation check

For a decision that guards read-only mode, secrets or data, break it and watch a test fail. If
nothing fails, the test asserts less than it appears to; that is the finding.

## Races, deterministically

Order async work by holding a message back, never by sleeping.

## Definition of done

- Every check of the `work-loop` skill clean.
- Every critical decision survived the mutation check.
- Anything no test reaches is in a numbered manual list: what to do, what to expect, what counts
  as failure.
