# cr-jlr1-5: the no-room guards prove nothing where the copy is a clone

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: codex / gpt-6.2-astra (as dispatched) / max / frontier, codex-cli headless one-shot, openreview `joblog-r1` over `34c77a48..6fa23874`, the job-log, retry and guard files alone (verdict `acceptable_with_changes`, capability_ok and guard_confirmed true); `.review/results/joblog-r1.codex.md`

## Evidence
"On APFS, a successful clone skips the retry assertions, so the fixture should force a failing write." (`crates/blit-cli/tests/job_retry.rs`.)

## Intake
Admitted: On APFS a copy that succeeds as a clone skips the retry assertions (ci-macos-clone-no-room's fix stood the guards down there).

## The fix to be made
The fixture makes the write fail whether or not the filesystem clones, so the retry is asserted on every system.

## Known gaps
- Not fixed.
