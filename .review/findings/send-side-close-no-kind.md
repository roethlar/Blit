# send-side-close-no-kind: a connection lost while blit is sending keeps no kind, and is not tried again

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-28; for the next openreview once fixed.

## Evidence
At the start of a push, a pull, or a destination daemon's pull from its source, a plain close of the connection was never tried again by `--retry` (three runs in three); the same close, or a reset, 300 ms later was. `GrpcClientFrameTx::send` and `GrpcDaemonFrameTx::send` (`crates/blit-core/src/transfer_session/transport.rs`) turn the closed request stream into `transfer transport peer closed` with no kind. A structured fact exists: the channel's send error says the call is gone, and the inbound status says why, with its kind.

## Intake
Admitted.

## The fix to be made
The send's failure carries the kind of the status that ended the call, read as every other route reads one, and `--retry` acts on it; a refusal the daemon meant stays final.

## Known gaps
- Not fixed.
