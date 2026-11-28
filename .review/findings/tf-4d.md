# tf-4d: a failed directory was counted and warned of as a file

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 4 (failures by kind): what did not …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 4), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Found at slice 3's check: a directory that could not be made was counted in "N file(s) did not land at the destination" and warned of as "file failed, session continues".

## Fix
- The destination's warning takes the entry's kind: `directory failed, session continues: …`.
- The failure block counts files and directories apart (`1 file(s) and 1 directory did not land at the destination:`) and marks a directory's line `(directory)` — from `failed_paths_directory`, the exact set; where more failed than the run can name it says entries.

## Guard proof
- `crates/blit-cli/tests/failures_by_kind.rs`; the block's unit tests (`Failed`).
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutations: the block's counts; the mark; the warning's word.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`; `crates/blit-cli/src/transfers/failures.rs` and its callers; tests.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- `move`'s own list and a daemon's `FAILED: N file(s)` row still say files.
