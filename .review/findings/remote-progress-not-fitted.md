# remote-progress-not-fitted: progress through a daemon is a new line a second, wider than the terminal

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
Locally `-p` is one line redrawn in place and fitted to the width. Through a daemon it is a new line each second of 79 to 81 characters: at 80 columns each wraps and leaves a fragment ("t", "nt"); at 40 each takes three lines; a stall prints one identical "• stalled" line a second. `TERM=dumb` turns the local display to plain lines and leaves the remote one as it is. (At 40 columns the local line ends in a stray "•".)

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
One progress display for every route: redrawn in place and fitted on a terminal, plain lines where it is not one, a stall said once.

## Known gaps
- Not fixed.
