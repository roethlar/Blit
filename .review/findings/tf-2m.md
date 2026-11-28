# tf-2m: every read a mirror's pass makes of its destination is beneath the root it holds

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (mirror's pass reads beneath the …`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D10 — the last of it this machine can run. `tf-2i` started `mirror`'s deletions from the root the run holds and `tf-2l` its plan; three reads of the destination were still made by its PATH as the pass began. On a disk that folds case or normalizes names, a path exchanged at that moment hid the spelling an excluded entry is stored under (`Cache` for `--exclude cache`), and the entry was planned and deleted beneath the held root where the filter decides what may be deleted.

## What
- **One way to read the destination in the pass** (`DestinationDisk`): beneath the root the pass holds where it holds one — by name, a directory at a time, never through a link — and by path, exactly as before, where it holds none (a sink that holds no filesystem, a destination that is one file, Windows).
- Read through it now: the destination's own spellings of pruned paths; the probe of whether the destination folds, for the held root's own entries; the stored spelling of a plain excluded name, asked for each directory the walk visits; and the look that keeps a directory holding what the filter leaves out (`keep_dirs_holding_left_out_entries`).
- **Every read the pass makes of its destination is now beneath the root it holds, but two that keep their path on purpose**: the check before the plan — it IS the question whether the path still names the root held — and the fold probe's fallback, which asks the directories ABOVE the root when none of its entries answers (they are no part of the destination).
- A look beneath a hold keeps the directories on its way to the last entry, at most ten of them (the walk's own bound), and opens only the names the next look does not share: without it each look on a folding disk opened the whole way from the root.
- **Cost**: none measured. A `mirror` with nothing to do, alternating runs against master's head, medians in ms — 46,000 files: 290 → 291, with an `--exclude` 315 → 309; 500,000 files: 3593 → 3439, with an `--exclude` 3709 → 3642; on a folding disk, 946 directories with an `--exclude`: 58 → 58. System calls: the pass's start makes one call fewer for each listing of the root; **on a disk that folds, a plain excluded name costs two calls more for each directory visited** (an open, its close and a look by name, where there was one look by path).

## Guard proof
- `transfer_session::scope_tests` (Unix). Each asks the filesystem its temporary directory is on whether it folds, runs its whole case where it does, and where it does not runs what is true anywhere and says on standard error that the folding case was not run. After the check before the plan the root's path is given to another directory, to a link out, and (where it folds) to a directory that does not fold; each with a control: `an_excluded_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names`, `a_pruned_entry_stored_in_another_spelling_is_kept_whatever_the_roots_path_names`, `a_planned_directory_is_kept_only_for_what_it_holds_beneath_the_root_held` (any filesystem), `a_source_name_the_destination_stores_in_another_spelling_is_kept_whatever_the_roots_path_names` (the pairing's other direction, `tf-2l`'s unguarded case).
- `rooted::tests`: `a_listing_or_a_look_beneath_a_hold_is_never_through_a_link_at_its_name`, `looks_beneath_a_hold_keep_their_way_within_a_bound`.
- **Where they ran**: the whole suite on tmpfs and on Btrfs (the three folding guards said their folding case was not run) and under `scripts/linux/fold-run.sh` (no such notice: every case ran; one failure, the known one of a setgid directory).
- The agent's mutations, under the folding run and on tmpfs: each of the five reads made by path again — red where the filesystem folds (the planned-directory one on tmpfs too); and each of the three refusals to follow a link it adds or relies on, taken out — red in the unit guards.
- **The working agent's own.** A look beneath a hold going on from the directory of the look before, whatever way the two share (the kept way never cut back) — `looks_beneath_a_hold_keep_their_way_within_a_bound` red. The pass reading its destination's spellings by path whatever it holds — run on a filesystem that folds case: the excluded-entry guard and the pruned-entry guard red; on tmpfs the same guards said their folding case was not run. Restored: green both ways. The removed lines were read: each is a look or a canonicalize by path, kept for the pass that holds nothing.

## Files changed
- `crates/blit-core/src/transfers/filter.rs`, `rooted.rs`, `mirror_planner.rs`, `transfer_session/mod.rs`, `transfer_session/scope_tests.rs` (new).
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **Windows reads all of it by path, and NTFS folds case: the fault stands there.** Blocked on a host.
- macOS: compiled and linted only; APFS folds, so the guards' folding cases would run there.
- The folding guards do not run their folding case in the ordinary gate (tmpfs and Btrfs keep case apart): they are run under `scripts/linux/fold-run.sh`, by hand.
- The guard of a directory that does not fold inside one that does needs a filesystem that offers it; only the casefold tmpfs does here.
- The source side reads the SOURCE by path when it respells an absolute `--exclude` typed in another case, as the filter is built: an exchange there can have an excluded entry copied; it cannot delete anything.
