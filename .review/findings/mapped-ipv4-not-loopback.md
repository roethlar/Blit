# mapped-ipv4-not-loopback: a mapped IPv4 peer is the IPv4 address it is, judged and shown

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix mapped-ipv4-not-loopback`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A daemon bound to `::` serves both families and sees an IPv4 peer as `::ffff:127.0.0.1`: `blit jobs cancel 127.0.0.1:PORT ID` of a transfer another address started was refused ("may only be cancelled by the peer that started it", exit 1), where `[::1]:PORT` cancelled it — the rule there is that loopback may always cancel. The same client was listed `peer=[::ffff:127.0.0.1]:56716` by this daemon and `peer=127.0.0.1:…` by one bound to IPv4.

## Intake
Admitted.

## What
- `endpoint::peer_address`: a mapped address is its IPv4 form, the port kept. **Judged**: who may cancel compares the caller and the transfer's owner each as the address it is. **Shown**: every peer the daemon prints — the jobs table and `jobs list HOST`, the recent transfers, a watch's events, the daemon's job logs, the performance history's key. (The allowlist and `source_peer_observed` already read a mapped address so.)

## Guard proof
- `a_mapped_ipv4_caller_is_judged_as_the_ipv4_address_it_is`; `a_mapped_ipv4_peer_is_the_ipv4_address_it_is`; with the real binaries (`jobs_lifecycle.rs`; says so where `::` serves no IPv4), `a_daemon_on_both_families_takes_127_0_0_1_for_loopback` — the client from 127.0.0.1 is listed as 127.0.0.1, and 127.0.0.1 cancels a job `[::1]` started.
- The agent's mutations: the caller not normalized; the peer shown as stored; the normalizer returning a mapped address — each red. The working agent's own, on the rebased tree: the transfer's OWNER compared as it was stored — the unit guard red. Restored: green.

## Files changed
- `crates/blit-core/src/remote/endpoint.rs`; `crates/blit-daemon/src/active_jobs.rs`, `service/core.rs`; the guards.
- `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- Recent-transfer rows written before this still show the mapped form; the performance history's key for IPv4 clients of such a daemon changes, so the seeds learned for them are missed once.
- Windows, by reading: an IPv6 socket serves IPv6 alone by default there, so such a daemon sees no IPv4 peer.
