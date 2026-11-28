# perf-settings-truncated-in-place: the performance history's settings are replaced whole, so a reader sees the old settings or the new, never none

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix perf-settings-truncated-in-place`)
**Reviewer**: none — read by a fixing agent, 2026-11-28; made to happen and fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Made to happen with the old code: recording set OFF, four setters writing "off" again and four readers, 300 rounds each — 551 to 733 of 1,200 reads came back "recording ON" (tmpfs and Btrfs), the rest of the failures half documents and files filled with zero bytes. `store_settings_at` emptied the file in place and then wrote.

## Intake
Admitted.

## What
- The settings are written whole to a file of their own and renamed over the old (`job_record::write_document`); the bytes are what they were.
- What a reader does with an EMPTY or half-written file an older build left was not changed: empty reads as the default, recording on; half-written is an error and the history's append then writes nothing. An empty file cannot say which way the interrupted write was going — put to the owner.

## Guard proof
- `perf_history::tests::readers_never_see_the_settings_missing_while_they_are_written`, every system.
- The agent's mutation: the old body — red (601 reads "recording on"). (The working agent's own for this family are on the other four.)

## Files changed
- `crates/blit-core/src/perf_history.rs`.
- `docs/plan/CONSISTENCY_SWEEP.md` — the ledger.

## Known gaps
- **A damaged `settings.json` gets three answers**: the command at its start warns and takes recording ON (the planner's seeds are then learned and used); the history's append refuses and keeps no record; `blit profile` fails outright. Put to the owner as one question: should a file that cannot be read mean OFF everywhere, with one warning, until `--enable` or `--disable` rewrites it?
- The daemon's own `settings.json` has no command that sets it: a damaged one warns on every served transfer until it is mended by hand.
- Windows: not run (std renames with replace-existing there, by reading).
