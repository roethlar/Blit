# daemon-listening-then-fails: the daemon says it is listening once its address is bound, and a bind that fails is one plain line

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix daemon-listening-then-fails`)
**Reviewer**: none — met by the consistency sweep's measuring agent, 2026-11-27 (the ledger's Intake 3); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A daemon started on a port in use printed `blitd v2 listening on 127.0.0.1:47311` and then `Error: transport error … Address already in use (os error 98)`, exit 1 (the sweep's F29).

## Intake
Admitted.

## What
- The daemon binds its address first — before its message of the day, its start notes and its announcement on the network — and says "listening" after. A bind that fails is `blitd: cannot listen on ADDR: REASON`, exit 1.

## Guard proof
- `a_daemon_whose_address_is_taken_says_so_in_one_line_and_never_that_it_listens` (`crates/blit-cli/tests/daemon_start.rs`; a second daemon on a running daemon's address; every system, run on Linux).
- "Listening" before the bind: red. The bind first, its error returned as before: red (not one line). Restored: green.

## Files changed
- `crates/blit-daemon/src/main.rs`; the guard.

## Known gaps
- The configuration's own warnings still come before the failure's line.
- On Windows a taken port is expected to be refused the same way; read, not run.
