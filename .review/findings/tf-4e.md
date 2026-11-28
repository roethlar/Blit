# tf-4e: a local one-file copy made its destination's directories by path and counted none

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 4 (the local count): one file copie…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 4), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Found by the agent that mended slice 3: `blit copy one.txt dst/a/b/one.txt`, `dst/a/b` not there — `directories_made` 2 on a push, a pull and daemon to daemon, 0 between two local paths.

## Cause
The local route made the destination's parent before its session (`create_dir_all`, by path), outside what the run holds and outside the count.

## Fix
- That making is removed. The one file's payload is written beneath the root the transfer holds — the deepest part of the destination that stands — and the directories above it are made there (`create_dirs_within`) and counted.

## Guard proof
- `directories_carried::one_file_copied_where_its_directories_are_not_there_says_how_many_it_made`, now on all four routes, with a tree case.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory), at the head of the slice — 2801 passed over 88 binaries where master's was 2768 over 84. Windows and macOS: compiled and linted, not run.
- The agent's mutation: the local one-file copy written by path — red.
- By hand: `dst/a/b/one.txt` from nothing says `Directories made: 3`.

## Files changed
- `crates/blit-core/src/transfer_session/local.rs`, `remote/transfer/sink.rs`; the test.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- A destination whose directory cannot be made now fails inside the session; its words are `tf-4i`.
