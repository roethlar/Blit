# resume-linked-dest-writers: every --resume writer leaves a destination's other name alone

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix resume-linked-dest-writers`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max, the plan review `transfer-rulings-plan-r4` (its run of the two writers), `.review/results/transfer-rulings-plan-r4.codex.md`; measured and fixed by an Opus 5.5 agent in a checkout of its own, re-created on the landed code by a second and checked by the working agent (D-2026-11-27-6).

## Evidence
"The pinned planner grouped two 16-byte files into a tar shard. Its writer opens the existing destination in place. A daemon also selects an ordinary whole-file write for a zero-length destination. Either path can change the other hard link's bytes." Measured by the fixing agent with the real binaries before the fix: under `--resume`, a local copy wrote a small file sent in a batch, and a destination of no length, THROUGH a destination that had a second name — the other name took the source's bytes; a push and a pull did so for the destination of no length.

## Intake
Admitted as a departure from D-2026-11-23-1: where a `--resume` may not reuse what stands at the destination — a file with a second name among the cases — what stands there is removed and a fresh private file made.

## What
- Every writer that takes a destination under `--resume` applies the one rule: a regular file with more than one name, not made by this write, is replaced by a fresh file — only while it is still the file that was opened, and by a creation that fails if the name is taken — and the other name keeps its bytes. The writer of small files sent together and the writer for a destination of no length now do, as the block-wise writer did.
- The wire's destination is told whether the session resumes.
- **Without `--resume` a destination with a second name is written through, as before** (the owner's ruling: keep, and say so). Windows is unchanged.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/one_file_two_names.rs`, Unix): `resume_leaves_the_other_name_alone_on_every_route` (the batch of small files and the destination of no length, four routes), `a_plain_copy_writes_through_a_linked_destination`.
- The resume branch disabled in the writer: red ("Local: small.other keeps its bytes"). The wire's destination told it does not resume: red ("Push: empty.other keeps its bytes"). Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/{mod,resume}.rs`, `remote/transfer/sink.rs`, `transfer_session/mod.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- Windows writes such a destination through under `--resume` too, as read; not run there (the consistency sweep's C10, and the owner's question).
- Not run on macOS.
