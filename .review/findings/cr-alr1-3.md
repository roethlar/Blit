# cr-alr1-3: an alias asking for a directory is refused in the kernel's word

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-alr1-3`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"The reported error depends on which link contains `/.`. For an absent leaf, Linux returned `ENOENT` in both spellings. With `/.` on the outer link, Blit returned `ENOTDIR`. With it on the inner link, the write opener returned `ENOENT`, but the creation retry converted it to `ErrorKind::Other`."

## Intake
Admitted (alias-kernel-words incomplete).

## What
- The outer link's `/` or `/.` was judged before anything was looked up. It now travels as a `.` after the last name and is settled where the name is looked up: `ENOENT` where nothing is there, `ENOTDIR` for a file, `EISDIR` for a directory.
- The creation's retry made the error one of no kind: the system's own error, with its number, is taken out of the report and carried through (`system_error`). With no root held, a link whose text ends in `/` or `/.` is put to the kernel.

## Guard proof
- `an_alias_asking_for_a_directory_is_refused_in_the_kernels_word` — twenty-four cases: `/` or `/.`, on the outer link or the inner, at nothing, at a file, at a directory, with `openat2` and without: opening to write is the kernel's plain write open, creating is its creating open for `/.`, a resume's acquisition is refused, the no-root way is the kernel's, and nothing is changed.
- Red at the base ("`/` inner, absent: to make: None"). The text judged first again: red ("left 20 right 2"). The retry's error without a kind: red. The no-root way saying `ENOTDIR`: red. Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/resume.rs`, `mod.rs`.

## Known gaps
- Linux's code alone: off Linux none of it runs, and every new guard is Linux's. Not run on macOS or Windows (cross-target lint only).
- Not guaranteed by any walk made outside the kernel, this one included: a directory between the root and the one held, moved out of the root after the walk passed it, takes the held directory with it (the `openat2` path, where the kernel has it, is not affected).
- Where a link's text ends in a bare `/`, the kernel's creating open says `EISDIR` whatever stands there; blit says `ENOENT`, `ENOTDIR` or `EISDIR`. It is refused either way and nothing is made.
- Off Linux a link whose text ends in `/` or `/.` is still `ENOTDIR`.
