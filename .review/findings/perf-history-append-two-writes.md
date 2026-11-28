# perf-history-append-two-writes: a record is appended to the performance history in one write, so two commands at once never tear a line

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix perf-history-append-two-writes`)
**Reviewer**: none — measured by a fixing agent, 2026-11-28; fixed by it and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`HistoryStore::append` (`crates/blit-core/src/perf_history.rs`) wrote a record with `writeln!`: the line, then its end — two writes. A lock serialises appends within one process; across processes — two `blit` commands sharing the user's store — nothing does. A probe with eight writers on appending handles of their own, 20,000 lines each: 124,339 of 160,000 lines torn or empty on tmpfs, 117,008 on Btrfs; with one write of the whole line and its end, none on either.

## Intake
Admitted.

## What
- A record is built whole, with its end, and sent in ONE write on a handle opened for appending (`append_record_line`). The code says what that promises and what it does not: append mode puts every write at the end of the file (std's own guarantee); on Linux one write of a record this small to a local file goes in whole (measured on tmpfs and on Btrfs); macOS takes the same path and was not run; Windows, by reading std's source, opens the handle to append only and writes with no offset, which Windows documents as going to the end — not run. Not promised anywhere: a short write (a full disk) is finished by a second write another writer can come between, and a network filesystem may not keep two machines' appends apart.
- **The same fault, the same fix, in the diagnostics counter file** (`crates/blit-core/src/remote/instrumentation.rs`): a counter line was four writes, and the data plane's parallel streams write it at once with no lock. One write (`append_counter`).
- Looked for everywhere else a line is appended to a shared file: the job log has one writer for each log, under a lock, and writes whole lines; the recent-transfers file is rewritten whole. None other found.

## Guard proof
- `perf_history::tests::appenders_at_once_never_tear_a_record` (eight writers on handles of their own, 2,000 records each: every line a whole record, and every record there once); `remote::instrumentation::tests::counters_at_once_never_tear_a_line`; `perf_history::tests::a_line_that_is_not_a_whole_record_is_passed_over` (two records run together on one line, an empty line, half a record at the end: the reader returns the whole ones around them). Every system; threads stand in for processes and share no lock.
- The agent's mutations: the two-write form back in each (red ten runs in ten, thousands of lines torn); the reader stopping at the first line that is no record (red). The working agent's own, on the rebased tree: a record written from the handle's own place and not at the end — `appenders_at_once_never_tear_a_record` red. Restored: green.

## Files changed
- `crates/blit-core/src/perf_history.rs`, `remote/instrumentation.rs`.
- `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Windows and macOS: compiled and linted, not run.
- Met while this was fixed, and admitted beside it: the planner's seed file is rewritten through one fixed temporary name and read, changed and written back with no lock (`seed-store-shared-temp-name`); the performance history's settings are truncated in place before they are written, so a reader at that moment sees none and takes the defaults (`perf-settings-truncated-in-place`); a line that is not text stops the history's trimming for good (`perf-rotation-stops-on-bad-line`); a record appended after a cut-off last line is joined to it and lost (`perf-append-after-cut-line`); one byte that is not text empties the daemon's recent-transfers list (`recents-load-one-bad-byte`).
