# send-side-close-no-kind: a connection lost while blit sends keeps its kind, and --retry runs the transfer again

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix send-side-close-no-kind`)
**Reviewer**: none — met by a fixing agent, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Reproduced with the real binaries, a relay that forwards the daemon's first whole message and then closes at once, `--retry 1`: a push and a pull ended exit 1 with no rerun, five runs in five ("transfer transport peer closed"); the destination daemon's pull from its source, four in five. A reset at once, and a close 300 ms later, were always tried again.

What the call held at that moment: the command's first frame found its request stream gone — and the call's inbound side still held the daemon's greeting and then the status that ended the call, with the lost connection's kind beneath it (`BrokenPipe`). The reason existed on every route; it was not in the sender's hands.

## Intake
Admitted.

## What
- The two halves of a session's connection share what the call's inbound side holds (`Inbound`, in `crates/blit-core/src/transfer_session/transport.rs`). A sender whose frame is refused reads on to the inbound's end and returns `PeerClosed`, which carries the I/O kind beneath the status that ended the call — read from the status's chain of sources as every other route reads one, never from words. `--retry` reads it (`remote::retry::kind_of`).
- **No kind** — and so final, as before — when the peer sent its own refusal before the end, when the status it answered has no I/O beneath it, or when the call ended cleanly. Everything the sender read is kept, in order, for the receiving half, which reads exactly what it would have.
- The message is word for word what it was.

## Guard proof
- With the real binaries (`crates/blit-cli/tests/retry_whole_transfer.rs`, Unix): `a_push_closed_as_it_starts_is_tried_again`, `a_pull_closed_as_it_starts_is_tried_again`, `a_daemon_to_daemon_pull_closed_as_it_starts_is_tried_again` — the relay cuts once, exit 0, one rerun, the files landed. Units, every system: `a_frame_sent_on_a_lost_connection_carries_its_kind`; `a_frame_sent_on_a_call_the_peer_ended_carries_no_kind` (its refusal and then a lost connection; a status it answered; a clean end — each also reading the frames in order afterwards). Against the real daemon service in one process: `a_frame_sent_after_the_daemon_refused_carries_no_kind`.
- The agent's mutations: the kind dropped (the unit red; push and pull red five in five, daemon to daemon four in five); every failed send called a lost connection (the no-kind unit and the in-process guard red); the peer's own refusal ignored (red); what was read ahead not handed on (red); the classifier not reading it (red). The working agent's own, on the rebased tree: a call that ended with no I/O beneath it called a lost connection — `a_frame_sent_on_a_call_the_peer_ended_carries_no_kind` red (the in-process guard, whose case is the peer's own refusal, stays green). Restored: green.

## Files changed
- `crates/blit-core/src/transfer_session/transport.rs` (a new public type, `PeerClosed`), `remote/retry.rs`; `crates/blit-daemon/src/service/transfer_session_e2e.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A sender whose frame is refused now waits for the call's inbound side to end.** A lost connection ends every stream and a peer that ends a call resets it; keepalive bounds a dead connection.
- A daemon that ends a call cleanly and without a word: the sending side says no kind (final), where the receiving side calls the same thing an early end and tries again.
- A `--detach`ed daemon-to-daemon transfer is not tried again, as before; nor is a connection cut in the middle of a message (retry-not-on-mid-frame-loss, with the owner).
- The guards with the real binaries are Unix's (the relay); the units and the in-process guard run everywhere.
