# recents-load-one-bad-byte: one line that is not text no longer empties the daemon's recent-transfers list

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix recents-load-one-bad-byte`)
**Reviewer**: none — read by a fixing agent, 2026-11-28; made to happen and fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Made to happen: a store of a, b, a record holding one byte that is not UTF-8, c, d loaded as an empty list; the next write — that list and e — left e alone on disk.

## Intake
Admitted.

## What
- `recents_store::load` reads the file as bytes, a line at a time: a line that is not text is passed over like any other that is no record, and the lines around it are kept, in order.

## Guard proof
- `recents_store::tests::a_line_that_is_not_text_keeps_every_other_record` (a, b, c, d through a load; a, b, c, d, e through the next write). Every system.
- The agent's mutation: the one-string read back — red, an empty list. The working agent's own: loading stopped at the first line that is not text — red. Restored: green.

## Files changed
- `crates/blit-daemon/src/recents_store.rs`.
- `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- None known. (Looked for in every file the commands and the daemon keep for themselves: a rewrite through one fixed temporary name, an emptying before a write, a reader that one bad byte or line empties or stops — closed in the history, the seeds, the settings and the recent-transfers list; the run records, saved jobs, job logs and the machine's identity did not have them. What is left is in perf-settings-truncated-in-place's gaps.)
