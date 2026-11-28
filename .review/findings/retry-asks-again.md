# retry-asks-again: the question before a deletion is asked again on every attempt `--retry` makes

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
`mirror` and `move` ask in the function each attempt runs, so a second attempt asks again: with the answer piped in (`printf 'y\n' |`) it reads the end of input and stops with "no answer could be read"; at a terminal the user is asked again partway through the run. Read by the agent that fixed retry-pull-lands-deeper, 2026-11-28; not measured

## Intake
Admitted.

## The fix to be made
The question is asked once, when the command starts, and its answer serves every attempt; measured first.

## Known gaps
- Not fixed.
