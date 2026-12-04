# tf-5k: a dry run says a file and a link that differ only in case

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5k: a dry run says a file and a link that differ only…`)
**Reviewer**: none — a fault the ledger held (`docs/plan/CONSISTENCY_SWEEP.md`), fixed by the Opus 5.5 agent that built `tf-5f`; checked by the working agent; for the next openreview.

## Symptom
`blit copy --dry-run` of a source holding a file `a` and a link `A`: nothing was said of the pair; a real run to a destination that folds case reports one of them.

## Fix
The dry run's note counts links' names with files'.

## Guard proof
- `crates/blit-cli/tests/one_file_two_names.rs`; the agent's mutation red.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-core/src/transfer_session/local.rs`, `mod.rs`; the test.
- `docs/cli/blit.1.md`, `CHANGELOG.md`.

## Known gaps
- None found.
