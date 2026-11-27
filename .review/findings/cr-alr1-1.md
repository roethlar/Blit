# cr-alr1-1: a valid deep alias still ends the transfer

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`

## Evidence
"A valid deep alias still aborts the transfer. I ran `blit copy` and `blit copy --resume` against an existing file more than 4,400 pathname bytes below the root, reachable through a short alias. Both exited 1 with `PROTOCOL_VIOLATION` and left the file unchanged. Manifest validation calls `canonicalize` first and treats `ENAMETOOLONG` as an escape. Use descriptor-relative containment there too, and run this guard through both CLI modes." (`crates/blit-core/src/path_safety.rs`, the containment check; the present guard is at the opener only.)

## Intake
Admitted: An alias to a place beneath the root deeper than `PATH_MAX` is opened rightly now, but the manifest's own check refuses the path first and ends the whole run (alias-path-too-long incomplete).

## The fix to be made
The manifest's containment check walks by descriptor as the opener does; the guard runs through `copy` and `copy --resume` at the command.

## Known gaps
- Not fixed.
