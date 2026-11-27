# delegated-ipv6-source-uri: one builder turns a host and a port into a URI and a dial target

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix delegated-ipv6-source-uri`)
**Reviewer**: none — found by the manual's rewriting, measured by the working agent 2026-11-27 (the consistency sweep's ledger); fixed by an Opus 5.5 agent in a checkout of its own, rebased and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
Measured at `6309b34f`: `blit copy [::1]:PA:/m/tree/ 127.0.0.1:PB:/m/in/` — `invalid endpoint uri http://[[::1]]:58485`, exit 1. After: `Delegated remote-to-remote transfer complete: 2 file(s)`, exit 0.

## Intake
Admitted 2026-11-27 (found by the data-port fix's agent).

## What
- The delegated pull kept its validated IPv6 source bracketed, and the URI's builder bracketed it again. **Two more of the same cause**: the daemon made its listening address by joining text (`--bind ::1` did not start at all — an address had to be written `[::1]`), and the data plane's dials joined a host and a port the same way, working for a bare IPv6 host only because the resolver took the whole text for a name.
- One place now holds the rule (`remote::endpoint`: `bare_host`, `authority`, `control_plane_uri`, `dial_target`), and every caller uses it: each control-plane connection, the delegated pull, both dials of the data plane, the daemon's own listening address. An address with a zone is left bare for dialing, where the system reads the zone.

## Guard proof
- The data-port fix's delegated guard takes `::1` and `::` in (it left them out, saying why); `crates/blit-cli/tests/ipv6_endpoints.rs` (new): `a_daemon_on_an_ipv6_address_serves_a_push_and_a_pull` — the real daemon on `--bind ::1`; the builder's own guards (every form of a host; a dial that reaches an IPv6 socket bare, bracketed and by its zone; a daemon listening on any form). Each stands down, saying so, on a machine with no IPv6.
- The URI's fix undone: `invalid endpoint uri http://[[::1]]:…`. The listening address joined as text again: red. Restored: green.

## Files changed
- `crates/blit-core/src/remote/endpoint.rs`, `remote/transfer/data_plane.rs`, `transfer_session/data_plane.rs` (the two dials), `crates/blit-daemon/src/main.rs` (`listen_address`), `service/delegated_pull.rs`, `service/core.rs` (a label).
- `CHANGELOG.md` — the words.

## Known gaps
- A link-local source named with a zone loses the zone in the delegation's own check of the address (read, not run).
- mDNS still announces IPv4 addresses only.
