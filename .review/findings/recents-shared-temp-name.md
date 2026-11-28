# recents-shared-temp-name: two daemons sharing a folder can tear the recent-transfers file

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
The recent-transfers file is rewritten through one fixed temporary name (`recents.jsonl.tmp`): a torn line was seen in a suite run at the commit before tests-write-real-config, and a stale temporary file stood in a developer's folder. Test daemons no longer share a folder; two daemons run by hand with no state directory still would. Seen by the agent that fixed tests-write-real-config, 2026-11-28

## Intake
Admitted.

## The fix to be made
Each writer's temporary file has a name of its own, or the file is appended to under a lock; guarded with two writers at once.

## Known gaps
- Not fixed.
