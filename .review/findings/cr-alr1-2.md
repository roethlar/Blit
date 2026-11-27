# cr-alr1-2: an alias followed by directories still to be made no longer copies

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`

## Evidence
"Recursive parent creation regressed. When an alias led into an existing destination directory followed by two missing directories, both CLI modes copied the file with the base resolver. Both exited 2 with `ENOENT` at head. Carry the directory-creation intent into the walk so it can create the missing suffix under a verified parent." (`crates/blit-core/src/copy/file_copy/resume.rs`, the walk.)

## Intake
Admitted: **A regression of alias-path-too-long (`44833824`)**: an alias into an existing destination directory, followed by two directories that are not there yet, copied before that fix and fails now.

## The fix to be made
The walk is told that directories are to be made, and makes the missing ones beneath the parent it verified.

## Known gaps
- Not fixed.
