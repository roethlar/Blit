# cr-alr1-1: the containment check judges a deep alias as the opener does

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-alr1-1`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"A valid deep alias still aborts the transfer. I ran `blit copy` and `blit copy --resume` against an existing file more than 4,400 pathname bytes below the root, reachable through a short alias. Both exited 1 with `PROTOCOL_VIOLATION` and left the file unchanged. Manifest validation calls `canonicalize` first and treats `ENAMETOOLONG` as an escape."

## Intake
Admitted (alias-path-too-long incomplete: the opener was mended, the check before it was not).

## What
`verify_contained`, on Linux, and only when `canonicalize` says the name is too long, judges by descriptors (`lies_within`, on `reach` — the opener's own walk, now one function shared with `real_place`), the root known by its identity. Where that walk says "not there" or "not a directory" the name above is tried, as before. Nothing is added to the ordinary case.

## Guard proof
- `path_safety::containment_tests::a_target_deeper_than_a_path_can_say_is_judged_as_the_kernel_reaches_it` — first that `canonicalize` does say `ENAMETOOLONG` while the kernel's own open succeeds; then a file that is there, one that is not, directories that are not (each within), and a deep place outside (an escape). At the command: `a_copy_writes_through_an_alias_deeper_than_a_path_can_say` (`copy` and `copy --resume`): exit 0, the bytes landed through the alias.
- Red at the base: exit 1, `PROTOCOL_VIOLATION`. The fallback off: both red. Restored: green.

## Files changed
- `crates/blit-core/src/path_safety.rs` (`verify_contained`), `copy/file_copy/resume.rs` (`reach`, `Reached`, `lies_within`), `copy/mod.rs`, `crates/blit-cli/tests/destination_alias.rs`.

## Known gaps
- Linux's code alone: off Linux none of it runs, and every new guard is Linux's. Not run on macOS or Windows (cross-target lint only).
- Not guaranteed by any walk made outside the kernel, this one included: a directory between the root and the one held, moved out of the root after the walk passed it, takes the held directory with it (the `openat2` path, where the kernel has it, is not affected).
- **One lookup error at the destination still ends a whole run** — any error of `canonicalize` but "not there" and "not a directory" is taken for an escape: `dst/entry` a chain of 43 links, `blit copy --retries 0 src/ dst/`: exit 1, `PROTOCOL_VIOLATION`, and the other file is never copied (the agent's run). It is `dest-link-out-ends-run`'s cause, and goes with it.
- Off Linux the check is `canonicalize` alone; macOS's limit is 1,024 bytes, so a deep alias there probably still ends the run (not run).
- A destination root that is itself deeper than a path can say is not handled (`canonical_dest_root`).
