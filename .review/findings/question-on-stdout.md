# question-on-stdout: the question before a deletion is written into the output

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
`printf 'y\n' | blit mirror --json ./a/ ./b/ | python3 -c 'import json,sys; json.load(sys.stdin)'` — `JSONDecodeError`; standard output begins `Mirror will delete extraneous files at destination …. Continue? [y/N]: {`. The same with `rm --json`.

## Intake
Admitted.

## The fix to be made
The question goes where messages go, never into the output; a command asked with no terminal to answer says so and stops, as it does today.

## Known gaps
- Not fixed.
