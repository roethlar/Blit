# ci-win-trailing-separator: on Windows a removal looks at the entry itself where the path was typed as a directory

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ci-win-trailing-separator: on Windows a removal looks at…`)
**Reviewer**: none — CI's Windows job, run 46295765580 (`99032534`); read to its cause from CI's log by an Opus 5.5 agent, which was stopped by the owner before its report: the commit and its message are its; checked and landed by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
CI, Windows (`rm.rs:807`): "typed as a directory: true: cannot remove 'C:\…\src\': The directory name is invalid.; 0 entries were removed". The source `src`, read as a directory, had a file put in its place; the removal was handed `src\` as it was typed.

## Cause
Off Unix `deletion::remove_operand` looked at what stands there with `symlink_metadata("src\")`. Windows refuses that look for a file (`ERROR_DIRECTORY`): the path as typed is not the same path without its separator. The removal failed with the system's error and never asked the move's account what stood there. Unix looks at the entry by its last name in the directory that holds it.

## What a Windows user met
`blit move src\ dst\`, where `src` was replaced by a file after it was read: "The directory name is invalid" in place of the move's own words (it is not the directory the move read), exit 1. Nothing was removed either way.

## Fix
`path_posix::entry_itself`: the entry a typed path names — the separators after the last name, and a `.` typed as the last name, set aside; a root keeps its separator (`/`, `C:\`); a verbatim path keeps `.` as a name. `remove_operand` (off Unix) looks at `entry_itself(target)`.

## Guard proof
- The rule's unit test runs the Windows rule and the Unix rule here (a function of bytes and of which separators apply): red with `\` not a separator on Windows, red with a drive's separator taken off (the agent's mutations).
- **The working agent's own** mutation stayed GREEN: the one-line wrapper `entry_itself` made to return the path as typed. Nothing here calls it with a separator after a name — it is used off Unix only — and the unit test holds the rule beneath it (`entry_itself_len`) for both systems. Said as a gap, not as proof.
- Linux: fmt; clippy native, `x86_64-pc-windows-gnu` and `aarch64-apple-darwin`, at each landing point natively; the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one of a setgid directory) — 2965 passed over 93 binaries where master's was 2959 over 93.
- **Not run on Windows**: no Windows machine can be reached. The cause is argued from CI's log and the code; CI after the next push is the proof. What CI must show: the `rm` test passes on Windows.

## Files changed
- `crates/blit-core/src/path_posix.rs`, `deletion.rs`.

## Known gaps
- The second failing `rm` test on Windows (`a_local_moves_removal_takes_what_was_sent_and_nothing_else`) is not this: the agent had not reached it.
