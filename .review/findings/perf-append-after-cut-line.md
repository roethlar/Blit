# perf-append-after-cut-line: a record appended after a cut-off last line is a line of its own, and is read

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix perf-append-after-cut-line`)
**Reviewer**: none — read by a fixing agent, 2026-11-28; made to happen and fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Made to happen: a history of one record followed by half of a second, then a third appended — the reader returned the first alone; the third was joined to the fragment and lost.

## Intake
Admitted.

## What
- An append that finds the file not ending in a line's end begins with one, in the same single write (`record_line`, `ends_inside_a_line` — which looks through a read-only handle of its own, so the appending handle is never moved and the one-write rule of perf-history-append-two-writes holds).
- Two appenders that meet one cut line both begin with a line's end: an empty line stands between their records, which the reader and the trim pass over.

## Guard proof
- `perf_history::tests::a_record_appended_after_a_cut_line_is_whole` (exact bytes); `appenders_meeting_one_cut_line_lose_no_record` (two that looked first, then eight threads behind a barrier). Changed in place: `appenders_at_once_never_tear_a_record` passes over empty lines, and still asks that every other line be one whole record and every record be there once. Every system.
- The agent's mutations: the line's end never added (both new guards red); the append ignoring it (the threaded half red); the two-write append back (the changed guard still red, three runs in three). The working agent's own: every append to a file that holds anything beginning with a line's end — `a_record_appended_after_a_cut_line_is_whole` red. Restored: green.

## Files changed
- `crates/blit-core/src/perf_history.rs`.
- `docs/plan/CONSISTENCY_SWEEP.md` — the ledger.

## Known gaps
- **An appender that looks while another's record is going in can see the file end inside a line and add a line's end of its own**: measured with eight appenders of 2,000 records each, every record whole and there once, and 415 to 1,315 empty lines among the 16,000. One byte each; the next trim removes them.
- Writing the leading line's end apart from the record would tear no record either, so no guard can see that half of the one-write rule.
