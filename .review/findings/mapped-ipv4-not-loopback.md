# mapped-ipv4-not-loopback: on a daemon bound to both families, 127.0.0.1 is not loopback

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
A daemon with `--bind ::` serves both families and sees an IPv4 peer as `::ffff:127.0.0.1`. `blit jobs cancel 127.0.0.1:47601 ID` of a transfer another address started is refused ("may only be cancelled by the peer that started it"), where `blit jobs cancel [::1]:47601 ID` cancels it: `caller.ip().is_loopback()` (`crates/blit-daemon/src/active_jobs.rs`) is false for a mapped address, though the rule there is that loopback may always cancel. The same client is listed as `peer=[::ffff:127.0.0.1]:34210` by this daemon and `peer=127.0.0.1:53280` by one bound to IPv4.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A mapped IPv4 address is the IPv4 address it is, wherever a peer is judged or shown: loopback is loopback, an allowlist entry is met as before, and a peer is printed in one form whatever the daemon is bound to.

## Known gaps
- Not fixed.
