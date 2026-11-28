# pull-v-single-file-empty-name: `-v` on a pull of one file prints an empty line where its name goes

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit copy -v [::1]:47601:/m/p1/a.txt ./pulls/q4/`: a blank line, then "Pull complete: 1 file(s), 6 bytes -> ./pulls/q4/a.txt." A push with `-v` lists each name.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
The file's name is listed (a source that is one file is recorded under no name: the listing shows the file's own).

## Known gaps
- Not fixed.
