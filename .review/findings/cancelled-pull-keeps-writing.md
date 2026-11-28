# cancelled-pull-keeps-writing: a cancelled pull goes on writing for as long as the link takes to drain

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A pull over a 2 MB/s link, cancelled: the canceller printed "Cancelled transfer …" and exited 0; the pulling command went on writing three more files and ended 13 s later; with one 40 MiB file already sent by the daemon, 16 s more, the file whole, then exit 1. A cancelled push stops in 0.02 s.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A cancel reaches the end that is writing: the pulling command stops writing when the cancel is made, not when the bytes already in flight run out, and what it was writing is left as any failed write is.

## Known gaps
- Not fixed.
