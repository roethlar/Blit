# recents-shared-temp-name: two writers of the recent-transfers file at once never tear it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix recents-shared-temp-name`)
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
The daemon rewrote `recents.jsonl` through one fixed temporary name: a torn line was seen in a suite run where daemons shared a folder, and a stale `recents.jsonl.tmp` stood in a developer's folder.

## Intake
Admitted.

## What
- Each write is staged in a file of its own — `.recents.jsonl.<random>.tmp`, made by a creation that fails if the name is taken — synced, then renamed over the store, and removed if anything fails: the pattern the run records already use. No lock, nothing waits, and nothing is left for a killed daemon to hold. A rename replaces the file whole on all three systems; one refused while another writer replaces the file fails whole, and the last whole file stands.
- (The daemon's own bookkeeping file, not a file being transferred: the rule against staging transfers does not bind it.)

## Guard proof
- `writers_at_once_never_tear_the_store` (eight threads, forty rewrites each, each reading the store back after every write: every read is one writer's whole list, and no temporary file is left); `a_write_that_fails_leaves_no_temp_file`. Changed in place: `write_atomic_replaces_existing_and_leaves_no_tmp` lists the folder where it checked the old name.
- The agent's mutations: the one name kept (red, five of five); the old body (both red, five of five). The working agent's own: every writer staging through one name — the first red; restored, green.

## Files changed
- `crates/blit-daemon/src/recents_store.rs`.

## Known gaps
- A daemon killed in the middle of a write leaves its own temporary file, and nothing sweeps it (the run records have the same gap).
- The performance history's size-cap rewrite goes through one fixed name too (`perf-history-shared-temp-name`, admitted beside this batch; read, not run).
