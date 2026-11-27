# cr-alr1-5: a link the system would not follow is followed

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`

## Evidence
"Preserve the kernel's permission to follow a link. Linux can allow reading a symlink's text while denying traversal under `fs.protected_symlinks`. The fallback reads an inner link and opens its expanded target, so the public opener can accept a path the kernel would refuse with `EACCES`. Require the kernel's traversal decision in the fallback." (`resume.rs`, the fallback's read of a link.)

## Intake
Admitted: Where the system lets a link's text be read but refuses to follow it (`fs.protected_symlinks`), the fallback reads the text and opens what it names (read from the code by the reviewer).

## The fix to be made
The fallback asks the system whether the link may be followed, and refuses as it would.

## Known gaps
- Not fixed.
