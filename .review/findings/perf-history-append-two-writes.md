# perf-history-append-two-writes: two commands appending to the performance history at once tear each other's lines

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
`HistoryStore::append` (`crates/blit-core/src/perf_history.rs`) writes a record with `writeln!`: the line, then its end — two writes. A lock serialises appends within one process; across processes nothing does. A probe with eight writers on appending handles of their own, 20,000 lines each: 124,339 of 160,000 lines torn or empty on tmpfs, 117,008 on Btrfs; with one write of the whole line and its end, none on either.

## Intake
Admitted.

## The fix to be made
One write for each record; the same looked for in every other store that appends lines to a shared file; a reader passes over a line that is not a whole record without losing the lines around it.

## Known gaps
- Not fixed.
