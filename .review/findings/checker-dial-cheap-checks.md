# checker-dial-cheap-checks: between two local paths the comparison walked each place, and its pool's dispatches cost more than its checks

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix checker-dial-cheap-checks: the local comparison resolves…`)
**Reviewer**: none — found and named by the Opus 5.5 agent that fixed `diff-resolve-uncached`, fixed by it in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Symptom
Left open by `diff-resolve-uncached` (the ledger's F95): between two local paths the comparison still resolved each entry's place by a walk from the filesystem's root. Given the cache, it got slower — 20,000 empty directories copied locally in 357 ms against 282.

## Cause
The comparison's checker pool cut each chunk of 128 entries into slices of `limit` entries and dispatched each slice onto the pool by itself: about 31 µs a dispatch. While a check walked from the root that was hidden; with a check at about 2 µs it was the cost — and the dial, which reads a chunk's time to choose its concurrency, read the dispatches as the destination's slowness. Even with the walk they burned CPU: 38.6 s of it on a 2.5 s run over 500,000 files with nothing to do.

## Fix
- A chunk is ONE dispatch onto the pool, cut into at most `limit` contiguous lanes, each checked in order by one thread: at most `limit` checks at once, as before, and each verdict comes back at its entry's place (the earliest failure still wins).
- The local carrier's comparison resolves through its sink's containment cache, in the mode the sink gives it — the wire carrier's rule, now on every route.
- No option; `--checkers` stays the hidden diagnostic. `DirStatCache`'s lock was measured and is not the queue (1830 ms read-locked against 1840): left alone.

## Measurements (the agent's; release, Btrfs, alternating, five runs, medians in ms, each round begun on a quiet machine)
- Local, nothing to do, before → after: 46,000 files 283 → 182; 500,000 files 2772 → 1846; 20,000 directories with a file each 243 → 194; 20,000 empty directories 130 → 114.
- Local, fresh: 500,000 files 6987 → 5834; 20,000 × 1 532 → 417; 46,000 files 647 → 678 in one run (bimodal, 533 to 800) and 697 → 665 in another — not slower.
- With nothing held (what Windows gets): nothing to do 46,000 files 283 → 194, 500,000 files 2806 → 1790.
- **A slow destination** (each check made a 200 µs round trip by a patch not committed; this machine's one network mount is another host's and was left alone): 46,000 files with nothing to do 455 → 388 ms from a cold dial, 438 → 374 seeded; the dial climbs 2 → 64 on both builds.

## Guard proof
- `a_chunk_is_one_dispatch_onto_the_pool_and_at_most_limit_checks_run_at_once` (a seam makes every check wait: one dispatch, and never more than `limit` in flight); `the_local_comparison_resolves_through_the_sinks_cache`.
- Linux: the whole suite on tmpfs, on Btrfs and under `scripts/linux/fold-run.sh` (one failure there, the known one) — 2808 passed over 88 binaries where master's was 2801. Windows and macOS: compiled and linted, not run.
- The agent's mutations: a dispatch for each slice again; one lane whatever the limit; the local carrier not given the cache — each red.
- **The working agent's own**: three, each run alone and put back from a kept copy. Two red at once: a proof found in the cell after the look used whatever shape it was made for — the blocking form (`a_root_not_there_yet_is_proven_again_once_it_is_made`) and the async form (`a_parent_swapped_for_an_escape_symlink_is_refused`, `an_intra_root_symlink_parent_works_and_repointing_it_is_refused`). **One stayed green**: a chunk cut into a lane for each entry — more checks at once than the dial allows. The agent's guard used a pool pinned to eight, where the limit is the pool's size, so "at most the limit" could not be told from "at most the pool". The working agent widened the guard — it runs again with the dial below the threads its pool owns, as in every real run, and holds the peak to the dial's limit — and the mutation is red; the widened guard passed ten runs of ten.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`, `transfer_session/local.rs`, `remote/transfer/sink.rs`.
- `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`.

## Known gaps
- The slow destination was simulated; no network filesystem was measured.
- Windows and macOS: nothing here is conditional; neither was run.
