# recents-load-one-bad-byte: one byte that is not text empties the daemon's recent-transfers list

**Severity**: LOW
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
`recents_store::load` (`crates/blit-daemon/src/recents_store.rs`) reads the file as one string: a single byte that is not UTF-8 anywhere makes the read fail and the list empty — every recent transfer gone from view — and the next write replaces the store from that empty list. A line that does not parse is already passed over. Read, not run.

## Intake
Admitted.

## The fix to be made
The file read line by line as bytes: a line that is not text is passed over like any other that is no record, and the lines around it kept.

## Known gaps
- Not fixed.
