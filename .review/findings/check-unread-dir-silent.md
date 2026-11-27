# check-unread-dir-silent: `check` vouches for a directory it never read

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
`mkdir -p s/locked d/locked; echo one > s/locked/x.txt; echo DIFFERENT > d/locked/x.txt; chmod 000 s/locked d/locked; blit check ./s/ ./d/` — `Check complete: 0 files match, no differences found.`, exit 0 (also with `-c`). With `d/locked` readable: `Missing on source (1): - locked/x.txt`, exit 1. A copy of the same source names the directory as a failure, exit 2.

## Intake
Admitted. A check that says two trees are the same without having read them is the worst thing a check can do.

## The fix to be made
What `check` could not read is an error of that directory, on either side: reported, the exit status "could not compare", and never "no differences"; files under a directory unreadable on one side are not called missing.

## Known gaps
- Not fixed.
