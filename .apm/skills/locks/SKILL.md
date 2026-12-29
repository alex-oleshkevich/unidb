---
name: locks
description: How unidb coordinates files and state shared across tasks, windows and app instances - wait, re-read, adopt or do, file locks next to the data; cancel-safe writes. Use when two tasks, windows or processes can touch the same project file, keyring entry, session or app-data database, when adding a lock or Mutex, and when reviewing save code.
---

# Locks

Several windows share one process, and the user can start a second instance. An editor or
`git pull` can rewrite a project file at any moment.

## The pattern: wait, re-read, adopt or do

1. **Remember what you saw** before taking the lock (the file's hash, the open session).
2. **Wait for the lock.** Block, never `try_lock`-and-skip. File locks are taken off the main
   thread.
3. **Re-read under the lock.** If it changed, another holder did the work: **adopt** it and stop.
   Three tables that open at once cost one connection.
4. **Otherwise do the work and write** while still holding the lock.

## Which lock

| Shared between | Use |
| --- | --- |
| processes | a `flock` on a `<name>.lock` file next to the data; the OS drops it when a process dies |
| tasks in one process | an async mutex held across the await |
| both | the mutex outside, the file lock inside |
| a database session | its one owner task; callers send it jobs and await the answer |
| `unidb.toml` and `queries/*.sql` | no lock: other editors don't take ours. Re-check the file on disk right before writing and turn a difference into the external-change prompt |

## Rules

- Lock a separate `.lock` file, never the data file: the data file is replaced by rename.
- **Never lose the only good copy**: temp file with its final mode, fsync, rename.
- **Work that must finish survives a cancel**: it runs in its own task.
- No `std::sync::Mutex` across an `.await`; no polling for a lock.

## Tests

Order a waiter without sleeps: hold the lock, start the waiter, change the shared file, release,
assert the waiter adopted it. Removing the lock, the re-read or the adopt branch must fail a test.
