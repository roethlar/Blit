# jobs-watch-counts-from-watch-start: a watch shows the transfer's own totals and its rate over its own time

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix jobs-watch-counts-from-watch-start`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A watch attached 4 s into a push: "[active] … bytes=7077888/104857600 files=1/20", then "[progress] … bytes=0/? files=0/?", "bytes=0/104857600 files=0/20"; the throughput alternated between 0 B/s and 7 to 12 MiB/s on a 2 MB/s link.

## Intake
Admitted.

## What
- A watch's lines give the transfer's own totals since it began, whenever the watch was started, and a rate over the transfer; a line that would step behind what the watch has already shown is not printed. The line shows the transfer's ID as every text for people is shown.

## Guard proof
- Unit `jobs::…::a_watch_shows_the_transfers_own_totals_and_rate`; real binaries through a relay: `ended_early::a_watch_begun_mid_transfer_shows_its_own_totals_and_rate`. The agent's mutation, run again on the ported tree: the filter off — both red ("behind the watch's first line … bytes=0/8388608").

## Files changed
- `crates/blit-cli/src/jobs.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- None known.
