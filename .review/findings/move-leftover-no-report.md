# move-leftover-no-report: a move that leaves anything behind reports nothing of what it moved

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
`mkdir -p s/emptyd s/full; echo f > s/full/f.txt; blit move -y --json ./s/ ./o/` — standard output empty; `Error: 0: cannot remove '…/s/emptyd': it is a directory nothing was carried into …; 2 entries were removed`; exit 1; `o/full/f.txt` landed and `s/full` is gone.

## Intake
Admitted for the report. Which exit status such a move ends with is the owner's, with the batch (exit numbers).

## The fix to be made
A move prints its summary — and its one JSON document — as a copy does, then names what it left; the exit status as it is today until it is ruled.

## Known gaps
- Not fixed.
