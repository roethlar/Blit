# check-dir-vs-file-missed: `check` does not report a destination file where the source has a directory

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
`mkdir -p s2/x d2; echo f > d2/x; blit check ./s2/ ./d2/` — "no differences found", exit 0; the manual says a file at a path where the other side has a directory is a difference. The source's loop passes over directories, and the destination's asks only whether its path is among the source's files. Measured by the agent that fixed check-unread-dir-silent, 2026-11-27

## Intake
Admitted.

## The fix to be made
A path that is a directory on one side and a file on the other is a difference, whichever side has which; guarded both ways.

## Known gaps
- Not fixed.
