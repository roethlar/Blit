# local-move-loses-uncarried: a `move` from this machine deleted what it never carried, and reported success

**Severity**: HIGH — data was destroyed while the command exited 0: every link in the source (its target's text is the data), every special file, and whatever a filter-free transfer does not carry.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix local-move-loses-uncarried`)
**Reviewer**: none — found 2026-11-27 by the reading made for `docs/plan/TREE_FIDELITY.md`, then measured; written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); `tree-fidelity-plan-r1` and `-r2` (Codex) named the cases a fix must hold; for the next openreview.

## Evidence
Release build at `c8d5bbb5`, Linux, `blit move -y src/ dst/`, both local:
- the source: `a.txt`; `link-to-file -> a.txt`; `link-to-dir -> sub`; `onlylinks/out -> ../elsewhere/target.txt`; `dangling -> nowhere`; `sub/empty/`;
- the run: `Copied: 1 file(s), 5 B`, **exit 0**; the destination held `a.txt` alone; the source was gone, all of it.
- **The same on a push to a daemon** (`remove_dir_all` at a second site; the push guard exits 0 where it must exit 1 with the old removal put back). A source that was itself a link to a file: `Copied: 0`, the link deleted, exit 0.
- A move whose source is on a daemon already removed by an account of what it sent, and left a link, exit 1.

## Intake
Admitted 2026-11-27 — the fault the owner named on 2026-11-26, in the one verb whose purpose is to delete.

## What
- **One rule on every route: a move removes what its sessions sent, and nothing else**, by the account a daemon's move already kept (`blit_core::moved`). The session's source end now keeps that account for every move, whichever end began the session; where this machine is the source, its ticket comes back in the session's own summary (`LocalMirrorSummary.source_ticket`, the push summary), from the first pass and every retry pass, and the removal presents them all (`admin::rm::delete_local_path`, the function the daemon now calls too).
- **A file** goes only while it is still the file the walk read — size, time, the time it was last changed, device and number; one changed, replaced or added since stays and is named.
- **A link** of any kind stays, never followed: `cannot remove '…': it is a symbolic link, which a move does not carry`. **A special file** stays. Exit 1, each entry named (64 at most, then a count).
- **A directory** goes once it is empty, by a removal of itself alone, and only if the walk read it: one that arrived since, or was put in place of one read, stays and is named. (Before, on the daemon's routes too, every empty directory went.)
- **While any file failed to land, nothing is removed at all** — the owner's rule of D-2026-07-30-1, which stood before this change and stands after it.
- `move link/ dst/` — a link typed as a directory — is refused before anything is copied on this machine too, in the words a daemon has for it.
- No proto change and no contract number: the field that asks a source to keep its account (v21) is now also set on a push, where the daemon's end ignores it.

## Guard proof
- The finding's own tree, moved locally (`a_local_move_removes_what_it_carried_and_leaves_what_it_did_not`) and pushed to a daemon (`a_move_to_a_daemon_removes_what_it_sent_and_leaves_what_it_did_not`): the file is at the destination, every link is at the source with its target's text, exit 1, each left entry named. With files alone the source goes whole, exit 0; one file; a special file left; `--dry-run` refused and nothing removed; `link/` refused before copying.
- At the core, on a prepared tree and after real sessions with a failed write and the retry that lands it (`a_local_moves_removal_takes_what_was_sent_and_nothing_else`, `…after_a_retry_takes_only_what_its_sessions_sent`): a failed file two directories down stays with every directory above it; a link retargeted after the scan stays with its new target; a directory that arrived after the scan, and one put in place of one read, stay.
- The agent's mutations, each restored from a saved copy: `remove_dir_all` put back at both sites (the finding's guard, the special file's, the single file's and the push's red); a directory removed whenever empty (both core guards and the daemon's red); `delete_local_path` made `remove_dir_all` (both core guards red); the `link/` refusal off (its guard red).
- The working agent's own: the removal made whole again in `remove_local_source` — three guards red; restored, 13 and 16 green. The touched binaries also pass on a filesystem that folds case (`scripts/linux/fold-run.sh`) and on Btrfs.

## Files changed
- `crates/blit-cli/src/transfers/mod.rs`, `local.rs`, `remote.rs` — the two removals, the tickets of every pass.
- `crates/blit-core/src/admin/rm.rs`, `deletion.rs`, `moved.rs` — the one removal and its reasons, directories in the account.
- `crates/blit-core/src/remote/transfer/source.rs`, `session_client.rs`, `transfer_session/local.rs`, `transfer_session/mod.rs`, `transfers/remote.rs` — the account kept at the source end of every move.
- `crates/blit-daemon/src/service/admin.rs`, `transfer.rs` — the daemon calls the shared function.
- `crates/blit-cli/tests/local_move_semantics.rs`, `remote_move.rs`, `push_session_cutover.rs`, `common/mod.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `README.md`, `docs/STATE.md` — the words.

## Known gaps
- **An empty directory is still at neither end after a move**: no transfer carries one, and a move removes it once it is empty. That is the daemon's rule, now every route's, and stays until `TREE_FIDELITY.md` carries directories.
- A link kept at the source can be left dangling: `link-to-dir -> sub` stays while `sub`, which held only an empty directory, goes.
- The two guards of a failed delivery at the command (`move_refuses_source_deletion_while_a_file_failed_to_land`, and the push's new one) do not go red when the removal is made whole again: the gate of D-2026-07-30-1 refuses first. The core guards are the ones that bite there.
- A directory is told to be the one read by its name, device and number just before it is removed: a short window between the look and the removal.
- Not run on Windows or macOS (cross-target lint only): there a directory is matched by its path alone and a file by size and time, and the link fixtures need the right to make links.
- **The core crate's public face grew**: `PushExecution.source_removed_after`, `PushSessionOptions.source_removed_after`, `LocalMirrorOptions.source_removed_after`, `LocalMirrorSummary.source_ticket`, `MetKind::Directory` — a front end that builds those structures by naming every field, or matches every `MetKind`, must be rebuilt (`BlitAdmin_UIs`).
- `move`'s one-line help still reads "copy + remove source".
