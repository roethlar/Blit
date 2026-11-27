# jobs-watch-other-pass: `jobs watch` and `jobs log` of a retry pass show another pass's failures

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F20: `blit copy -v --retries 1 --retry-wait 4 H:/m/f20/src/ H2:/m/f20/ &`; after 2 s `chmod 644 …/noread.txt`; `blit jobs watch --timeout-secs 5 H2 <the retry pass's ID>`.

## Intake
Admitted.

## The fix to be made
A pass's failures are that pass's: `jobs watch` and `jobs log` of a transfer ID show what that transfer did, and say when the run has other passes.

## Known gaps
- Not fixed.
