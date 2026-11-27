# pull-move-unread-dir-copies-nothing: a move from a daemon copies nothing over a directory it cannot read

**Severity**: MEDIUM — nothing is lost; one route stops where the others carry on.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27; for the next openreview once fixed.

## Evidence
A move from a daemon declares that it needs a complete scan (`crates/blit-cli/src/transfers/remote.rs`, the pull's open; `remote_remote_direct.rs`), so its source writes nothing until the scan is whole: over a directory it cannot read it copies nothing, the move is refused, and no retry pass runs. A push (unreadable-dir-exit-0) and a local move (cr-r50-6) copy the rest, try the directory again when the wait is over, and move everything if it can then be read; while anything is still unread they keep the whole source (D-2026-07-30-1).

## Intake
Admitted. One survivable entry stops a run (D-2026-07-09-1), and one situation ends two ways by route; the removal already takes only what was carried, so nothing is at risk in doing as the other routes do.

## The fix to be made
A move from a daemon copies what it can read, names what it could not, tries again in its retry pass, and removes its source only when nothing is left failed — as a push and a local move do. A wire rule: with the next raise.

## Known gaps
- Not fixed.
