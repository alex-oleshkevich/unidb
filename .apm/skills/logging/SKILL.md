---
name: logging
description: How unidb logs, and how that differs from the query history and messages the user reads. Use when adding or changing a log line, a retry, a connection or ssh operation, when choosing a log level, and when anything near a log line could carry a secret, SQL or a row.
---

# Logging

- **Messages and history** are product UI: what the user's SQL did.
- **The log** is for debugging the app and uses `tracing`. `main` installs the one subscriber.

## Levels

| Level | Examples |
| --- | --- |
| `error` | a project file can't be written |
| `warn` | a connection lost; the keyring timed out; a project file failed to parse |
| `info` | start and exit; connected and disconnected; one line per run with engine, duration, row count, outcome |
| `debug` | reconnect attempts; schema loads |

## Writing a line

```rust
info!(run_id, engine = ?engine, elapsed_ms, rows, "run finished");
```

- The message is a short lowercase event; the facts go in fields.
- Text from outside (host names, paths, server text) goes in a `?` field, which escapes it.
- **Never a secret, SQL text, a parameter or a cell value.** A server error can quote the row that
  broke a constraint: log its code, not its text. A type that carries a secret gets a `Debug` that
  hides it, and a test that proves it.
