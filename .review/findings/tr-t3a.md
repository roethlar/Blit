# tr-t3a: a local --resume on Linux is a clone where the filesystem makes one

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T3 (the clone rule): a local --resume …`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T3), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
T3, the clone rule; the owner: "it shouldn't be slower than starting over." Measured before, 2 GiB, Btrfs to Btrfs: a plain copy — a clone — 0.023 to 0.036 s; a local `--resume` 0.44 to 0.93 s, because it compared and rewrote where the plain copy cloned.

## What
- A local resume first asks Linux to clone the source into the partial (`resume_clone_through`; `FICLONERANGE`, which the kernel checks whole before it changes anything): whole blocks are cloned and a short last block is written, since the kernel refuses to clone one into the middle of a longer file. A real clone only — never a kernel copy that still moves the bytes.
- Only onto what a resume may write in place: the clone is tried on the handle T2's claim holds, and a file with a second name has been replaced by a fresh partial before it — a clone never reaches another name.
- It is finished as any resume is: marked unfinished first (one byte longer than its source), flushed (below, `tr-t3b`), brought to its length, given the source's mode. Refused — another filesystem, one that does not clone — the partial keeps its bytes and is compared as before; the refusal is counted (`resume_clone_refused`).
- macOS and Windows are untouched: macOS clones only into an empty name, and emptying it would lose the partial if the clone then failed.

## Measured after (2 GiB, five runs, with the flush)
Btrfs to Btrfs, each of six partials: a fresh copy 0.026 to 0.035 s, a resume 0.031 to 0.037 s — 1 to 5 ms more, of which the flush is 2 to 4.

## Guard proof
- `clone_tests` (Linux): `a_partial_one_byte_longer_cloned_over_ends_at_the_sources_length`, `a_partial_made_at_an_empty_name_is_cloned`, `a_clone_made_to_fail_leaves_the_partials_bytes_as_they_were`. With the real binary (`crates/blit-cli/tests/resume_clone.rs`, Linux): `a_local_resume_onto_an_empty_name_is_a_clone`, `a_local_resume_onto_a_partial_is_a_clone`, `a_local_resume_does_not_clone_into_a_file_with_a_second_name`. Each that needs a clone says "could not run" where the filesystem makes none: none of five ran on tmpfs, five of five cloned on Btrfs.
- The agent's mutations (Btrfs): the sink never asking for a clone; no length after it; the short end not written; a partial with a second name reused (the mutated run cloned through the link); the fault seam off — each its guards red. The working agent's own, on the rebased tree: a partial not marked unfinished before it is cloned into — `a_clone_made_to_fail_leaves_the_partials_bytes_as_they_were` red. Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/clone.rs`, `resume.rs`, `mod.rs`, `copy/mod.rs`, `remote/transfer/sink.rs`, `remote/instrumentation.rs`; `crates/blit-cli/src/cli.rs` (the help); the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **macOS (APFS) and Windows (ReFS): a local resume is never a clone**, so there it stays slower than a plain copy, which clones. Not built — it cannot be run here. Put to the owner.
- A clone that fails part-way (a full disk) could leave old and new bytes mixed; the file stays marked unfinished and the compare then finishes it. Not guarded.
- What `FICLONERANGE` promises, by reading the kernel: both ranges are written back and waited for before blocks are shared (Btrfs also waits its ordered extents); nothing makes the clone durable — hence the flush after it.
