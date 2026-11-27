# unreadable-dir-exit-0: a source directory that cannot be read is skipped, and the copy exits 0

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — release build at `6309b34f`, Linux, measured by the working agent 2026-11-27 (found by the manual's rewriting; the consistency sweep's ledger); for the next openreview.

## Evidence
`blit copy src/ dst/` with one directory of the source unreadable (mode 000): `blit: warn: scan skipping 'src/locked' (scan suppressed: … Permission denied)`, `Copied: 1 file(s)`, **exit 0** — what is in that directory is not at the destination and the run reports success. An unreadable *file* is exit 2.

## Intake
Admitted. A skip reported as success: the fault the owner named on 2026-11-26. `mirror` already refuses to delete after such a scan and `move` keeps its source; `copy`'s exit status does not say it.

## The fix to be made
A directory that cannot be read is a reported failure of that directory: named in the run's failures in a structured kind, exit 2, on every route — as an unreadable file is. `TREE_FIDELITY.md` D4 states the rule.

## Known gaps
- Not fixed.
