# tf-5j: a source operand not there as it was typed is refused alike on every route

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5j: a source operand not there as it was typed is ref…`)
**Reviewer**: none — a fault the ledger held (`docs/plan/CONSISTENCY_SWEEP.md`), fixed by the Opus 5.5 agent that built `tf-5f`; checked by the working agent; for the next openreview.

## Symptom
A source typed through a link that leads to a file, or to nothing: `source path does not exist` on this machine (wrong of a link to a file), `Not a directory` from a daemon, `session INTERNAL: enumeration root does not exist` for a dangling one. All exit 1 with nothing copied; one fact said three ways, one of them as an internal error.

## Fix
One refusal before anything is asked of a peer, and at a daemon's open: `source 'x/': Not a directory`, `source 'x': No such file or directory`, exit 1.

## Guard proof
- `crates/blit-cli/tests/links_operand.rs` (every route) and the daemon's open guard; the agent's three mutations, each red.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-cli/src/transfers/{mod,local}.rs`; `crates/blit-core/src/rooted.rs`; `crates/blit-daemon/src/service/transfer.rs`.
- `docs/cli/blit.1.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`.

## Known gaps
- `--files-from` naming a path through a link out still says "missing at retry" on a first run.
