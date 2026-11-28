# ipv6-zone-three-readings: a link-local address's zone is read three ways

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
The client takes `[fe80::…%enp16s0]` and `%2`. `blit-daemon --bind fe80::…%enp16s0`: "not an address to listen on (invalid socket address syntax)", exit 1 — only `%2` is taken, while the daemon itself prints `listening on [fe80::…%2]:47603` and `ip` names the zone `%enp16s0`; with no zone: "cannot listen on [fe80::…]:47601: Invalid argument", with no word that a zone is wanted. `allowed_source_hosts = ["fe80::…%enp16s0"]` (or `["::1%lo"]`) starts the daemon — "delegated pull enabled (1 allowlist entries)" — and the entry is then taken for a host name that admits nothing: the source is refused as "… was not authorized by an IP/CIDR entry (hostname entries do not authorize special ranges)". The manual: an entry "that cannot be read stops the daemon at start".

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
One reading of an address with a zone, by name or by number, wherever an address is taken: `--bind` accepts both; an allowlist entry that carries a zone is either read as the address it is or stops the daemon at start, never kept as a name that admits nothing; a link-local address given to `--bind` without a zone is refused in words that say a zone is needed.

## Known gaps
- Not fixed.
