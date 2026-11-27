# resume-linked-dest-writers: two `--resume` writers write through a destination that has a second name

**Severity**: MEDIUM — under `--resume` the other name's bytes change where the decision says they are kept.
**Status**: Admitted — open (to be measured here first)
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra, openreview `transfer-rulings-plan-r4` (2026-11-27): shown on the pinned code while the plan was reviewed; `.review/results/transfer-rulings-plan-r4.codex.md`.

## Evidence
"The pinned planner grouped two 16-byte files into a tar shard. Its writer opens the existing destination in place. A daemon also selects an ordinary whole-file write for a zero-length destination. Either path can change the other hard link's bytes" (`crates/blit-core/src/remote/transfer/sink.rs`, the shard writer; `crates/blit-core/src/transfer_session/mod.rs`, resume eligibility). D-2026-11-23-1: where a `--resume` may not reuse what stands at the destination — among the cases, one "with a second name" — what stands there is removed and a fresh private partial made.

## Intake
Admitted as a departure from D-2026-11-23-1. Whether `--resume` and a plain copy should treat a linked destination alike at all is the owner's (the consistency sweep's batch); until it is ruled, the decision that stands is held to by every writer.

## The fix to be made
Every writer that takes a destination under `--resume` applies the one rule for a destination with a second name. Guards: the bytes under the other name after a batch of small files, and after a transfer onto a linked file of no length.

## Known gaps
- Not fixed; not yet measured by the working agent.
