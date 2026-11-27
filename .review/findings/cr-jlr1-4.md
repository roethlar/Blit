# cr-jlr1-4: an event recorded before a log starts is counted lost

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-jlr1-4`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Account for direct events before start. Calling `RunLog::record(FileFailed)` before `start` discarded the failure. Both the close report and the on-disk summary claimed completeness."

## Intake
Admitted (log-events-before-start covered a lane's events only).

## What
`RunLog::record` goes through the same door as a lane's event (`open_log`, cr-jlr1-3): with no log open for the run it is counted lost, and the log that follows is not called complete. A record after a close belongs to the closed log, as a lane's does, so a log started again stays whole. The loss reads "the run reported events before its log was started; they are missing".

## Guard proof
- `run_log::tests::a_direct_record_before_the_start_leaves_the_log_incomplete` — the reviewer's case; a record after the start keeps the log whole; a record after a close does not spoil the next log.
- Before the fix the report said `complete: true`. Counting a loss after a close too turns the restart case red.

## Files changed
- `crates/blit-core/src/run_log.rs`.

## Known gaps
- None known.
