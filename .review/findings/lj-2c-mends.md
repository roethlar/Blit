# lj-2c-mends: one JSON document under --now, the bare-word source, and a guard of a folding pair

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix lj-2c-mends: --json --now prints one document, a bare-wo…`)
**Reviewer**: none — sent back by the working agent's check of slice 2 before it landed, and mended by the Opus 5.5 agent that built it; for the next openreview.

## Symptoms
- `blit copy --json --now --files-from …` printed two JSON documents; a script reading one value broke.
- `blit copy --files-from L link dst/`, `link` a local name typed as a bare word: "--files-from is taken between two local paths only…" — a bare word parses as a host, and the route's refusal came before the hint every other command gives ("did you mean `./link`?").
- The plan's AC-7 folding clause with a list (`A` and `a` to a destination that folds case) was said by reading only.

## Fix
- One document: run, the run's own with `list` and `job` (`name`, `saved`, `ran`) inside it; not run, the list's and the job's.
- The bare-word hint comes before the route's refusal, list or not.
- A guard of its own for the folding pair, under `scripts/linux/fold-run.sh` (it says on stderr when its folding case was not run): one written, the other reported, exit 2.

## Guard proof
- The three guards in `crates/blit-cli/tests/list_jobs.rs`; by the working agent's hand: one JSON value parsed from each of `--json` and `--json --now`.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2959 passed over 93 binaries where master's was 2903 over 92. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-cli/src/list_command.rs`, `main.rs`, `transfers/mod.rs`; `crates/blit-cli/tests/list_jobs.rs`.
- `docs/cli/blit.1.md`, `docs/plan/LIST_JOBS.md`.

## Known gaps
- The fourth thing sent back — a guard of `--retry` keeping the first attempt's destination — was not built: the agent was stopped before it. By reading, as before.
