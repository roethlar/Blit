# d2d-cli-connection-kind-lost: a daemon-to-daemon copy's own lost connection to the destination keeps its kind, and --retry tries it again

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix d2d-cli-connection-kind-lost`)
**Reviewer**: none — met by a fixing agent, 2026-11-27/28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A destination daemon that reset every connection ended a daemon-to-daemon copy "delegated remote-to-remote transfer failed: operation was canceled", exit 1, with no rerun: the two places that read the delegated stream's status made words of it.

## Intake
Admitted — cr-r49-5 carried the kind for the destination daemon's connection to the source; this is the command's own connection to the destination.

## What
- The status's kind is kept on the error (`delegated_status_report`), as every other route reads a status, in both places `run_delegated_pull` meets one: when the request opens and while the stream is read. A status the daemon ANSWERED has nothing beneath it, carries no kind, and stays final.
- **Not for `--detach`**: there the destination runs the transfer whether or not the command hears that it started, so trying again after the connection was lost could run two transfers into one destination at once. Left as it was, and said in the code.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/retry_whole_transfer.rs`, Unix): `a_destination_daemon_that_resets_is_tried_again`; `a_delegation_stream_lost_in_mid_transfer_is_tried_again` (a relay that forwards the destination daemon's first whole message and then resets: one cut, one rerun, exit 0, the files landed). Unit: `a_status_on_the_destination_connection_keeps_its_kind` (a reset beneath a status is retried; a refusal whose WORDS say "reset" is not). `a_refusal_a_daemon_meant_daemon_to_daemon_is_not_tried_again` stays green.
- The kind dropped: all three red, with the finding's words. Each of the two places put back alone: its own guard red, the other green. Restored: green.

## Files changed
- `crates/blit-core/src/transfers/remote.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A detached transfer whose connection to the destination is lost is not tried again** (above).
- A stream the daemon ends cleanly with no summary carries no kind, as before; not measured.
- **A connection lost while the command is SENDING keeps no kind** — at the start of a push or a pull a plain close is never tried again (`send-side-close-no-kind`, admitted beside this batch).
- The guards are Unix's (the reset they make).
