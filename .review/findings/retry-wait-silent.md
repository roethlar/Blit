# retry-wait-silent: nothing on screen says a run is waiting to retry

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit copy --retries 1 --retry-wait 20 …` with one unreadable file, at a terminal: two warnings, then nothing for 20 s — no word that it is waiting; piped, "retrying 1 file(s) (pass 1 of 1)" comes AFTER the wait. And the record of a run interrupted in that wait keeps the terminal's words: "interrupted: … the files listed above did not land" — in `jobs list` nothing is listed above.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
As a wait begins the run says, once, how many files it will try again and in how long; the record's words stand on their own.

## Known gaps
- Not fixed.
