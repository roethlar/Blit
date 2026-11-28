# tr-t3c: what stands at a resumed name is hashed only to where its data ends

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Land TRANSFER_RULINGS T3 (an unfinished partial): what stand…`)
**Reviewer**: none — a plan's slice (`docs/plan/TRANSFER_RULINGS.md`, T3), built by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## What the plan asks
T3, its measured cases: "a real interrupted partial". An unfinished resume leaves the source's beginning followed by one hole to the source's length and a byte: both ends hashed all 2049 blocks of it — a quarter of them zeros nothing would reuse.

## What
- On Linux the destination asks the filesystem where the partial's data ends (a hole that runs to the end: `SEEK_HOLE`, then `SEEK_DATA` answering that nothing follows), rounds it down to a block, and reports only that many blocks as held (`BlockHashList.blocks_held`); what lies past it is sent as the rest. A hole that data follows — a sparse file — is hashed as it was.
- Linux alone: the same call exists on macOS and was not run there, so it is not asked there.

## Measured
a2 through a daemon: 2049 blocks hashed before, 1536 after; 512 MiB sent, as before.

## Guard proof
- `a_partial_is_hashed_to_its_first_hole` (asks the filesystem itself, and says "could not run" where it keeps no holes); `a_sparse_partial_is_hashed_whole`.
- The agent's mutations: no cut; a cut at any hole — each red.

## Files changed
- `crates/blit-core/src/transfer_session/mod.rs`.
- `docs/cli/blit.1.md`, `docs/plan/TRANSFER_RULINGS.md` — the words.

## Known gaps
- macOS and Windows hash such a partial whole.
