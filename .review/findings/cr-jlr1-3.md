# cr-jlr1-3: each run of a log has a state of its own

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-jlr1-3`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Bind lanes, closers, and totals to the run that created them. With two audit lanes and one held through timeout, the older lane wrote its failure into the next run, whose summary claimed every event was logged. In a separate test, a pending close from the first run timed out and aborted the second run's live lane. I also reproduced a restart inheriting the first run's failed-file list when explicit closing totals had superseded its stored totals."

## Intake
Admitted (log-close-of-another-run, log-restart-after-cut incomplete). A `RunLog` kept one state for the writer's whole life.

## What
- `RunState` holds what belongs to one run — its open log, notes, totals, error, relay, lanes, what was lost before its start, its planned totals and whether it is a dry run — and is replaced whole when its log closes; runs are counted at each close.
- A lane's event goes only to the run the lane was opened for (`State::open_log`).
- A close with no log open returns at once; a close finds which run it closes before it reads, waits on or cuts any relay, and takes that run's whole state with it.

## Guard proof
- `run_log::tests::a_lane_delivers_only_to_the_run_that_opened_it`, `a_close_waits_on_and_cuts_only_its_own_runs_relay`, `a_log_started_again_begins_with_a_state_of_its_own`.
- Before the fix: `old.txt` in the next run's log; the next run's report incomplete because its relay was cut; a restart noting one failed file it never had. Undone one at a time: a lane ignoring its run (the lane guard red); a close not checking its run (the close guard and `a_close_ends_only_the_log_it_was_asked_to_end` red); a restart inheriting totals, plan or disposition (the state guard red, each).

## Files changed
- `crates/blit-core/src/run_log.rs`.

## Known gaps
- Not reproduced, an idea of the agent's: a direct record already in flight when a close finishes could be dropped while the log says it is whole; today's callers record before they close.
