# color-rules-two: one rule for every colour blit prints, the error report's among them

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix color-rules-two`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Summaries and failure blocks dropped their colours under `NO_COLOR` and `TERM=dumb`; the error report kept its own, on the terminal and into files. `NO_COLOR=` (set and empty) counted as set, against the convention's own words.

## Intake
Admitted.

## What
- **The rule**: blit colours what it prints only on a terminal, and there not when `NO_COLOR` is present and not empty, nor under `TERM=dumb`. Summaries, the failure block, the row and the error report all ask it.

## Guard proof
- `crates/blit-cli/tests/colour_rule.rs` (Linux, a pseudo-terminal), for a failure block and for an error report: plain — coloured; `NO_COLOR=1` — none; `NO_COLOR=` — coloured; `TERM=dumb` — none; through pipes — none. The agent's mutations: the report always coloured; an empty `NO_COLOR` counting — each red. Changed in place: `style::no_color_wins_over_everything`.

## Files changed
- `crates/blit-cli/src/style.rs`, `report.rs`, the printers; the guard.
- `docs/cli/blit.1.md`, `README.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- `CLICOLOR` is not read.
