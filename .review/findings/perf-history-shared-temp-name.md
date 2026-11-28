# perf-history-shared-temp-name: two processes rewriting the performance history at once never tear it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix perf-history-shared-temp-name`)
**Reviewer**: none — met by a fixing agent, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`crates/blit-core/src/perf_history.rs` rewrote `perf_local.jsonl` — to keep it under its size cap, and to migrate it — through the one fixed name `perf_local.jsonl.tmp`, behind a lock that holds within one process only. With the old code and eight writers at once, 248 to 284 of 320 rewrites went wrong and 92 to 123 reads came back torn.

## Intake
Admitted.

## What
- Each rewrite is staged in a file of its own (`.perf_local.jsonl.<random>.tmp`, made by a creation that fails if the name is taken), synced, renamed over the store, and removed if anything fails — as the recent-transfers file and the run records do. A failed rename no longer leaves its file behind.
- The comments on the lock now say truthfully what crosses processes.

## Guard proof
- `rewriters_at_once_never_tear_the_history` (eight threads standing in for processes, forty rounds each of rewrite, trim and read back: every read is one writer's newest lines, whole and in order, and no temporary file is left); `a_rewrite_that_fails_leaves_no_temp_file`. Changed in place: `enforce_size_cap_rotates_atomically_keeping_newest` lists the folder where it checked the old name.
- The agent's mutations: the old code (red five in five, reads torn); the fixed name with the exclusive creation kept (red on Unix); a failed rename leaving its file (red). The working agent's own: the staged file named by the process and not at random — `rewriters_at_once_never_tear_the_history` red. Restored: green.

## Files changed
- `crates/blit-core/src/perf_history.rs`.
- `docs/plan/CONSISTENCY_SWEEP.md` — the ledger.

## Known gaps
- **A record appended at the moment another process trims the history can be lost** (measured: none in 20,000 on tmpfs, 22 in 20,000 on Btrfs): it lands after the trim read the file, or into the file the rename has just replaced. Closing it needs a lock shared between processes — put to the owner; the record only tunes the planner.
- A process killed in the middle of a rewrite leaves its own temporary file, and nothing sweeps it.
- Records appended by two commands at once tear each other (`perf-history-append-two-writes`, beside this).
