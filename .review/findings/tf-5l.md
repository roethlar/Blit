# tf-5l: a filesystem that makes no links stops its own links, by device, and no others

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5l: a filesystem that makes no links stops its own li…`)
**Reviewer**: none — a fault the ledger held (`docs/plan/CONSISTENCY_SWEEP.md`), fixed by the Opus 5.5 agent that built `tf-5f`; checked by the working agent; for the next openreview.

## Symptom
A destination that spans filesystems, one of which makes no links: the first refusal there stopped every later link of the run, wherever it was to be made (`links_refused`, once a run) — exit 2 and nothing removed, but links the other filesystems would have taken were not made, and the words named the wrong filesystem for them.

## Fix
What a run knows of a filesystem is kept by the device of the held directory (`DestinationClaims`, a set of devices): a refusal stops that filesystem's links and the run's retry passes there, and no others.

## Guard proof
- The sink's guard through the seams `tf-5b` uses (two folders, one refusing); the agent's mutations: remembered once a run again → the new guard red; never remembered → four tests red.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-core/src/claims.rs`, `remote/transfer/sink.rs`, `copy/file_copy/{mod,resume}.rs`, `link.rs`.
- `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`.

## Known gaps
- No filesystem that makes no links can be mounted here without root: by the seams only.
