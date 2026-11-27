# scan-entry-look-ends-run: one entry that cannot be looked at ends the whole run

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
`mkdir -p s/rnox s/ok; echo h > s/rnox/hidden1.txt; echo o > s/ok/o.txt; echo t > s/top.txt; chmod 644 s/rnox; blit copy --retries 0 ./s/ ./o/` — exit 1, `session INTERNAL: stat file ./s/rnox/hidden1.txt: IO error … Permission denied (os error 13)`, no `o/` (the working agent's run, build of `47a0ba0f`). A directory that cannot be read at all is a named failure, exit 2, and the rest lands (unreadable-dir-exit-0); `ls -l`, `du` and `find` on the same tree go on past it.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1).

## The fix to be made
An entry whose look fails is that entry's failure — a structured kind, named, exit 2 — and everything else lands; a `mirror` deletes nothing it could not account for; a `move` keeps its source. On every route, and in `check`.

## Known gaps
- Not fixed.
