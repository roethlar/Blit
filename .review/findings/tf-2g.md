# tf-2g: a file a write made and then refused is removed by its name in the directory that holds it

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (a made file's removal by held pa…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D5: a file a write made and then refused — or left failed — was removed by its PATH after a look at what it was. A directory on the way exchanged for a link between the look and the removal had the file of that name OUTSIDE removed.

## What
- The parent is reached beneath the held root first, and both the look and the removal are made in that held directory: the file's identity is read there, and it is unlinked there, only while it is still the file that was made (`MadeAt::remove_if_mine`, `Resolved::remove_if`). The settle paths of a failed target go the same way (`HeldName` in the sink): a name whose parent cannot be reached beneath the root is looked at and removed by nothing.

## Guard proof
- `held_parent_tests::a_file_made_and_refused_is_removed_in_its_held_parent`; `cr_win_1_tests::a_failed_targets_removal_is_never_made_through_a_link` — each way; the seam exchanges the directory for a link out, where a file of the same name stands, between the look and the removal.
- The agent's mutations: the opener removing by path (the made file was left: the look through the link saw another); the settle by path (the file OUTSIDE was removed) — each red.
- The working agent's own: **one that found a gap** — a made file's name removed in its held parent whatever stands there now passed every guard (the older guard of that rule, `a_file_put_where_a_refused_one_was_made_is_kept`, goes by path, where no root is held). The working agent added `held_parent_tests::a_file_put_where_the_made_one_stood_is_not_removed` (each way: another file moved over the made one before the removal stays), and with it the mutation is red. Restored: green.

## Files changed
- `crates/blit-core/src/copy/file_copy/mod.rs`, `resume.rs`, `copy/mod.rs`, `remote/transfer/sink.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md` — the words.

## Known gaps — what of slice 2 is still NOT built
- **The walk at the source** goes by path. A check that costs nothing cannot close it (the walker opens each directory by its path before it yields it). Designed, not built: a walk by descriptor from the held root in place of the path walk on Unix — the same calls or fewer — which changes the type of an entry's metadata for every consumer (the manifest, the mirror's plan, `check`, `scan`, `move`).
- **A listing's start** is judged by path and then reached by descriptor (an exchange in between is an error, never a way out). Designed: resolve it beneath the module's held root; it needs the walk's "leads out" as a type of its own.
- The moment between the look and the unlink inside the ONE held directory stays open: there is no removal by identity.
- **Windows holds nothing**: files are made, opened and removed by path there, links and junctions followed, as before. No Windows behaviour was written; it compiles and lints.
- **macOS has not run any of this.** Its way — a name at a time, no kernel walk — was run here on Linux with `openat2` switched off, in every guard; macOS's CI is its first run there.
