# tf-2c: each entry mirror deletes is removed in its own directory, never through a link

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (mirror's deletion by held parent…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, D10: `mirror` checked each entry it meant to delete by its whole path and then deleted it by that path. A directory on the way exchanged for a link between the two had what the link led to deleted — outside the destination.

## What
- `deletion::execute_deletion_plan_beneath`, used by `mirror`'s delete pass. On Unix: the destination's root is checked once for the pass, and each entry is then removed by its NAME in the directory that holds it, that directory reached from the root a name at a time and held, never through a link (the same passage `rm` and `find -delete` use). A link is removed as the link it is; nothing is removed through one. A directory that is not empty is passed over as before.
- A directory on the way that has become a link ends the delete pass with an error, as a refused containment check did before; nothing the link leads to is touched.

## Guard proof
- `a_planned_removal_is_never_made_through_a_link_put_on_its_way` and, through a session, `mirror_delete_pass_never_removes_through_a_link_put_on_the_way`: a directory exchanged for a link after the plan was made, and the file outside still there. `a_planned_removal_beneath_the_root_removes_by_name` is the control; `mirror_delete_pass_containment_check_gates_every_deletion` still holds.
- The agent's mutation: the check and the removal by path — both red, the file outside deleted. The working agent's own: the delete pass sent back to the removal by path — the session's guard red; restored, green.

## Files changed
- `crates/blit-core/src/deletion.rs`, `transfer_session/mod.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **A link come onto the way ends the delete pass**; it does not fail that one entry and go on. To do that a run must be able to report each deletion it could not make, which nothing carries yet (the plan's D9, slice 4) — put to the owner.
- **Windows holds nothing**: there a source file is still opened by its path, links and junctions followed, and what is deleted or written is reached by its path. Blocked on a host; no Windows behaviour was written.
- The guards are Unix's and ran on Linux; macOS's CI is their first run there — the walk a name at a time is macOS's only way.
