# cr-alr1-5: a link is followed only where the kernel would follow it

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-alr1-5`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `alias-r1` over `34c77a48..6fa23874`, `crates/blit-core/src/copy/file_copy/mod.rs` and `resume.rs` alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/alias-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Preserve the kernel's permission to follow a link. Linux can allow reading a symlink's text while denying traversal under `fs.protected_symlinks`. The fallback reads an inner link and opens its expanded target, so the public opener can accept a path the kernel would refuse with `EACCES`."

## Intake
Admitted (read from the code by the reviewer; shown by the fix's guard, which found blit writing where the kernel refuses).

## What
- **What the kernel does, measured**: `fs.protected_symlinks` judges only a *trailing* link — the last name of a path, and the last name of a trailing link's text. A protected link on the way to a name is followed. So the question is put where the kernel puts it and nowhere else.
- `may_follow(dir, name)` asks the kernel (a look at the name that follows the link) at the trailing link, in the walk's loop and before the link's text is read; a refusal of permission is the walk's refusal, and any other error is left for the walk to meet in its own words. One answer covers the chain, an alias's links outside the root among them. With no root held the same question is asked. A link on the way is not asked about, as the kernel does not.

## Guard proof
- `a_link_the_kernel_will_not_follow_is_not_followed`: links owned by another user are made without root (a user namespace with subordinate ids, in sticky directories); five paths are each compared with the kernel — refused with `EACCES`: an alias's link outside the root, a dangling one, a link at the name inside the root; followed: a protected link on the way, and an alias whose protected link is on the way — with `openat2` and without, and with no root held. Where such links cannot be made, or the kernel follows them all, the guard says why and stands down.
- Red at the base: "to write left None right Some(13)" — written where the kernel refuses. The loop's question removed: red. The no-root question removed: red there. Restored: green, on tmpfs and Btrfs.

## Files changed
- `crates/blit-core/src/copy/file_copy/resume.rs`, `mod.rs`.

## Known gaps
- Linux's code alone: off Linux none of it runs, and every new guard is Linux's. Not run on macOS or Windows (cross-target lint only).
- Not guaranteed by any walk made outside the kernel, this one included: a directory between the root and the one held, moved out of the root after the walk passed it, takes the held directory with it (the `openat2` path, where the kernel has it, is not affected).
- The guard needs subordinate ids and user namespaces: it stands down under `scripts/linux/fold-run.sh` and probably on CI's runners. A refusal by a security module (`EPERM`) is not tested.
- Between the question and the reading of a link there is an interval; in a sticky directory only the link's owner can exchange it, so the protection is not defeated by it.
- macOS has no such protection.
