# cancelled-record-zero-counts: a cancelled run's record says nothing was copied or deleted

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A push cancelled after its first file had landed: `jobs list` — "failed: … session CANCELLED: transfer cancelled via CancelJob (0 copied, 0 deleted, 0 failed)"; the destination holds the file whole. A pull with six landed: "0 copied". A `mirror` cancelled in its delete pass: the daemon's log has 3 copied and 60,335 deleted; the record says "(0 copied, 0 deleted, 0 failed)" and the command said only the error. A DETACHED run cancelled the same way is recorded rightly ("7 copied"). The manual: a run's record keeps "how it went … every file copied, deleted and failed".

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A run that ends early — cancelled, interrupted, its connection lost — records what it did up to then: the counts the destination holds, from the same facts a finished run's come from, on every route, and the command says them as it ends.

## Known gaps
- Not fixed.
