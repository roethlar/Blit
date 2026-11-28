# daemon-log-source-form: a daemon's log names a delegated source in a form blit does not take

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit jobs log [::1]:47602 ID`: "start delegated-pull 127.0.0.1:47601/m/s4/ -> /m/det1" — no colon before the module, so pasted back it is a local path, and the destination has no host. Summaries, records and `jobs list` all write `HOST:PORT:/m/…`.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
The line names both ends in the form every other place prints and blit takes.

## Known gaps
- Not fixed.
