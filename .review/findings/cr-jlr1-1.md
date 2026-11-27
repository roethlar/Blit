# cr-jlr1-1: a recovered log's header is taken for the run's own

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"Preserve the origin of a recovered header. Recovery can reconstruct `run-start` entirely from the filename. I placed another run's headerless partial under a run whose saved failure list was truncated. After recovery, `jobs retry` exited 0, overwrote an edited `landed.txt`, and left the actual failure, `real.txt`, missing. Mark reconstructed identity explicitly and exclude it from decisions about which files to retry or how a detached run ended." (`crates/blit-core/src/job_log.rs`, the header's reconstruction and the identity check.)

## Intake
Admitted: A log whose header was lost is given one rebuilt from its file's name, and the rebuilt identity is then trusted as if the log had said it (cr-ecm43-2 incomplete).

## The fix to be made
A header rebuilt from a file's name says so, as a structured fact, and a log that carries one fills no gap in a saved failure list and settles no detached run.

## Known gaps
- Not fixed.
