# json-transferred-zero: a local copy that sent nothing and failed nothing is up to date whatever its comparison

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix json-transferred-zero`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Under `--checksum` or `--size-only`, a local copy with nothing to send printed `Copy complete` / `Copied: 0 file(s)` and `"outcome": "transferred"`; without those options it said `Up to date` (the sweep's F32, C21).

## Intake
Admitted, for the local route's outcome only: the other routes' closing lines and names go with the owner's question on one report.

## What
- A local copy that sent nothing and failed nothing is `up_to_date` — `Up to date: N files examined, 0 changed` — whatever the comparison; an empty source under `--checksum` is `source_empty`.

## Guard proof
- `transfer_session::local::tests::nothing_to_do_is_up_to_date_whatever_the_comparison`; with the real command, `a_local_copy_with_nothing_to_do_is_up_to_date_whatever_the_comparison` (text and `--json`). The old rule put back: both red. Restored: green.

## Files changed
- `crates/blit-core/src/transfer_session/local.rs`; the guards.

## Known gaps
- **A run in which a file failed and nothing landed still says `Copy complete … Copied: 0 file(s)` and `"outcome": "transferred"`**: no word there is true of it, and a new one is the owner's (the question on one report).
- A local `mirror` with nothing to do still says `Mirror complete` / `transferred` (the same question).
