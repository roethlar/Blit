# jobs-list-json-order: a daemon's recent transfers are newest first under --json too

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix jobs-list-json-order`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit jobs list HOST`: newest first; `--json` `recent`: oldest first.

## Intake
Admitted.

## What
- One order, the one the manual gives for the runs kept here: newest first, as text and as JSON.

## Guard proof
- Real binaries: `jobs_lifecycle::a_daemons_recent_transfers_are_newest_first_as_text_and_as_json`. The agent's mutation, run again on the ported tree: the reversal removed — red.

## Files changed
- `crates/blit-cli/src/jobs.rs`; the guard.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- A script that read `recent` oldest first reads it newest first now.
