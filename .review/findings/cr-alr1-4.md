# cr-alr1-4: an alias is had in the directory its resolution reached

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-alr1-4`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Preserve the verified parent through the open. `real_place` records directory identities, then returns only names for a second walk. If a directory is renamed and its name reused between walks, a copy can truncate a file in the replacement directory."

## Intake
Admitted (read from the code by the reviewer; shown by the fix's guard).

## What
- `real_place` returns the directory it reached, held open, with the names and identities of the directories below the root and the names it left for the walk (`AliasPlace`); the walk carries on from that directory (`Walk::splice`) and walks nothing by name a second time. An alias that ends exactly at a directory steps back through the walk's own identity-checked way up (`Walk::step_back`).
- A `..` inside a resolution goes back only into the directory it came down through, by identity. The first part needs it: with the directory held and no such check, the agent's mutation wrote *outside* the destination.

## Guard proof
- `an_alias_is_had_in_the_directory_it_reached` — a write that cuts the file, and the resume's resolution compared by file number, with `openat2` and without; `an_alias_goes_up_only_into_the_directory_it_came_down_through`. The seams that exchange a directory between the look and the use are compiled only in tests.
- Names walked again from the root: red, another directory's file cut short. No check of `..`: red, the open succeeded and wrote outside the destination. Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/resume.rs`, `mod.rs`.

## Known gaps
- Linux's code alone: off Linux none of it runs, and every new guard is Linux's. Not run on macOS or Windows (cross-target lint only).
- Not guaranteed by any walk made outside the kernel, this one included: a directory between the root and the one held, moved out of the root after the walk passed it, takes the held directory with it (the `openat2` path, where the kernel has it, is not affected).
