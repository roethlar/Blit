# tf-5m: check reads a link named as its source as the link itself, as copy does

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5m: check reads a link named as its source as the lin…`)
**Reviewer**: none — a fault the ledger held (`docs/plan/CONSISTENCY_SWEEP.md`), fixed by the Opus 5.5 agent that built `tf-5f`; checked by the working agent; for the next openreview.

## Symptom
`blit check link other`: the link was followed on both sides. A dangling one: `does not exist`, exit 1. `check link-to-file its-own-target`: `Missing on source: link`. `copy` takes such an operand as the link itself (`tf-5e`): the two commands read one operand two ways.

## Fix
`check` reads its operands as `copy` does (`rooted::RootLink`): `link` is the link, compared by the target it holds with what stands where `copy` would make it; `link/` is what it points to.

## Guard proof
- `crates/blit-cli/tests/links_operand.rs` and the core's `check` guards; the agent's mutation red.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-cli/src/check.rs`, `transfers/mod.rs`; `crates/blit-core/src/check.rs`.
- `docs/cli/blit.1.md`, `docs/plan/TREE_FIDELITY.md`, `CHANGELOG.md`.

## Known gaps
- None found.
