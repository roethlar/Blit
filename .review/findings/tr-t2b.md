# tr-t2b: a clash stays a clash through a run's retries, a move and a mirror (TRANSFER_RULINGS slice T2)

**Severity**: HIGH
**Status**: Landed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T2 (retries, move, mirror)`)
**Reviewer**: none — a slice of `docs/plan/TRANSFER_RULINGS.md` (Active, D-2026-11-27-8; the owner's ruling D-2026-11-27-4: "Fail the second, exit 2"); written by an Opus 5.5 agent in a checkout of its own, re-created on thirty later commits by a second, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What
- **The run's retry pass** meets its run's claims (`tr-t2`): a name that failed for a reason of its own, and became another name for the winner's file during the wait, is reported as the clash, exit 2, and the winner's bytes stand.
- **`move`**: a clash is a failure, and a failure closes the gate on removing the source — nothing is removed, every clash is named in full ("x (the same file as y)"), and the exit status is 2. A move kept by any other failure exits 1, as before.
- **`mirror`**: nothing the run claimed is deleted by it — a file written through a destination link (`report -> backing`) is kept, and the run says so (`kept <path>: this run vouched for it as <name>`). The one delete pass does this beside its shield of failed entries.

## Guard proof
- With the real binaries: `a_retry_pass_meets_the_claims_of_its_run_locally`, `…_pushed`, `…_pulled`; `a_move_with_clashes_removes_nothing_and_names_every_clash` (four routes); `a_mirror_keeps_the_file_it_wrote_through_a_link` (local and push; a local dry run). Units: `run_claims_tests::the_claims_are_the_runs`, `a_moves_refusal_names_every_clash_in_full` (and that a refusal with no clash is not the exit-2 kind).
- Fresh claims for each pass: the three retry guards red. The clash list taken from the move's refusal: red; the exit's mapping removed: red (exit 1). The delete pass's keeping disabled: red. Restored: green.
- Two of the agent's commits landed as one: the second mended the first's exit status for a move kept by another failure.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs` (`mirror_delete_pass_keeping`), `transfers/failures.rs`; `crates/blit-cli/src/transfers/{mod,failures}.rs`, `main.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- As `tr-t2`'s: `blit jobs retry` after a clash; the retry of a `move`; Windows; the dry run's sentence.
- A `move` kept by a clash exits 2 and one kept by another failure exits 1: the plan's rule, and one of the things the owner is asked about exit numbers.
- Not run on Windows or macOS.
