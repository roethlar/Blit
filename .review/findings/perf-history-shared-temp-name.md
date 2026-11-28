# perf-history-shared-temp-name: two processes trimming the performance history at once can tear it

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
`crates/blit-core/src/perf_history.rs`, `temp_path_for`: the rewrite that keeps `perf_local.jsonl` under its size cap goes through the fixed name `perf_local.jsonl.tmp`, guarded by a lock within one process. Read, not run.

## Intake
Admitted.

## The fix to be made
Each rewrite is staged in a file of its own, as recents-shared-temp-name does; guarded with two writers at once.

## Known gaps
- Not fixed.
