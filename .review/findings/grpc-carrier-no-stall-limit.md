# grpc-carrier-no-stall-limit: a link gone silent on the in-stream carrier no longer hangs a transfer

**Severity**: HIGH
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix grpc-carrier-no-stall-limit`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own, brought by it onto what had landed meanwhile, stacked and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit copy --force-grpc HOST:/m/slowsrc/ ./hang1/` with the relay frozen: "stalled" once a second for as long as it was left — it ended only when killed. The data plane against a frozen daemon ends in 30 s.

## Intake
Admitted.

## What
- **Cause, proved by the agent with the real binaries** (a relay that holds, cuts, or holds after the Nth message of a kind): (a) on the in-stream carrier the DESTINATION's receive had no limit at all — the stall guard wraps data sockets only; (b) the opening — the call's answer, the hello, the open, the accept — had none at either end; (c) the client's channels had no HTTP/2 keep-alive, so where nothing is owed, or at the in-stream SENDER, nothing ever ended the wait.
- **The destination's wait counts toward the stall limit while it is owed bytes** (D-2026-11-27-1): a record open on the control lane, or a need asked for and not begun, from the manifest's end to the source's (`NeedLedger::control_lane_owed`); the opening is owed at once, at both ends. The clock is the call's own bytes (each HTTP/2 DATA frame: `InboundProgress`), counted from the later of the wait's start and the last byte — so a slow link is never a stall, and what this end did between two receives is not the peer's silence. It ends as the data plane's does: `TimedOut`, "transfer stalled: no data received for 30s", the kind `--retry` acts on. The limit is the data plane's 30 s.
- **Every client channel has keep-alive** (30 s, 90 s to answer), read as a timeout when it ends a call; the call's opening and a delegated pull's are bounded by the limit.
- **Measured again by the agent on the tree it brought across** (release build; seconds after the link froze): a pull, mid-file — the command 30.1, stalled (it hung); a push, mid-file — the daemon 30.1, stalled, and the command 119.2 by keep-alive (both hung); before the first byte, both carriers and both directions — 30.1 (hung); a push at 30 KB/s — finishes, 105.2; a destination busy deleting — a pull ends 0 at 2.3, never taken for a stall.
- No message and no version changed. An older peer keeps its own waits.

## Guard proof
- Fourteen tests, every system: five of the clock on a paused timer (`transfer_session::transport`), the ledger's account, the client's keep-alive, a delegated pull's opening, and `crates/blit-daemon/src/service/stall_e2e.rs` — the real service and the real clients over a relay that is held or slowed: silent mid-file each way, before the first byte on both carriers, a session opened and then silent, a slow link both ways, a destination busy with a delete pass of 100,000 entries.
- The agent's thirteen mutations (no owed stall; the lane never owed; owed after the source's end; either clock not told; the opening not owed; the call's opening unbounded; no keep-alive; a keep-alive's end not read as a timeout; the daemon passing no clock; the clock from the last byte alone; counting when nothing is owed; a delegated pull's opening unbounded) — each red; three run again on the tree brought across.
- The working agent's own, on the stack that lands: the stall given another kind than the one `--retry` acts on — two of the clock's units and `an_in_stream_pull_whose_link_goes_silent_in_mid_file_ends_as_stalled` red (the other five of that file ask that the transfer ended, not of what kind). Restored: green.

## Files changed
- `crates/blit-core/src/transfer_session/transport.rs`, `need_ledger.rs`, `mod.rs`, `client.rs`, `remote/grpc_server.rs`, `remote/retry.rs`, `remote/transfer/session_client.rs`, `transfers/remote.rs`; `crates/blit-daemon/src/main.rs`, `service/`; the guards.
- `docs/cli/blit.1.md`, `docs/TRANSFER_SESSION.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **The in-stream SENDER has no 30-second limit of its own**: while a destination hashes it does not read, and a limit on the sender's own sends would end healthy `--checksum` runs (D-2026-11-27-1). So a frozen push ends at the COMMAND by keep-alive, in about two minutes, and every wait where nothing is owed ends the same way.
- **A daemon's own keep-alive (30 s, 20 s to answer) still cuts an in-stream pull on a link slower than about 100 KB/s** — measured at 30 KB/s: failed at 72.5 s, with a kind that is not retried. The ping waits behind what the daemon has already sent. With the owner (the batch's twenty-fifth question).
- A stall has the data plane's kind (`TimedOut`), none of its own; a call ended by keep-alive is a broken pipe or a timeout. All are retried.
- A destination that ends by the limit sends its reason into the frozen link: the peer does not get it.
- Windows and macOS: compiled and linted only.
