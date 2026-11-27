# cr-alr1-3: the error for a missing leaf depends on which link holds `/.`

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`

## Evidence
"The reported error depends on which link contains `/.`. For an absent leaf, Linux returned `ENOENT` in both spellings. With `/.` on the outer link, Blit returned `ENOTDIR`. With it on the inner link, the write opener returned `ENOENT`, but the creation retry converted it to `ErrorKind::Other`. Resolve the directory requirement at lookup and preserve the underlying I/O error through the retry." (`resume.rs`, the outer link's check; `mod.rs`, the creation retry.)

## Intake
Admitted: For a leaf that is not there the system says `ENOENT` whichever link carries a `/.`; blit says `ENOTDIR` for one, and through the creation retry an error of no kind for the other (alias-kernel-words incomplete).

## The fix to be made
Whether a directory is required is settled at the lookup, and the system's own error reaches the caller through the retry.

## Known gaps
- Not fixed.
