# dest-link-out-ends-run: one destination name that is a link out of the destination ends the whole run

**Severity**: HIGH
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — release build at `6309b34f`, Linux, measured by the working agent 2026-11-27 (found by the manual's rewriting; the consistency sweep's ledger); for the next openreview.

## Evidence
`blit copy src/ dst/` where `dst/f.txt` is a link to a file outside `dst`: exit 1, `session PROTOCOL_VIOLATION: manifest path 'f.txt' escapes the destination root`, and `g.txt`, which has nothing wrong with it, is not copied.

## Intake
Admitted. One survivable entry ends a run (D-2026-07-09-1: "if we abort the whole thing when we could have fixed or surfaced a single error, we are violating all of those"). The link must not be written through — that is right — but it is one file's failure.

## The fix to be made
The entry whose destination leads out of the root fails as that entry, in a structured kind, exit 2; every other entry is copied; nothing outside the root is touched. The words are an operator's, not a protocol's. On every route.

## Known gaps
- Not fixed.
