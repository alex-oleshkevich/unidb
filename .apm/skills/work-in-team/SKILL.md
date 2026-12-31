---
name: work-in-team
description: What a unidb worker brief and worktree need. Use before handing work to subagents or other CLIs, when running several tasks in parallel, and when reviewing or merging what workers built.
---

# Work in team

The session that briefs a worker reads its whole diff and runs step 3 of `work-loop` on the batch.
Fixes go back to the worker that owns the code. Where `epic-orchestrator` differs from this skill,
`work-loop` or `AGENTS.md`, they win.

## Worktrees

- One worktree and one `target/` per parallel batch. The main checkout belongs to the user.
- A new worktree has no project skills: run `just install-skills` in it first.
- `just test-servers` removes its fixed-name containers, so only one worktree runs it at a time.
- Workers sharing a worktree edit separate files. A failure in a file a worker did not touch means
  a sibling is mid-edit: wait and retry.
- A worker commits only if its brief says the user asked for commits.

## Every brief carries

- The task's acceptance criteria, error paths included, word for word, and the rules behind them
  from step 1 of `work-loop`. A review brief follows step 4 there.
- The worktree path and branch.
- The files and symbols to touch, checked to exist, and the `docs/` sections that decide behavior.
- The skills to load: `karpathy-guidelines`, `code-style`, `testing`; for UI also `ui-rules`,
  `gpui-kit`, `gpui-kit-design-guides`.
- The commands: `timeout 3600 just lint`, `timeout 3600 just test --test NAME`. The timeout also
  counts the wait for a build slot.
- The limits: `just` never raw `cargo`; no comments; tests in `tests/*.rs`; scratch directories,
  throwaway servers named `unidb-test-<batch>-*` and a scratch keyring only.
- A live tester gets its own sandbox name (`scripts/live.sh -s NAME`) and follows `live-run`.
- What to report: files changed, command results, what it could not do.
