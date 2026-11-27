# cr-jlr1-4: an event recorded directly before the log starts is lost in silence

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"Account for direct events before start. Calling `RunLog::record(FileFailed)` before `start` discarded the failure. Both the close report and the on-disk summary claimed completeness. Apply the audit lane's pre-start loss handling to direct recording as well." (`run_log.rs`: audit event handling, direct recording.)

## Intake
Admitted: `RunLog::record` before `start` drops the event, and both the close report and the summary on disk still say every event was logged (log-events-before-start covered the audit lane only).

## The fix to be made
A direct record before the start is counted as lost, as a lane's is, and the log it precedes is not called complete.

## Known gaps
- Not fixed.
