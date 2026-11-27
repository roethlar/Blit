# cr-jlr1-2: events past the end of the identified log still change the outcome

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"Stop applying events when the identified stream ends. I concatenated two genuine gzip logs. The reader correctly marked the result incomplete, but when the daemon no longer knew the job, it settled the first run with the second run's success and zero failures. A second `run-start` or data after `run-end` must prevent the suffix from changing the outcome, counts, or failed paths." (`job_log.rs`, ownership tracking; `job_record.rs`, the detached fallback.)

## Intake
Admitted: A reader that has marked a log incomplete goes on applying what follows it: a second log joined after the first settles the first run with the second's outcome (log-not-its-own incomplete).

## The fix to be made
From a second `run-start`, or from anything after `run-end`, nothing read changes the outcome, the counts or the failed paths.

## Known gaps
- Not fixed.
