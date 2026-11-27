# stall-wake-gaps: two ways a run can still hang after a data connection is given up

**Severity**: MEDIUM — a hang, each needing the other end to wedge at a particular moment.
**Status**: Closed into `cr-r49-3` (2026-11-27): the reviewer of `combined-r49` measured both ways and rated them High; that record is the one that is fixed and reviewed.
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — read by the agent that fixed cr-r46-3 (`.review/findings/cr-r46-3.md`, Known gaps), 2026-11-27; for the next openreview once fixed.

## Evidence
From cr-r46-3's record: "a destination wedged while a resize's acknowledgement is pending (`settle_inflight_resize` runs after the queue is sealed, where the new signal cannot fire); and the destination looks for a failed worker only between frames — a long step inside the loop (hashing a chunk under `--checksum`, the mirror's delete pass, a send blocked because the source stopped reading) puts it off for as long as that step takes." Also there: the responder's accept loop does not watch its workers while it accepts the first sockets (bounded by the accept's own limit).

## Intake
Admitted on the reading; to be measured before it is fixed (a guard that hangs without the fix is the measurement).

## The fix to be made
Every wait the session makes while a data plane is open ends when a worker of that plane has failed: the resize's settlement and each long step inside the destination's loop, as the wait for the next control frame already does.

## Known gaps
- Not fixed; not measured.
