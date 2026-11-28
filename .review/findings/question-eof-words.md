# question-eof-words: Ctrl-D at the question is answered as a closed input, with a source location

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
Ctrl-D at `mirror`'s question on a terminal: "no answer could be read (standard input is closed), so nothing was done; pass -y to go ahead without being asked", then "Location: crates/blit-cli/src/confirm.rs:48" and a hint about backtraces, exit 1. The status is the manual's; the input is not closed, and the location is no use to the person who pressed the key.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
The words say what happened (no answer was given), without a source location; the status stays.

## Known gaps
- Not fixed.
