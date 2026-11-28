# tf-2i: a mirror deletes beneath the destination the run holds, and nothing where that destination's path has been given to something else

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (mirror's delete pass from the he…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own, stacked on what had landed meanwhile and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D10: `mirror`'s delete pass reached its root again by its PATH as the pass began. Made to happen with seams: a root whose path was given to another directory after the run took hold of it had THAT directory's files deleted — on a served push, a pull, a push to a fixed root and a local mirror; and on a **served push**, where the session takes its canonical root after the resolver has run, a link out of the module put at the path had a file **outside the module** deleted.

## What
- The session asks its sink for the root it holds (`TransferSink::held_root`, `None` by default) where the delete pass begins.
- **Before the plan is made** the root's path must still lead to the directory held (`deletion::the_root_is_the_one_held`: the device and inode of the directory reached from the held descriptor, a name at a time and never through a link, against what the path names). Otherwise the pass is refused, **nothing is deleted anywhere**, and the run ends as an error: "… is no longer the directory this run holds: something else has been put at its path" — the one new message.
- The removals go beneath the held directory itself (`execute_deletion_plan_held`, `Remover::held`), from a copy of its descriptor.
- What each route holds: a served push, its resolver's hold; a delegated pull, `tf-2h`'s; a pull at the command and a push to a fixed root, a hold taken when the sink is made; a local mirror, one taken before the scan.
- **A check by path is dropped only where a hold stands in its place.** With a hold, the pass no longer runs `verify_contained` and `canonical_target_path` on the root's path (two canonicalizes): the hold was judged where it was taken, and the identity check above is what the pass asks now. With no hold — a sink that holds no filesystem, a destination that is one file, a root that could not be resolved, any system that is not Unix — the pass is exactly as it was, both checks included.
- System calls for a pass with a hold: an `fstat`, a `stat`, an open for each name of the root not there when it was held, one `dup` — where two canonicalizes and an open for each name of the path were made. For each entry: unchanged.

## Guard proof
- Each way a destination reaches a place: `a_served_mirror_deletes_nothing_in_what_took_its_roots_path`, `a_mirror_deletes_nothing_in_what_took_the_path_of_the_root_it_held` (both initiator roles), `a_local_mirror_deletes_nothing_in_what_took_the_path_of_its_root` — which now also asserts that the run ENDS AS AN ERROR (added by the working agent: the manual says so); `a_mirror_pass_removes_beneath_the_root_it_holds_not_its_path`; `delegated_session_e2e::a_delegated_mirror_deletes_nothing_in_what_took_its_destinations_path` (the real service).
- The agent's mutations: no hold passed (the impostor's file deleted; on the served push the file outside); the check before the plan removed (the held root's own file deleted by a plan made of another directory); the removal begun from the path — each red.
- The working agent's own, on the stacked tree: the root taken for the one held when it is merely on the same filesystem (the inode not compared) — all three session guards and the daemon's red. Restored: green.
- The agent's first commit of this slice overflowed an existing guard, `stack_budget::a_pull_shaped_destination_session_fits_the_stack_budget_in_stream` (the hold kept alive for the whole session); its second asks the sink only where the pass begins. They land as this one commit.

## Files changed
- `crates/blit-core/src/deletion.rs`, `transfer_session/mod.rs`, `remote/transfer/sink.rs`, `copy/`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **The plan is still made by a walk by path.** A path exchanged during that walk and put back has a plan of something else applied beneath the held root (never outside it). It goes with the walk at the source.
- The refusal reaches a person as an internal session error with the words above.
- The removal walk has one way on every Unix (a name at a time), so the each-way switch exercises the writers' way only.
- **`stack_budget` is at its edge on master**: the in-stream pull-shaped destination passes at 256 KiB and overflows at 254 (Linux, debug). Any growth of the destination session's frame trips it.
- Windows: by its path, as before (by reading). macOS: compiled and linted only.
