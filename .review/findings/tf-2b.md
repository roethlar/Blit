# tf-2b: a link put at an entry's place after the comparison fails that entry alone

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TREE_FIDELITY slice 2 (the writers' checks): a link put…`)
**Reviewer**: none — a plan's slice (`docs/plan/TREE_FIDELITY.md`, slice 2), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
Slice 2, and the known gap `dest-link-out-ends-run` left: a symbolic link leading out of the destination that came to an entry's place AFTER the comparison — something else changing the destination during the run — still ended the whole session at the writers' own checks.

## What
- Every writer tells such a refusal by its type (`path_safety::Uncontained`, through `entry_refused`) and fails the entry alone, with the comparison's own words for it: the streamed record (drained and failed when it completes), a file's payload, each member of a pack of small files, and the three steps of a resume. Nothing is written there or through the link; the rest lands; exit 2.
- A path the peer sent that is ITSELF hostile is still the session's fault, as before.
- (The write that follows the check was beneath the held root on Linux already.)

## Guard proof
- `a_link_put_at_an_entrys_place_after_the_comparison_fails_that_entry_alone` — over the wire in both layouts (a member of a pack and a streamed file) and locally — and `a_link_put_at_a_resumed_entrys_place_after_the_comparison_fails_that_entry_alone`: the entries named as failed, nothing written outside, the rest landed. Five tests changed in place to the rule (the entry is refused, not the session): `fs_sink_refuses_a_parent_swapped_for_an_escape_symlink`, `fs_sink_refuses_an_escaping_symlink_leaf_under_a_cached_parent`, `fs_sink_rejects_write_through_pre_existing_escape_symlink`, `fs_sink_write_payload_file_rejects_escape`, `fs_sink_write_payload_tar_shard_rejects_escape`.
- The agent's mutation: no refusal told as an entry's — eight red, the session ending as it used to. The working agent's own: the first resume writer alone ending the session again — the resumed guard red, the others green; restored, green.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`, `transfer_session/mod.rs`, `local.rs`.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `.review/findings/dest-link-out-ends-run.md` — the words.

## Known gaps
- **Off Linux the write after the check is still made by name**: on macOS and Windows a link that comes between the writer's check and its write is followed. (The held parent for macOS is the part of this slice not yet built.)
- A file made and then refused is removed by its path after a look at what it is; the moment between the look and the removal is not closed.
- A peer of the build before, as the destination, still ends the run on such a link; no message changed.
- Unix guards, run on Linux; the rule compiles for Windows and was not run there.
