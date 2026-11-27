# cr-jlr1-2: nothing past the end of a run's own log is its own

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix cr-jlr1-2`)
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`. Fixed by an Opus 5.5 agent in a checkout of its own, one commit to a finding; checked by the working agent (D-2026-11-27-6).

## Evidence
"Stop applying events when the identified stream ends. I concatenated two genuine gzip logs. The reader correctly marked the result incomplete, but when the daemon no longer knew the job, it settled the first run with the second run's success and zero failures."

## Intake
Admitted (log-not-its-own incomplete). Whether a line was the run's own was decided by the log's first event alone; nothing marked where the run's own stream ends.

## What
`LogShape`: from the run's `run-end` on, from a second `run-start` on, and from any event numbered at or before one already read, nothing in the rest of the log is the run's own. Both readers already take nothing that is not, so neither changed.

## Guard proof
- `job_log::tests::a_log_is_whole_only_in_its_shape` (new cases; its assertion that "an event after the end is still its own" was the fault written down, and is now the opposite); `job_record::tests::nothing_past_the_end_of_a_runs_own_log_settles_it` — the reviewer's two genuine logs joined, a second log of the same key joined on, events numbered on after the end; `jobs::retry_name_tests::nothing_past_the_end_of_a_runs_own_log_is_retried`.
- Before the fix the run was settled `(Ok, 4 copied, 0 failed)` where it is `(Failed, 4, 1)`, as the reviewer saw, and a joined log's failures were added to a retry's set. Each of the three rules undone alone turns the `job_log` guard red.
- `job_record::tests::reading_a_log_notes_what_it_lost` fed its cases in after a whole log's end; they now come before it, each assertion meaning what it did.

## Files changed
- `crates/blit-core/src/job_log.rs` (`LogShape::take`, `its_own`), `job_record.rs` and `crates/blit-cli/src/jobs.rs` (guards).

## Known gaps
- None known.
