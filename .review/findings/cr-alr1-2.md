# cr-alr1-2: an alias's missing directories are the walk's to make

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-alr1-2`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Recursive parent creation regressed. When an alias led into an existing destination directory followed by two missing directories, both CLI modes copied the file with the base resolver. Both exited 2 with `ENOENT` at head."

## Intake
Admitted as a regression. **Corrected by the fix's agent, from the code**: the rule that refused came in with cr-ecm43-1 (`999b3f01`), which alias-path-too-long (`44833824`) only carried on; the review's base, `34c77a48`, still made the directories.

## What
`real_place` refused, with `ENOENT`, any name that was not there when more names followed it. It now stops at the first name that is not there and hands that name and the rest to the walk: where directories are to be made the walk makes them beneath the root; where a file is opened the walk says the kernel's `ENOENT`; outside the root nothing is made.

## Guard proof
- `mode_tests::the_directories_an_alias_names_are_made_beneath_the_root`, with `openat2` and without — and the file opened before the directories exist gets the `ENOENT` the kernel gives; at the command, `a_copy_makes_the_directories_an_alias_names` (`copy` and `copy --resume`; new `crates/blit-cli/tests/destination_alias.rs`).
- Red at the base: "made: No such file or directory"; the command exit 2. The missing-name branch made `ENOENT` again: both red. Restored: green. Also on Btrfs and on a filesystem that folds case.

## Files changed
- `crates/blit-core/src/copy/file_copy/resume.rs` (`real_place`, `Walk::splice`, `Walk::alias_place`), `mod.rs` (the guard), `crates/blit-cli/tests/destination_alias.rs` (new, Linux).

## Known gaps
- Linux's code alone: off Linux none of it runs, and every new guard is Linux's. Not run on macOS or Windows (cross-target lint only).
- Not guaranteed by any walk made outside the kernel, this one included: a directory between the root and the one held, moved out of the root after the walk passed it, takes the held directory with it (the `openat2` path, where the kernel has it, is not affected).
- Off Linux, making directories through an alias whose target is not there fails, before this fix and after.
