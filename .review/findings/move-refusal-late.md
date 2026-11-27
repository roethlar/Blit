# move-refusal-late: a move finds out it cannot remove its source only after copying

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F21: `printf 'y\n' | blit move ./c/f21/ro/src ./c/f21/dst` with `chmod 555 c/f21/ro` — the file is copied, `src/a.txt` removed, `src` stays: `cannot remove './c/f21/ro/src': Permission denied; 1 entries were removed`, exit 1. `blit move -y --save f21job …` of a source that is a link: `saved job f21job…`, then the refusal.

## Intake
Admitted — the rule of cr-r46-6 (refuse, before copying, a source a move could never remove), where it can be told beforehand.

## The fix to be made
What a move can tell before it copies — a parent it may not write, as well as a link, `..` and a root — is refused before the question and before a job is saved.

## Known gaps
- Not fixed.
