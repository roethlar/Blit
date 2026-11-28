# perf-rotation-stops-on-bad-line: one line that is not text stops the performance history's trimming for good

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
`perf_history::enforce_size_cap` collects every line and stops at the first error: a line that is not UTF-8 fails the whole rotation. Every later append then returns that error after its record is written, and the history grows past its cap for good. (A reader already passes such a line over.) Read, not run.

## Intake
Admitted.

## The fix to be made
The trim passes over a line that is not text as the reader does — dropped, the lines around it kept — and a record's append does not fail for it.

## Known gaps
- Not fixed.
