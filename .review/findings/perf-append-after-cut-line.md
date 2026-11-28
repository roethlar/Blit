# perf-append-after-cut-line: a record appended after a cut-off last line is joined to it and lost

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
A writer killed in the middle of a record leaves a last line with no end. The next record is appended straight after the fragment: the two are one line, no record, and the reader passes both over. The job log ends such a line first (`close_interrupted`); the performance history does not. Read, not run.

## Intake
Admitted.

## The fix to be made
An append that finds the file not ending in a line's end begins with one, in the same single write.

## Known gaps
- Not fixed.
