# ci-win-absolute-link-way: a link's target with a root is read by Windows' own rule where the mirror keeps the way

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-win-absolute-link-way: a link's target with a root is…`)
**Reviewer**: none — CI's Windows job, run 46295765580 (`99032534`); read to its cause from CI's log by an Opus 5.5 agent, which was stopped by the owner before its report: the commit and its message are its; checked and landed by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI, Windows (`mirror_planner.rs:1869`): `left: ["in"]`, `right: ["in", "real"]` — a link holding `/dst/real`, the root `/dst`.

## Cause
`the_way` decides what a mirror KEEPS on the way from a destination link to what the run wrote or accepted through it (TREE_FIDELITY D8). It read a target with a root by Unix's rule: on Windows the target was rebuilt by `path_from_received_raw`, a rule for wire names that splits at `/` and drops a leading root; `Path::is_absolute` is false there for a root with no drive; and a drive's target was matched to the root's names by `strip_prefix`, which tells `C:\x` from `\\?\C:\x` and compares names with case.

## What a Windows user would meet
Nothing today — a Windows destination makes no links yet, and writes through none it finds this way. The rule is what a mirror keeps: wrong, it deletes what the run wrote through a link. It is mended before links reach Windows.

## Fix
`mirror_planner::rooted` and `beneath_a_root`: a link's target, and each root's name, read by the system's rule as bytes — on Windows both separators, `C:\`, `\\?\C:\` and `\\.\C:\` one root, names compared without case.

## Guard proof
- The way's tests, and the new rule's own for both systems, run here.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2965 passed over 93 binaries where master's was 2959 over 93.
- **Not run on Windows**: no Windows machine can be reached. The cause is argued from CI's log and the code; CI after the next push is the proof. What CI must show: the way's test passes on Windows.

## Files changed
- `crates/blit-core/src/mirror_planner.rs`.

## Known gaps
- The agent wrote no mutation record for it before it was stopped; the working agent ran the rule's tests, not a mutation of it.
