# cancel-refusal-wrong-exit: a cancel the daemon refuses exits as if the ID were unknown, and `--json` says nothing

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit jobs cancel --json HOST ID` from an address that did not start the transfer: nothing on standard output; "CancelJob failed (The caller does not have permission …): transfer 'ID' may only be cancelled by the peer that started it" with a source location, exit 1; the transfer ran on. The manual: "`0` the transfer was stopped; `1` no active transfer has that ID; `2` the daemon cannot cancel it" and "`--json` prints the outcome as JSON"; it does not say who may cancel.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A cancel refused by the daemon exits with the status the manual gives for it and prints its outcome under `--json`, in words without a wire name; the manual says who may cancel a transfer.

## Known gaps
- Not fixed.
