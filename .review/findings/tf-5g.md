# tf-5g: a path's completion lists beneath the module's root held

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix tf-5g: a path's completion lists the directory beneath t…`)
**Reviewer**: none — found by the guards of `tf-5f`, built by an Opus 5.5 agent, and fixed by it; checked by the working agent (its own break-it mutation on the fix: red); for the next openreview.

## Symptom
`blit completions remote HOST:/m/dir/`: the daemon checked that the path lies in the module and then listed it with `fs::read_dir(path)`. A name on the way exchanged for a link out of the module between the check and the read: the names in a directory outside the module were answered. The guard's race with the real binaries got them at the first or second asking.

## Fix
The directory is listed as `ls` lists one (`blit_core::listing::list`), beneath the module's root held: reached a name at a time, never through a link, and read through the descriptor that reached it.

## Guard proof
- `a_listing_of_a_name_exchanged_for_a_link_out_lists_nothing_outside` (real binaries) and the daemon's `a_completion_lists_nothing_through_a_directory_exchanged_after_it_was_judged`.
- The agent's mutations: listed by path again → red; the path check out alone → green (the hold refuses); both → red.
- **The working agent's own**, on the commits stacked on master, each run alone and put back from a kept copy: the listing given no root to hold → red in the daemon's guard and in the real binaries' `a_listing_of_a_name_exchanged_for_a_link_out_lists_nothing_outside`.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`; the whole suite on tmpfs, on Btrfs (outside the repository tree: a file watcher beneath it reads every new directory) and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2903 passed over 92 binaries. Windows and macOS: compiled and linted, not run.

## Files changed
- `crates/blit-daemon/src/service/admin.rs`, `core.rs`.

## Known gaps
- Windows lists by path, as before: the race stays open there.
