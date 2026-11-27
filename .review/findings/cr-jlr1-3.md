# cr-jlr1-3: a lane, a closer and the totals outlive the run that made them

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"Bind lanes, closers, and totals to the run that created them. With two audit lanes and one held through timeout, the older lane wrote its failure into the next run, whose summary claimed every event was logged. In a separate test, a pending close from the first run timed out and aborted the second run's live lane. I also reproduced a restart inheriting the first run's failed-file list when explicit closing totals had superseded its stored totals. Give each start its own state and check ownership before waiting on or aborting a relay." (`crates/blit-core/src/run_log.rs`: lane delivery, close ordering, stored totals.)

## Intake
Admitted: The log's relay state is one for the writer's whole life, so one run's lanes, pending closes and totals reach into the next (log-close-of-another-run, log-restart-after-cut incomplete).

## The fix to be made
Each start has a state of its own; a lane delivers only to the run that opened it; a close waits on and aborts only its own run's relay; a restart begins with no failed-file list.

## Known gaps
- Not fixed.
