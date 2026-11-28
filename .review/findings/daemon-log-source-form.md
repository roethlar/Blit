# daemon-log-source-form: a delegated pull's log names both ends as blit writes and takes them

**Severity**: LOW
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix daemon-log-source-form`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit jobs log HOST ID` of a daemon-to-daemon transfer: "start delegated-pull [::1]:61701/m/s4/ -> /m/det1" — no colon before the module, so pasted back it is a local path; the destination with no host.

## Intake
Admitted.

## What
- Both ends are written `HOST:PORT:/MODULE/PATH` (`HOST:PORT://PATH` for a default root; the port left out when it is 9031; IPv6 in brackets): the source by its locator, the destination by the address of this daemon the request reached. "[::1]:61701:/m/s4/ -> 127.0.0.1:61702:/m/det1".

## Guard proof
- `a_delegated_pull_names_both_ends_as_blit_takes_them` (each end read back by the endpoint's own parser); the assertion of `a_delegated_pull_logs_each_file_and_the_failure` changed in place to pin both ends.
- The agent's mutations: no colon before the module; the destination without its host — each red.

## Files changed
- `crates/blit-daemon/src/service/core.rs`; the guards.
- `docs/plan/CONSISTENCY_SWEEP.md` — the ledger.

## Known gaps
- The daemon's own push and pull log lines still name the client by its passing port and this daemon's end without a host.
