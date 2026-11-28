# tf-4g: a listed name that is not carried was said twice, once as missing, and retried

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-4g: a listed name the walk met and did not carry is s…`)
**Reviewer**: none — found by the working agent's check of slice 4 (thirteen scenarios by hand), fixed by the Opus 5.5 agent that built the slice before it landed; for the next openreview.

## Symptom
`--files-from` naming a FIFO `p` and a link `l`: `Not carried: 2 (1 link, 1 FIFO)` AND `2 file(s) did not land … p: source: missing at retry`, with the wait and the retry of every pass — for names that are there and can never be carried. `LIST_JOBS.md` rule 5 has one answer for such a line: skipped, said why, exit 2.

## Fix
- The source removes what its walk recorded as not carried from the names a list asked for before it accounts for the ones not found (`without_what_was_not_carried`, by exact bytes).
- A retry pass's list goes through the same code, so what a retry pass's walk did not carry is gathered and added to the run's counts on every route: a file that failed and became a FIFO before its retry is not carried — slice 4's first known gap, closed.

## Guard proof
- `a_listed_name_that_is_not_carried_is_said_once_and_not_retried_on_every_route`; `a_failed_file_become_a_fifo_before_its_retry_is_not_carried_on_every_route` (the FIFO is put there during the retry wait).
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations (six: the filter, the gathering, each fold): all red.
- **The working agent's own**: with `tf-4a`'s.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`; `crates/blit-cli/src/transfers/retry.rs` and its callers; tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/TRANSFER_SESSION.md`.

## Known gaps
- The names a retry pass did not carry are counted and logged but not added to the summary's sample, which is marked cut.
