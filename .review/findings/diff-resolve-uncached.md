# diff-resolve-uncached: the destination's comparison resolved each entry's place by a walk of its own

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix diff-resolve-uncached: the destination's comparison reso…`)
**Reviewer**: none — found by the Opus 5.5 agent that built slice 3, fixed by it in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Found while slice 3 (`tf-3a`) was measured: since directories are carried, a directory is an entry, and through a daemon (push, pull, daemon to daemon) a tree of many directories got slower — 20,000 directories with one file each pushed in 975 ms where they took 561, and with nothing to do in 457 ms where it took 294. Ordinary trees did not move.

## Cause
The comparison's first step for every entry is to resolve its place inside the destination (`path_safety::safe_join_contained_named`): a `canonicalize` of the deepest part that stands, from the filesystem's root — and for a place not there yet, once more for each missing part. Measured on that tree (fresh push): 797 ms of the comparison's 875, about 18 µs an entry where nothing is there yet and 6 µs where it is. The writers already amortised that walk (`ContainedPathCache`, sf-3d); the comparison did not, and on the wire carrier it runs one entry at a time. A directory's entry cost a file's.

## Fix
- **One cache for the session's comparison and its writers.** The sink hands its cache over (`TransferSink::containment`), the wire carrier's comparison resolves through it (a blocking form, `safe_join_contained_named_blocking`), and the two hold one belief about the destination, proven once.
- **What is re-read for every entry, never cached**: the name's own validation; a look, without following, at every part on the entry's way; and the leaf — one that is a symlink always takes the full walk. **A refusal is never cached**: where a proof's walk refuses, the entry takes the full walk of its own place, and that error is its answer. So on a destination nothing changes under, every verdict is the uncached one, error for error — held to that by a differential guard.
- **Two modes, told at the sink's making, never guessed.**
  - *Where the session's writes are beneath a root it holds* (Linux and macOS, `Within::holds_a_directory`): a proof is of the **anchor** — the destination path down to the deepest symlink on the entry's way, or the root itself — with the shape it was made against. Every part below an anchor is a real directory or the first that is not there, so a whole tree of real directories is proven by one walk of its root. Such a proof lasts the session and believes two things about the past: the parts above the destination root, and that a symlink whose text is unchanged leads where it led. Every write there is made beneath the root held and refuses a way out, so a change after a proof fails the one entry it meets and nothing is written outside.
  - *Where nothing is held* (**Windows**, where every write is still by path; a root that could not be opened): a proof is what sf-3d's was — of one parent directory, by the full walk of that parent — and nothing is believed past it. The agent's first cut used the session-long proof everywhere; the working agent sent it back, since on Windows the path check is the only line and nothing here can run it. Windows' comparison still gains: a walk for each directory where it walked for each entry.
- Bounded: at most 4096 proofs (the map starts again past it); the map is read-locked on the hot path.
- Not the local carrier: its comparison runs on the checker pool, whose dial judged concurrency badly once the checks were this cheap (below) — it walks each place as before.

## Measurements (the agent's; release, Btrfs, alternating, five runs, medians in ms — **taken on a loaded machine**, load 6 to 34; compare within a row)
Before slice 3 (`94365055`) / after slice 3 (`e0d1fa23`) / this fix where the root is held; first run of the table, then the second (after the mend):

| tree | route | fresh | nothing to do |
|---|---|---|---|
| 20,000 directories, one file each | push | 572 / 982 / **448**; 592 / 1136 / **663** | 296 / 467 / **324**; 284 / 475 / **347** |
| 20,000 directories, one file each | pull | 531 / 950 / **453**; 621 / 984 / **694** | 267 / 404 / **288**; 308 / 433 / **324** |
| 46,000 files | push | 988 / 967 / **665**; 984 / 1064 / **756** | 430 / 450 / **245**; 430 / 499 / **256** |
| 46,000 files | pull | 839 / 873 / **663**; 978 / 962 / **694** | 367 / 386 / **224**; 410 / 425 / **242** |
| 500,000 files | push | 11716 / 11898 / **8077**; — / 11764 / **8106** | 4510 / 4530 / **2800**; — / 4500 / **2688** |
| 500,000 files | pull | 10247 / 10227 / **7339**; — / 10149 / **7649** | 4034 / 3947 / **2428**; — / 3983 / **2540** |

- The slowdown slice 3 brought is gone, and ordinary trees are a quarter to a third faster than before it: the comparison's resolve fell from about 18 µs an entry to about 2.6.
- With nothing to do, the tree of 20,000 directories stays 8 to 20% above where it was before directories were carried: it now carries 20,201 more entries (the walk, the manifest, the lookups).
- **With nothing held** (what Windows is likely to get; forced on Linux by a patch that was not committed): 20,000 × 1 push fresh 1010, nothing to do 434; 46,000 files push fresh 1182, nothing to do 239 — a gain where the directories stand, none on a fresh copy (a parent not there yet cannot be signed, as in sf-3d).
- Between two local paths: unchanged.
- System calls for an entry at depth d below a root of n parts: a place that stands, about n + d before and d + 1 now; a place not there yet, about 47 before (for `a/b/f`, n = 11) and 3 now; plus one walk for each anchor not yet proven.

## Guard proof
- `path_safety::contained_path_cache_tests`: `the_cached_verdict_is_the_uncached_one_for_every_case` — a link out at the place and on the way, dangling links, a link out and back in, a loop, `..`, absolute names, missing parents, a file on the way, a directory that cannot be searched, a name that is not text, the root, the root not there yet, another canonical root; cold and warm, both orders, both forms, **both modes**, comparing kind and words. `a_symlink_on_the_way_is_its_own_anchor_and_the_anchors_are_bounded`, `a_root_not_there_yet_is_proven_again_once_it_is_made`, `the_roots_path_given_away_is_refused_where_nothing_is_held`, `a_symlinks_target_exchanged_is_refused_in_a_new_parent_where_nothing_is_held`, `a_cache_told_nothing_is_held_keeps_no_anchored_proof`; sf-3d's two tests keep both expectations, one for each mode (two walks where nothing is held, one where the root is).
- The sink: `fs_sink_writes_into_the_root_it_holds_when_the_roots_path_is_given_away` — nothing held, refused before anything is written; held, written beneath the hold, and its completion, which looks by the destination's path, finds another file there, removes the copy and fails that entry alone: nothing outside, nothing left behind.
- The session: `the_comparison_resolves_each_place_through_the_sessions_cache` (one walk of the root for a tree, alone and on a checker pool); `a_place_changed_after_the_comparison_proved_it_fails_that_entry_alone` (on the wire, both initiator roles: a directory exchanged for a link out; the directory a symlink points to exchanged while its text stays).
- 10 new tests; with the one of `send-worker-cause-lost`, landed just before it, the suite is 2768 where it was 2757. The first run of this landing's gate failed once where case folds, in a test of the source's own error reporting; read to its cause, that was a race older than this change, fixed first as `send-worker-cause-lost` — 180 runs of that test alone, with this fix and without it, did not fail. Run on Linux: tmpfs, Btrfs, and where case folds (one failure, the known one). Windows and macOS: compiled and linted only.
- The agent's mutations, each red and restored byte for byte: the verdict taken for another directory; a refused verdict cached (both forms); the cache never asked; a proof answering whatever the shape now is; one answering for another canonical root; a symlink leaf answering from its parents; the proofs unbounded; the comparison not given the writers' cache; one root proof answering every parent where nothing is held; a nothing-held sink telling its cache it holds; a symlinked part's proof answering beneath it; the mode ignored. (A file written by path instead of beneath the hold stays green alone — its parent's making beneath the hold refuses first; with both by path it is red.)
- **The working agent's own**, on the two commits stacked on master: five, each run alone and put back from a kept copy, every named test green again afterwards. Three red: the root's own shape not read for a proof (`a_root_not_there_yet_is_proven_again_once_it_is_made`); a standing proof answering whatever the way looks like now (`a_parent_swapped_for_an_escape_symlink_is_refused`, `an_intra_root_symlink_parent_works_and_repointing_it_is_refused`, the root guard); and the mend undone — the session-long proof used where nothing is held (six: `a_cache_told_nothing_is_held_keeps_no_anchored_proof`, `the_roots_path_given_away_is_refused_where_nothing_is_held`, `a_symlinks_target_exchanged_is_refused_in_a_new_parent_where_nothing_is_held`, both of sf-3d's tests, the sink's). **Two stayed green and are no hole, by reading**: a file standing on an entry's way taken for a directory, and a part that cannot be looked at taken for one not there — each skips a full walk the code takes out of caution, and in each the verdict is the same without it: the walk past a file climbs to the file, which is inside; and a part that cannot be looked at fails the leaf's own look first (the leaf's path runs through it), which sends the entry to the full walk before the parts are read. No test can tell them apart while that look stands.

## Files changed
- `crates/blit-core/src/path_safety.rs`, `remote/transfer/sink.rs`, `copy/file_copy/mod.rs` (`Within::holds_a_directory`), `transfer_session/mod.rs`, `transfer_session/data_plane.rs`.
- `CHANGELOG.md`, `docs/plan/TREE_FIDELITY.md`.

## Known gaps
- **The numbers were taken while other builds ran.** A measurement on a quiet machine is owed before they are quoted further.
- **Windows runs none of it**, and gets the mode with nothing held by construction. Its directories are still made by path with no containment check of their own (`create_dirs_within` there) — the known state of every Windows half.
- **Between two local paths the comparison still walks each place**: with checks this cheap the checker pool's dial settles low (measured: 20,000 empty directories took 360 ms in half the runs where walking took 275), and `DirStatCache`'s one lock becomes the queue. Admitted as `checker-dial-cheap-checks`.
- **The writers still walk each member of a small-file batch** (`write_file_payload`, `write_tar_shard_payload`): a cost of the write phase from before slice 3. Admitted as `batch-member-walk-uncached`.
- `make_directories` resolves each place again as it makes it: about 2.5 µs each through the cache.
- For a program built on `blit-core`: `TransferSink::containment` (provided, `None` by default), `ContainedPathCache::beneath_a_held_root`, `is_beneath_a_held_root` and `safe_join_contained_named_blocking`, and `Within::holds_a_directory` are new.
