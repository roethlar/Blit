# retry-not-on-mid-frame-loss: a connection that ends in the middle of a message is not tried again

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
A connection closed in the middle of a message is, beneath the transport, an error of no kind ("bytes remaining on stream"), so `--retry` does not act on it, on any route — while the same loss between two messages is retried. Measured twice by fixing agents (a relay that cuts mid-frame: three runs in six ended exit 1 with no rerun), 2026-11-28

## Intake
Admitted.

## The fix to be made
The loss is told by a structured fact where the transport gives one — never by the words — and tried again like any other lost connection; if the transport gives none, that is said here and the owner asked whether to widen what `--retry` retries.

## Known gaps
- Not fixed.
