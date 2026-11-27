# closed-output-endings: a command whose output is closed ends five different ways, and can lose its run's record

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F9 and F28: `blit copy -v ./c/f9src/ ./c/f9dst3/ | (exec 0<&-; sleep 1)` — exit 101, `The application panicked (crashed). Message: failed printing to stdout: Broken pipe`; its job directory holds the lock and the spec and no run record; `blit jobs retry ID` — `no job … on this machine`.

## Intake
Admitted. The rule a user would guess is the system's tools': the command ends quietly when nobody is reading.

## The fix to be made
Every command ends the same quiet way on a closed output, as `find` does today; a transfer's record is written before its summary is printed, so the run is listed and can be retried.

## Known gaps
- Not fixed.
