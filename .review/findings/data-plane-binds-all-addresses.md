# data-plane-binds-all-addresses: a transfer's data connections listened on every address

**Severity**: HIGH — a daemon bound to one address (the loopback, one interface of several) accepted a transfer's data connections on all of them.
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix data-plane-binds-all-addresses`)
**Reviewer**: none — found 2026-11-27 by the agent that rewrote the manual, measured again by the working agent; written by an Opus 5.5 agent in a checkout of its own, checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Release builds, Linux, a daemon with `bind = "127.0.0.1"`, a `--checksum` pull of one 3 GiB file, `ss -ltn` sampled while it ran:
- before: the control port `127.0.0.1:36455` and **`0.0.0.0:45325`**;
- after: `127.0.0.1:35247` and **`127.0.0.1:41847`**; the pull complete, the bytes the same.
- **A second fault with the same cause**: a daemon bound to an IPv6 address could carry no transfer over the data plane — its listener on `0.0.0.0` is IPv4 only (`DATA_PLANE_FAILED: connecting data plane ::1:43401: Connection refused`, measured). With the fix: `[::1]:35865` and `[::1]:42337`, complete.

## Intake
Admitted 2026-11-27.

## What
- **A session's data-plane listener is bound to the address its control connection arrived on**, on a port the system picks — never to every address. The daemon takes that address from the request itself (`Request::local_addr()`, which this version of the transport fills from the accepted connection) and hands it to the session (`ResponderPolicy::data_plane_addr`); `prepare_responder_data_plane` binds it (`data_plane_bind_addr`).
- One listener serves both socket layouts and every added socket; it is the only listener a session opens. The client never listens. In a daemon-to-daemon transfer the source daemon listens where the other daemon's control connection reached it.
- A client of the IPv4 kind that reached a listener on `[::]` arrives on a mapped address (`::ffff:a.b.c.d`): the data plane binds the plain IPv4 address. An IPv6 address keeps its scope.
- Where the address is not known, or will not bind, no data plane is granted and the session rides the control stream — the fallback that was there; never "every address".
- The wire is unchanged: the grant still carries a port, and the client dials the host it reached the control plane on.

## Guard proof
- The listener's own address asserted: `a_session_data_plane_listens_only_where_its_control_connection_arrived` (core: loopback of both kinds and this machine's own address; daemon: through real frames, both layouts, with the other address refusing a connection while the session is held open); `a_daemon_bound_to_loopback_opens_each_data_plane_on_loopback_only` (the real binary).
- Transfers still ride the data plane whatever the daemon is bound to — loopback, one address of several, `0.0.0.0`, `[::1]`, `[::]` reached five ways, the client naming it `localhost` — pushed, pulled and as a delegated source: `sessions_ride_the_data_plane_whatever_the_daemon_is_bound_to`, `a_delegated_transfer_rides_the_data_plane_whatever_the_source_is_bound_to`.
- An address that will not bind, and none: no data plane, the session in-stream, both layouts.
- The agent's mutation — the old bind put back by hand: six guards red ("the data plane listens where its session arrived (127.0.0.1:9031), not on 0.0.0.0:39807"; "a daemon bound to 127.0.0.1 accepted a data-plane connection on 10.1.10.151:42885"; "daemon bound to ::1 … push fails"); restored, green.
- The guards find this machine's other address at run time and say SKIPPED, loudly, where it has none.

## Files changed
- `crates/blit-core/src/transfer_session/data_plane.rs` — `data_plane_bind_addr`, the bind.
- `crates/blit-core/src/transfer_session/mod.rs` — `ResponderPolicy::data_plane_addr`, carried to the responder.
- `crates/blit-daemon/src/service/core.rs` — the request's local address.
- `crates/blit-daemon/src/service/transfer_session_e2e.rs`, `delegated_session_e2e.rs`, `crates/blit-core/tests/transfer_session_roles.rs`, `crates/blit-cli/tests/data_plane_bind.rs` (new).
- `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md`, `docs/STATE.md` — the words.

## Known gaps
- **A daemon on the loopback reached through a forwarder on the same machine** (a proxy or a port forward on a public address): its data port used to be reachable on the public address and is now on the loopback alone, so the client's data connection is refused and the transfer fails (`DATA_PLANE_FAILED`); a refused data connection does not fall back. Such a setup needs `--force-grpc-data` on the daemon or `--force-grpc` on the client. Reasoned, not run. Said in the CHANGELOG.
- A name that resolves to several addresses of one daemon: the data connection tries each in turn; one that refuses costs a refused connect, one that drops costs the connect limit. Reasoned, not run.
- Not run on Windows or macOS: a `[::]` listener is IPv6 only on Windows (those cases stand down there at run time); a link-local address only in the helper's own guard.
- **Found on the way, not this finding's** (the consistency sweep): a delegated transfer from an IPv6 source fails before any data plane, `invalid endpoint uri http://[[::1]]:33109` — the address bracketed twice; mDNS announces every address of the machine whatever `--bind` says; `--bind`'s help says "Host/IP" where a host name is refused and an IPv6 address needs brackets.
