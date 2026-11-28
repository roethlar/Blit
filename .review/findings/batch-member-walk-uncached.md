# batch-member-walk-uncached: the writers walked each member of a small-file batch from the filesystem's root

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix batch-member-walk-uncached: a small-file batch's members…`)
**Reviewer**: none — found and named by the Opus 5.5 agent that fixed `diff-resolve-uncached`, fixed by it in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Left open by `diff-resolve-uncached` (the ledger's F96): the writers of a small-file batch checked each member's place by `verify_contained` — a walk from the filesystem's root for every small file. Measured on fresh copies, summed over the sink's workers: 29 µs a member; 752 ms for 46,000 files locally, 9.7 s for 500,000.

## Fix
- `write_tar_shard_payload` and `write_file_payload` check through the sink's `ContainedPathCache`, under exactly `diff-resolve-uncached`'s rules: each part of a member's way looked at without following, a symlink leaf the full walk, a refusal never cached, the mode told by the sink.
- **Where nothing is held — Windows — a place below a directory not made yet takes its own walk, as it did.** The agent's first cut let the proof of the deepest directory that stands answer there; for a first directory not made yet that is the destination root's own proof, made once, with nothing of the root read again — so a destination root whose path was given to a link elsewhere in the middle of a run was believed for most of a fresh tree, where each such entry's walk had refused it. It was about twice as fast (below) and was sent back by the working agent: where every write is by path, that walk is what re-resolves the destination's own path. Whether Windows takes that speed is the owner's (the batch's twenty-seventh question).
- **A race closed with it** (from `diff-resolve-uncached`, easier to meet since the lanes): a checker that found an anchor unproven threw away whatever proof it then found in the cell — sometimes one another checker had just made — and walked again: more walks than checkers. A proof that matches what was just read is used; only one made for another shape goes. Verdicts are unchanged.

## Measurements (the agent's; release, Btrfs, alternating, five runs, medians in ms)
- Fresh, the root held, before / after `checker-dial-cheap-checks` / after this: 46,000 files — local 697 / 665 / 491, push 659 / 673 / 545, pull 578 / 592 / 548; 500,000 files — local 7190 / 5952 / 5267, push 7932 / 7990 / 5848, pull 7618 / 7683 / 5812; 20,000 directories with a file each — local 652 / 424 / 380, push 425 / 426 / 372, pull 430 / 432 / 401. Nothing-to-do runs do not move: no batch is written.
- **Fresh, nothing held (forced on Linux), before / with the older proof answering (not landed) / as landed**: 46,000 files — local 737 / 453 / 567, push 977 / 497 / 943, pull 895 / 495 / 879; 500,000 files — local 7075 / 5615 / 6189, push 9784 / 5707 / 9562, pull 10102 / 5667 / 9882; 20,000 × 1 — local 536 / 392 / 451, push 931 / 379 / 935, pull 925 / 387 / 928.
- System calls for a member at depth d: a walk of the whole path before; d + 1 looks where the root is held.

## Guard proof
- `the_batch_writers_cached_verdicts_are_their_uncached_ones` (a tar shard's members and a file payload's, both modes, every case of the cache's differential guard); `a_batch_member_whose_place_a_link_came_to_after_its_proof_fails_alone` (each site, both modes); `the_roots_path_given_away_is_seen_below_a_part_not_there_where_nothing_is_held` and `a_batch_member_below_a_part_not_there_sees_the_roots_path_given_away` (the root proven, its path given to a link to an empty directory elsewhere, then `a/b/f`: refused where nothing is held; where the root is held, made beneath the hold); `a_place_not_there_yet_takes_its_own_walk_where_nothing_is_held`.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one) — 2808 passed over 88 binaries where master's was 2801. Windows and macOS: compiled and linted, not run.
- The agent's mutations, red: a file payload answered by its name alone; a tar member's refusal ignored; the older proof answering a place not there (the sent-back rule put back: red in four guards — on Linux the write was still stopped by the parent maker's own check, which Windows does not have); a file payload written by its path. Green and no hole: a member answered for another place — the cache joins the same path the extraction does, so that arm cannot be reached; kept as a second line.
- **The working agent's own**: with `checker-dial-cheap-checks`'s.

## Files changed
- `crates/blit-core/src/remote/transfer/sink.rs`, `path_safety.rs`.
- `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- **Windows: a fresh copy through a daemon is no faster for this** (its places below a directory not made yet walk as before), and the speed it could have is the owner's question.
- Where nothing is held, a file directly in the destination root is answered by the root's own proof with nothing of the root read again — sf-3d's rule, older than this work. Reading the root's own shape for each entry there would cost one look an entry and would notice a root that became a link, not an ancestor exchanged above it; no guard covers either. Noted, not built.
- With nothing held, a tree with many directories and nothing to do still costs one walk a directory (20,000 × 1 pushed: about 410 ms against 304 held).
