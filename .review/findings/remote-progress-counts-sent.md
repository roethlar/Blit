# remote-progress-counts-sent: a push's progress calls bytes handed to the socket copied

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A push through a 2 MB/s link: "[progress] 5/20 files • 25.00 MiB copied • 173.21 MiB/s avg" after one second, and 6 of 20 at three seconds, when the destination held one file; the same in `-p --json` `bytes_copied`.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
Progress counts what the destination has taken — or says what it is counting.

## Known gaps
- Not fixed.
