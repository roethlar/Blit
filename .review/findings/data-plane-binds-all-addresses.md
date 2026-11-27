# data-plane-binds-all-addresses: a transfer's data connections listen on every address

**Severity**: HIGH — a daemon bound to one address (the loopback, one interface of several) accepts a transfer's data connections on all of them.
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — found 2026-11-27 by the agent that rewrote the manual, measured again by the working agent; for the next openreview.

## Evidence
Release build, Linux, a daemon with `bind = "127.0.0.1"`, a `--checksum` pull of one 3 GiB file from it, `ss -ltn` sampled while it ran:
- the control port: `127.0.0.1:46507`;
- **a second listener for as long as the transfer ran: `0.0.0.0:39905`**, gone when it ended.
- Why: the responder binds its data-plane listener without the address it serves on (`crates/blit-core/src/transfer_session/data_plane.rs`, `prepare_responder_data_plane`).
- A connection there must still present the session's token; the listener is reachable all the same, on a machine whose operator chose one address.

## Intake
Admitted. `--bind` is the operator's statement of where the daemon may be reached; the data plane is part of the daemon.

## The fix to be made
A session's data-plane listener is bound to the address its control connection came in on (so a daemon bound to several addresses opens the data plane only where the session is), never to every address. The same for whichever end of a session is the responder.

## Known gaps
- Not fixed.
