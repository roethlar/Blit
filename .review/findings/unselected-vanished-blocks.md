# unselected-vanished-blocks: an entry the run did not select can still make its scan incomplete

**Severity**: MEDIUM — a mirror deletes nothing and a move is refused, for a file nobody asked for.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27; for the next openreview once fixed.

## Evidence
`crates/blit-core/src/remote/transfer/source.rs`: a file gone between the walk and its open is recorded (`UnreadableKind::Vanished`) before the run's selection is asked, and so is one whose Windows metadata cannot be read; an entry whose look fails (`Unlooked`, scan-entry-look-ends-run) is recorded when the run's patterns take its NAME, its size and age not being known. Each makes the scan incomplete. cr-r50-5 put the selection first for an entry whose time cannot be read, and for that kind only.

## Intake
Admitted — the rule of cr-r50-5, for the kinds it did not reach.

## The fix to be made
Every kind of entry the scan could not carry is asked of the run's selection first, as far as the selection can be answered without what could not be read; only a selected entry makes a scan incomplete or a run fail.

## Known gaps
- Not fixed. The Windows half cannot be run here.
