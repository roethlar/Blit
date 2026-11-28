# jobs-watch-counts-from-watch-start: `blit jobs watch` counts a transfer from the moment the watch began

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A watch attached 4 s into a push: "[active] … bytes=7077888/104857600 files=1/20", then "[progress] … bytes=0/? files=0/?", "bytes=0/104857600 files=0/20", "bytes=786432/…"; the throughput alternates between 0 B/s and 7 to 12 MiB/s on a 2 MB/s link.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A watch's lines give the transfer's own totals from its start, and a rate over the transfer.

## Known gaps
- Not fixed.
