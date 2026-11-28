# perf-rotation-stops-on-bad-line: a line that is not text no longer stops the performance history's trim, and an append never fails for it

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix perf-rotation-stops-on-bad-line`)
**Reviewer**: none — read by a fixing agent, 2026-11-28; made to happen and fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Made to happen: with one line that is not UTF-8 in a history over its 1 MB cap, each append wrote its record and then returned "stream did not contain valid UTF-8"; over three appends the file grew from 1,000,688 to 1,001,978 bytes, past its cap, and would have gone on growing.

## Intake
Admitted.

## What
- The reader and the trim share one way of reading lines (`text_lines`): a line that is not text is passed over; any other error is still an error. The trim drops such a line and keeps every line around it, in order.
- What a caller does with an append's error, as read: a local transfer says it only with `--verbose`; a remote session and a served transfer always log a warning; no transfer fails.

## Guard proof
- `perf_history::tests::a_line_that_is_not_text_never_stops_the_trim` (two appends to a history over its cap, a bad line in what is trimmed and one among the newest: under the cap, no bad bytes left, the newest records in order); `the_trim_drops_a_line_that_is_not_text_and_keeps_the_rest` (exact bytes). Every system.
- The agent's mutation: the trim back on plain lines — both red. The working agent's own: reading stopped at the first line that is not text — both red, and `read_records_skips_invalid_lines` with them. Restored: green.

## Files changed
- `crates/blit-core/src/perf_history.rs`.
- `docs/plan/CONSISTENCY_SWEEP.md` — the ledger.

## Known gaps
- None known.
