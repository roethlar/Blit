# failure-block-names-no-log-command: a long failure block points at a "destination log" that names no command

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
10,000 failures between two local paths: the closing block lists 64 and says "… and 9936 more — see destination log"; for a local run the log is `blit jobs log ID`. And after Ctrl-C in the retry wait the summary starts on the `^C` line ("^CCopy complete in 1.79ms").

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
The block names the command that shows the rest, with the run's ID; a summary after an interrupt starts on a line of its own.

## Known gaps
- Not fixed.
