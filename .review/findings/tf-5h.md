# tf-5h: df measures the place beneath the module's root held

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5h: df measures the place beneath the module's root h…`)
**Reviewer**: none — found by the guards of `tf-5f`, built by an Opus 5.5 agent, and fixed by it; checked by the working agent (its own break-it mutation on the fix: red); for the next openreview.

## Symptom
`blit df HOST:/m/dir/`: the daemon checked the path and then called `statvfs(path)`. A name on the way exchanged for a link out of the module between the two: the space of the filesystem the link led to was answered as the module's — a link to `/proc` gave `/proc`'s, at the first asking.

## Fix
`disk_usage::filesystem_space_within(start, root)`: the place is reached by one walk beneath the module's root held (`held::Start::measured`) and measured through the descriptor that reached it (`fstatvfs`).

## Guard proof
- The daemon's `df_measures_nothing_through_a_directory_exchanged_after_it_was_judged` and the real binaries' race guard.
- The agent's mutations: measured by path → red; the path check out alone → green; both → red.
- **The working agent's own**, on the commits stacked on master, each run alone and put back from a kept copy: the place reached with no root held → red in the daemon's guard and in the real binaries' `ls_du_find_and_rm_through_a_link_out_of_a_module_see_nothing_outside_it`.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-core/src/disk_usage.rs`, `held.rs`; `crates/blit-daemon/src/service/admin.rs`; `crates/blit-cli/tests/du_df.rs`.

## Known gaps
- Windows measures by path, as before.
