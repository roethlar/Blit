# seed-store-shared-temp-name: two commands settling at once can tear the planner's seed file, or lose one's update

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
The planner's seed file (`perf_seeds.json`, `crates/blit-core/src/seed_store.rs`) is rewritten by a truncating write into the one fixed name `perf_seeds.json.tmp` and a rename — the fault perf-history-shared-temp-name was — and it is read, changed and written back with no lock, so one process's update can be lost under another's. A torn document makes lookups fall back to a cold start and every later settle fail with a warning until the file is replaced. Read, not run.

## Intake
Admitted.

## The fix to be made
Each rewrite staged in a file of its own and renamed, as the history's is; say what is and is not promised of two updates at once (the later whole document wins); a document that does not parse is replaced by the next settle, not failed on for good.

## Known gaps
- Not fixed.
