# delegated-ipv6-source-uri: a daemon-to-daemon transfer from a source on an IPv6 address cannot start

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — release build at `6309b34f`, Linux, measured by the working agent 2026-11-27 (found by the manual's rewriting; the consistency sweep's ledger); for the next openreview.

## Evidence
`blit copy [::1]:PA:/m/tree/ 127.0.0.1:PB:/m/in/`: exit 1, `destination daemon cannot reach source (connecting to source ::1:58485: invalid endpoint uri http://[[::1]]:58485: invalid URI)` — the address is bracketed twice. Found by the data-port fix's agent.

## Intake
Admitted. A delegated transfer from any IPv6 source fails before it starts.

## The fix to be made
The source's address is bracketed once; a delegated transfer from an IPv6 source runs, with its guard (the data-port fix's own delegated guard leaves IPv6 out for this reason and takes it in).

## Known gaps
- Not fixed.
