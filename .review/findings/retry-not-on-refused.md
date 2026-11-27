# retry-not-on-refused: the kind of a transport failure reaches --retry as a fact

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix retry-not-on-refused`)
**Reviewer**: none — found by the manual's rewriting, measured by the working agent 2026-11-27 (the consistency sweep's ledger); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Measured at `6309b34f`: `blit copy --retry 3 --retry-wait 1 src/ 127.0.0.1:1:/m/x/` — exit 1 after 0.04 s, no second attempt.

## Intake
Admitted 2026-11-27.

## What
The kind of the I/O failure never reached the decision to retry: the connection's error was written into a message and its chain dropped; a reset as the transfer opened became a refusal with no kind; the HTTP/2 client reports some failures in types of its own. The decision now reads the kind from types alone (`retry::kind_of`: an I/O error, a session's fault, an open's refusal, and the transport's own types for a connection that closed) — never from words (D-2026-11-24-1) — and the connection's error keeps its chain. A connection's thirty-second limit is a timed-out I/O error; a peer gone without a word is an early end. An unreachable host or network is among the kinds retried.

Reruns of `--retry 2 --wait 0`, counted (before → now): a refused connection, push and pull 0 → 2; a reset as the transfer opens 0 → 2; no route to the host 0 → 2; the daemon killed in mid-transfer 0 → 2; an unknown module, a read-only module, another contract 0 → 0, as they must be.

## Guard proof
- `crates/blit-cli/tests/retry_whole_transfer.rs` (new): `a_refused_connection_is_tried_again`, `a_reset_connection_is_tried_again`, `a_refusal_the_daemon_meant_is_not_tried_again` — reruns counted by a line in the diagnostics counter file (`transfer_retry <n>`) and by the connections a listener that resets every one is offered.
- The connection's chain dropped again: the refused guard red. The open's refusal without its kind: the reset guard red. Restored: green.

## Files changed
- `crates/blit-core/src/remote/retry.rs`, `remote/transfer/session_client.rs`, `client.rs`, `transport.rs`, `transfer_session/mod.rs` (`SessionFault::closed`, `with_io_kind_from`), `instrumentation`; `crates/blit-core/Cargo.toml` names `hyper` and `h2`, which the transport already brought in.
- `docs/cli/blit.1.md`, `CHANGELOG.md` — the words.

## Known gaps
- **Not retried still**: a name that does not resolve (the resolver's error carries no kind, so it could only be told by its words); and a daemon-to-daemon run whose destination daemon cannot reach the source (that error crosses as text; carrying its kind is a wire field).
- A send that meets "the peer closed" carries no kind (giving it one risks retrying an operator's own cancel).
- A connection that times out after thirty seconds is retried by its kind; not run end to end.
