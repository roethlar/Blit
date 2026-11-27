# check-file-dir-empty-name: `check FILE DIR` lists an empty name

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F30.

## Intake
Admitted.

## The fix to be made
A file compared with a directory is named, or the pair refused, as `copy` would read the two paths (the batch's note on `check`).

## Known gaps
- Not fixed.
