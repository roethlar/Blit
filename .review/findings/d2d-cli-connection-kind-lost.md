# d2d-cli-connection-kind-lost: between two daemons, the command's own connection to the destination daemon loses the kind of its failure

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; for the next openreview once fixed.

## Evidence
A destination daemon that resets every connection ends a daemon-to-daemon copy "delegated remote-to-remote transfer failed: operation was canceled", exit 1, and `--retry` does not try again: the two places that read the delegated stream's status format it as words (`run_delegated_pull`, `run_delegated_pull_until_started`, `crates/blit-core/src/transfers/remote.rs`). cr-r49-5 carried the kind for the destination daemon's connection to the SOURCE; this is the command's connection to the destination. Measured by the agent that fixed cr-r49-5, 2026-11-28

## Intake
Admitted.

## The fix to be made
The status's kind is kept on the error as every other route keeps it, and `--retry` acts on it.

## Known gaps
- Not fixed.
