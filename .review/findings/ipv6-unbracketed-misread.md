# ipv6-unbracketed-misread: an IPv6 address typed without brackets is read as some other address

**Severity**: MEDIUM
**Status**: Admitted — open
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: —
**Reviewer**: none — measured by the consistency sweep's third pass (an Opus 5.5 agent that ran the program and changed nothing), 2026-11-28, build `b319a4ac`, Linux; for the next openreview once fixed.

## Evidence
`blit copy ./src/ ::1:/m/p3/` (a daemon on `[::1]:47601`): "starting copy ./src/ -> [:]:1:/m/p3", then a failed name lookup for `[:]:1`, exit 1 — a host `:` and a port 1 nobody typed; `df`, `rm` and `list-modules` the same. `::1:47601:/m/p2/` works by accident (the text is split at its last colon). Read, not run: an address whose last group reads as a port is taken for host and port in silence (`fd00::1:2:/m/` would dial `[fd00::1]:2`; `parse_host_port`, `crates/blit-core/src/remote/endpoint.rs`). And `blit list-modules [::1]:47601:` is refused as "invalid port '47601:'", where the port is right and the path is missing. The manual: "An IPv6 address is written in brackets." `scp` takes `::1:/x` for a local name and `rsync` for its own daemon form; neither invents an address.

(Scripts and transcripts of the measuring: `target/agents/sweep4-target/scripts/` and `transcripts/` on the machine that made them — not in the repository.)

## Intake
Admitted.

## The fix to be made
A host that holds two or more colons outside brackets is refused, before anything is dialled, in words that say to write it in brackets and show the form; no address is ever guessed from one. A host and port with nothing after is refused for what is missing.

## Known gaps
- Not fixed.
