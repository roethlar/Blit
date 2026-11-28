# color-rules-two: colour is switched off in half of what blit prints

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
Summaries and failure blocks are coloured (24-bit or 256-colour codes, even under `TERM=vt100`); error reports are coloured by another rule. `NO_COLOR=1` and `TERM=dumb` remove the summary's colours and not the error report's; `NO_COLOR=` (set and empty) removes them too, against the convention it comes from ("present and not an empty string"); `CLICOLOR=0` does nothing. The manual says nothing of colour.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
One rule for every colour blit prints — on a terminal only; off under `NO_COLOR` set to anything but nothing, and under `TERM=dumb` — and the manual says it.

## Known gaps
- Not fixed.
