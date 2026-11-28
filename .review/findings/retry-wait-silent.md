# retry-wait-silent: a retry wait is said as it begins, and its interruption recorded in words of its own

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-wait-silent`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy --retries 1 --retry-wait 20 …` with one unreadable file, at a terminal: two warnings, then nothing for 20 s; piped, "retrying 1 file(s) (pass 1 of 1)" came AFTER the wait. The record of a run interrupted in that wait kept the terminal's words — "the files listed above did not land" — where nothing is listed above.

## Intake
Admitted.

## What
- As a wait begins: "waiting N s, then retrying K file(s) (pass P of T)", through the line sink a live row keeps, as a warning is. Not under `--json`.
- The record of a run interrupted in a wait says it in words that stand on their own.

## Guard proof
- Real binaries: `retry_pass::a_retry_wait_is_said_as_it_begins_and_its_interruption_recorded_in_words_of_its_own`.
- `a_retry_wait_beside_a_live_row_is_said_whole` (Linux, a pseudo-terminal) **cannot go red as the code stands** — the main pass's row is gone when the wait begins; printed straight to standard error it stayed green. A regression check, not a proof.
- The working agent's own: the wait not said at all — both guards red (the first proves the line is said as the wait begins; neither proves it comes out whole beside a row). Restored: green.

## Files changed
- `crates/blit-cli/src/transfers/retry.rs`, `mod.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Under `--json` a wait is not an event.
