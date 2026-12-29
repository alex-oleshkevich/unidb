---
name: code-style
description: How unidb code reads and where it lives. Short, obvious code, realistic cases only, no comments by default, `<entity>_id` names, closed sets as enums, state as variants, one crate, safe file writes. Use whenever writing or reviewing Rust here, adding a module, file, dependency or setting, and when tempted to add a check, branch, helper or comment "just in case".
---

# Code style

Someone reads a function once and knows what it does, and never has to ask "what is this for?".

## Short and obvious

- **Prefer the plain version.** A `match` or an `if` beats a clever chain.
- **No ceremony.** No helper called once, no trait with one impl, no wrapper that only forwards, no
  builder for two fields.
- **Constants are for numbers.** Caps, limits and sizes get a named `const` at the top of the file;
  text stays inline where it is used.
- **Search before writing a helper**: `rg -n "pub fn"` here, in `rever-ui` and in `rest-client`.
- **Separate logical blocks with empty lines**: parse, validate, build, return.

## Realistic cases only

- Handle what real input and real use produce; let the rest fail with a clear error.
- **Cap hostile input before you build from it**: `.take(MAX)` before `.map`.
- **Never cut a check that guards secrets, read-only mode or user data.**

## Comments

- None by default. One line, only for a fact the code cannot show: a vendor quirk, an order that
  matters, a security reason. No module headers, no doc comments that restate a name.
- `///` on clap types is help text and stays. Acceptance-criterion blocks above tests stay as
  written.

## Names and state

- **An id says it is an id**: `connection_id`, `tab_id`, `run_id`. No bare `id`.
- One type per concept; no `Foo` and `FooInfo` for the same thing.
- Paths stay `PathBuf` / `&Path`.
- **Closed sets are enums**, dispatched with `match`: `Db`, connection kind, run state. A trait is
  for an open set or a seam a test fills.
- **State is a variant, not a flag.** A query in flight is `Run::Running { run_id, .. }`, never a
  bool plus an `Option`.
- **Stale results are dropped by id**: every result carries the `run_id` it answers.
- **Order is owned, never hashed**: file output and "the first one" never come from `HashMap`
  iteration.
- Share large read-only data with `Arc`.

## SQL

- Values go in as parameters. A table or column name that must be in the text goes through the
  engine's one quoting function, never `format!` with bare quotes.
- An engine's differences live in its own module behind `match` on `Db`, not in the views.

## Files

- `unidb.toml` is patched with `toml_edit`, keeping comments and key order, written to a temp file
  in the same directory, fsynced and renamed.
- Shared files follow the `locks` skill.

## Layout

- One crate. Tests live in `tests/*.rs` and go through the public API, never in `src/`.
- A module stays one file until it has submodules. Group by component, not by layer.
- Database, project and keyring code does not depend on GPUI types.

## Review question

Is there a line you would stop to decode, a branch you cannot imagine running, or an item you
would ask "what is this for?" about? Simplify or delete it.
