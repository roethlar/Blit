# retry-of-unfinished-run-noop: `blit jobs retry` of a run that did not finish does nothing and exits 0

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit jobs retry ID` of a cancelled push with 19 of 20 files unsent: "Job ID failed no files; nothing to retry.", exit 0. The same for a cancelled pull, a cancelled detached run (13 unsent), a cancelled `move` (its source whole), and a pull `move` stopped by Ctrl-C while it removed its source (129,083 source files left). The manual: a retry "sends again only the files a run made here failed to send … The retry of a move is the move again … A run that failed no files is said so, and nothing is done."

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A run that did not reach its end is not a run that failed no files. Its retry either runs what was left — which for a run that never listed its failures is the run again — or refuses in words that say the run did not finish and what to run, with a status that is not success; never "nothing to retry", exit 0. Told by the record's own outcome, never by words.

## Known gaps
- Not fixed.
