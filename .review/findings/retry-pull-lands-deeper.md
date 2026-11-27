# retry-pull-lands-deeper: a pull tried again after a cut lands one level deeper

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (its commands: the ledger's Intake 3, `docs/plan/CONSISTENCY_SWEEP.md`); for the next openreview once fixed.

## Evidence
The sweep's Intake 3, F12: attempt 1 wrote into `./c/f12dst/`; attempt 2 printed `starting copy … -> ./c/f12dst/src` and wrote under it; exit 0, `Pull complete: 21 file(s) … -> ./c/f12dst/src.`; the 20 small files of attempt 1 stayed beside `c/f12dst/src/`.

## Intake
Admitted. Where a run puts its files is decided once: the first attempt made the destination, and the second read that as "the destination is an existing directory".

## The fix to be made
The destination is settled before the first attempt and every attempt writes there. Guard: a pull cut off after it has made its destination, tried again — one tree, where the first attempt was going.

## Known gaps
- Not fixed.
