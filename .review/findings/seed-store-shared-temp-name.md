# seed-store-shared-temp-name: two settles at once never tear the planner's seed file, and one that does not parse is replaced by the next settle

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix seed-store-shared-temp-name`)
**Reviewer**: none — read by a fixing agent, 2026-11-28; made to happen and fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Made to happen with the old code, eight writers at once on `perf_seeds.json`: on tmpfs 27 to 92 of 320 writes went wrong and up to 2 reads came back torn; on Btrfs 277 to 288 went wrong and 33 to 48 reads were torn — renames that found the one `perf_seeds.json.tmp` already moved away. A failed rename left that file behind. And a store holding "not json" made every later settle fail, with a warning each time, for good.

## Intake
Admitted.

## What
- The seed file is replaced through the run records' own helper (`job_record::write_document`): a file of this write's own, made by a creation that fails if the name is taken, synced, renamed over the store, the folder synced, and removed if anything fails.
- A store that does not parse — not JSON, cut short, empty — is replaced by the next settle, with one warning. A read that fails is still an error. Lookups still answer a bad store with an error, which their callers already take for a cold start.
- Said in the code: of two settles at once each rename puts a whole document in place, the later wins, and the earlier update is lost.

## Guard proof
- `seed_store::tests`, every system: `writers_at_once_never_tear_the_seed_store`, `a_seed_write_that_fails_leaves_no_temp_file`, `a_seed_store_that_does_not_parse_is_replaced_by_the_next_settle`.
- The agent's mutations: the old body (the first two red); the settle reading through the strict load (the third red); the helper's own name made fixed (red, 320 of 320 writes wrong). The working agent's own: the seed file written in place, emptied first — the first red. Restored: green.

## Files changed
- `crates/blit-core/src/seed_store.rs`.
- `docs/cli/blit.1.md`, `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words (the file was in neither manual's list).

## Known gaps
- **The update one of two settles at once makes is lost** (measured: eight threads settling 25 routes each kept 25 to 37 of 200). A seed is a hint, measured before it is used: the next run on that route starts from an older seed or cold. Closing it needs a lock between processes — as the history's lost append does.
- Each settle now pays a sync of the file and of its folder.
- A process killed in the middle of a write leaves its own temporary file, and nothing sweeps it.
- A store written by a newer build that this one cannot parse is replaced.
