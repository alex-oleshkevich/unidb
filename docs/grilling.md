# Design grilling record (2026-12-28)

Interviewer: Astra (`gpt-6.3-astra`). Plan owner: Claude. The human asked for the session to run between the two, so **no answer here is the human's own**. Any of them can be overruled.

## Round 1

Facts Astra verified in sources and docs: keyring binding in the draft ignored tunnel and TLS changes; SQLite locking fails on network file systems; PostgreSQL grants routine execution to `PUBLIC`, MySQL procedures can commit inside and run with definer rights; SQLite allows NULL in some primary keys; MySQL cannot roll back non-transactional tables; an external agent has tools unidb never sees; `tokio-postgres` asks for binary results in extended queries, and its text API uses the simple protocol, which accepts several statements.

| Q | Question | Answer |
|---|---|---|
| 1 | Can a git pull change where a password goes or lower protection? | No. The keyring account is a hash of engine, endpoint, user, database, ssh destination, gateway, TLS policy and connection kind. A change means no password is found, and the form opens with the old and the new target side by side. Permission to write and agent access are local, never read from the project file |
| 2 | System ssh for passwords too? | Yes, through `SSH_ASKPASS`. The database host name is still verified through the tunnel |
| 3 | Is remote SQLite live access? | Yes: the `sqlite3` already on the host, over ssh, `-readonly -safe` unless writes are allowed. Nothing is uploaded. No `sqlite3` there: say so. Snapshot is `.backup` on the host, then a download |
| 4 | Withdraw "the server enforces read-only"? | Yes. Read-only stops accidental writes. Enforced access needs a restricted account. The connection form can copy SQL for a read-only role |
| 5 | Does a SQL tab own its session? | Yes, opened on first use. Table tabs, the tree and completion share one session per connection. Applying edits and the agent use their own |
| 6 | Editing only with a proven row identity? | Yes: one base table and a complete unique key. SQLite rowid counts, together with the original values. PostgreSQL ctid never |
| 7 | Atomic edits only where the engine has them? | Yes. Original values in the condition, exactly one row matched per statement, otherwise roll back and keep the draft. MySQL needs `CLIENT_FOUND_ROWS` |
| 8 | Narrow the agent guarantee to our own tools? | Yes. Where an agent allows it, it starts with its own shell, file and web tools off |
| 9 | Agent access off by default? | Off until the first question about a connection; then the panel asks: No, Schema, Schema and rows. Production never offers rows there, only in the connection settings. Comments and defaults stay in the schema |
| 10 | Reopen the PostgreSQL driver? | Yes, decided by a live test, see plan.md |
| 11 | Different paging for queries and tables? | Yes. A query runs once and its stream stays open behind the tab at the row limit; "Load more" continues it; anything else run in that tab closes it. Tables page with generated queries |
| 12 | Failure states before happy paths are settled? | Yes, all of them are in the mockups |

## Round 2

A second Astra session, because the first could not be resumed. It ended with "if all yes, the frontier is empty". Answers marked **differs** were decided by the plan owner against its advice and were not argued further.

Corrections to round 1, all accepted: an ssh alias can resolve to another host, so the effective destination from `ssh -G` is bound; `sqlite3 -safe` disables `.backup` and its JSON does not tell blobs from text; after `VACUUM` a bare `rowid` can belong to a different row with the same values; `pg_stats` holds real column values.

| Q | Question | Answer |
|---|---|---|
| 1 | Replace the `sqlite3` CLI with Python's standard library on the remote host? | Yes. Without `python3`: download a copy, no live access |
| 2 | Withdraw bare `rowid` as identity? | Yes. A declared, complete, non-null unique key only |
| 3 | Schema-only access as an allowlist without SQL execution? | Yes. **Differs:** column and table comments and default expressions stay in, they are what makes generated SQL right. Statistics, samples, routine bodies and view definitions are out unless attached |
| 4 | Limit how long a paused result stays open? | Yes, 30 seconds, a setting. Then "Run again", never automatic |
| 5 | One flow for closing, disconnecting and quitting? | Yes. Rollback and discard are the defaults, a lost commit is "unknown" and never retried |
| 6 | History without SQL text by default? | **Differs:** SQL text is kept for 30 days, off by default on production. Parameter values, rows, server errors and statements with passwords are never stored |
| 7 | Show SQL and what can be rolled back before DDL? | Yes, with completed, failed and remaining steps after a failure |
| 8 | Schema compare as Source to Target? | Yes, drops and lossy changes unchecked. **Differs:** no comparison across engines, nobody asked for it |
| 9 | Dump and restore with installed programs? | Yes, blocked when `pg_dump` is older than the server |
| 10 | One window per project? | Yes. Tabs come back after a restart, transactions and SQL runs do not |
| 11 | Import connections without other programs' passwords? | Yes, read-only until approved |
| 12 | Split stage 1 into 1A, 1B, 1C? | Yes |

## Decided by the human (2026-12-28)

- SQL text stays in history for 30 days, off by default on production (round 2, Q6).
- Column and table comments are part of schema access for the assistant (round 2, Q3).
- The mockups are approved. Stage 1A may start.
