# resume-push-cut-leaves-no-partial: under `--resume` a push that is cancelled or cut leaves no partial to resume

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit copy --resume --force-grpc ./one/ HOST:/m/b3/` cancelled at 9 of 40 MiB: the destination directory is empty, and the next `--resume` sent all 41,943,040 bytes. The same with the connection reset by a relay. A pull killed the same way left its 9 MiB, and `--resume` then sent the other 31. The manual: "A write that fails leaves its incomplete copy in place for the next `--resume` run."

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A destination daemon whose resumed write ends early — cancelled, the connection lost — leaves the partial in place, marked unfinished, on both carriers, as a local or pulling destination does; guarded with the real binaries, and the next `--resume` sends only what is missing.

## Known gaps
- Not fixed.
