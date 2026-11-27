# cr-alr1-4: the parent that was verified is not the parent that is opened

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`

## Evidence
"Preserve the verified parent through the open. `real_place` records directory identities, then returns only names for a second walk. If a directory is renamed and its name reused between walks, a copy can truncate a file in the replacement directory. Revalidate the parent reached from the held root before writing." (`resume.rs`, `real_place`.)

## Intake
Admitted: The resolver records the identities of the directories it walked and then hands back names for a second walk: a directory renamed, and its name used again, between the two leads the copy to cut short a file in another directory (read from the code by the reviewer).

## The fix to be made
The open is made from the directory the walk verified — held, or checked again as the one it was — never from names walked a second time.

## Known gaps
- Not fixed.
