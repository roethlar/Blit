# json-transferred-zero: `--json` says "transferred" for a run that had nothing to do

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F32 and C21.

## Intake
Admitted.

## The fix to be made
A run that sent nothing and failed nothing is up to date whatever the comparison; one that failed is neither — its outcome says so.

## Known gaps
- Not fixed.
