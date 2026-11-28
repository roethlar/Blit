# tf-2l: a mirror's plan is walked beneath the very directory its deletions start from

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (mirror's plan from the held root…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own, stacked on what had landed meanwhile and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D10 — the gap `tf-2i` left: `mirror`'s deletions started from the root the run holds, but the PLAN of them was made by walking the root reached by its path again as the walk began. A path exchanged between the check before the plan and the walk had a plan of another tree applied beneath the held root.

## What
- Where the pass holds its root, the plan is walked beneath that very directory (`deletion::the_root_held_to_plan`: a copy of the held descriptor, or — where part of the root was not there when it was held — those names, each opened in the one before and never through a link). The plan and the removals are of one directory by construction.
- **Two looks the pass makes moved beneath the hold with it**: the look that keeps a file the run claimed (TRANSFER_RULINGS T2) — by path, another file could answer for it, and the claimed file was deleted; and the probe that pairs a source spelling with the destination's own.
- **The check before the plan stays**: it is what says the refusal (`tf-2i`), and with it removed the three guards that ask that NOTHING be deleted go red.
- Where nothing is held — a sink that holds no filesystem, a destination that is one file, off Unix — the pass is exactly as it was.
- System calls for a pass: the walk's start was an open of the root by its whole path; it is a copy of the held descriptor, and an open for each name of the root not there when it was held. For each entry: unchanged.

## Guard proof
- `a_mirror_plan_is_made_of_the_root_held_whatever_its_path_names_after_the_check` (each way a destination reaches a place; the path given to another directory, and to a link out, after the check): the held root loses what the source lacks and keeps the rest; nothing in the other directory or outside is touched. `a_mirror_plan_walked_while_its_roots_path_is_given_away_is_of_the_root_held` (the exchange in mid-walk). `every_route_plans_its_mirror_of_the_root_it_holds` (a push and a pull to a fixed root, a served push, a held destination, a local mirror). `a_file_the_run_claimed_is_looked_at_beneath_the_root_held`. `a_mirror_pairs_names_by_what_the_root_held_holds`.
- The agent's five mutations (the planner given no hold; the claimed file looked at by path; the pairing asked by path; every walk by path; the check removed) — each red in the guards that are its own.
- **The working agent's own.** A directory reached by name beneath the hold through a link (the mutation that found `tf-2k`'s second gap): every guard of this slice green, so `rooted::tests::a_way_beneath_a_hold_goes_through_no_link` was added — a root is not taken from a hold through a link, a link is not taken for it, and a look beneath a hold answers with nothing that lies outside it; red under the mutation. Restored: green. One removed line was read: the look at a claimed file by its path, replaced by the look beneath the hold.

## Files changed
- `crates/blit-core/src/deletion.rs`, `rooted.rs`, `held.rs`, `mirror_planner.rs`, `transfer_session/mod.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **The destination's own spellings of excluded and pruned names are still read by path** as the pass begins (`transfers::filter::destination_scope` and the four helpers beneath it, used outside the pass too). On a disk that folds case or normalizes names, a path exchanged at that moment hides the spelling an excluded entry is stored under (`Cache` for `--exclude cache`), and that entry is then planned and deleted beneath the held root where the filter decides what may be deleted. On a disk that keeps case apart the exclude's own text matches and nothing is read. Admitted as the slice's next piece (`tf-2m`).
- With a filter, the look that keeps a directory holding left-out entries is still by path: a path exchanged under it can leave an empty directory behind, never delete wrongly (the removal is of an empty directory only, by name beneath the hold).
- The pairing's other direction — a pair the held root has, not found, and the source's own file deleted under the destination's spelling — needs a disk that folds and has no guard.
- The delegated route's guard is its core-side form: the daemon crate cannot reach the core's seam.
- Windows: by its path, as before (by reading). macOS: compiled and linted only.
