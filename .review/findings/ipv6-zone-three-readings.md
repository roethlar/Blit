# ipv6-zone-three-readings: an address with a zone is read one way wherever an address is taken

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ipv6-zone-three-readings`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
`blit-daemon --bind fe80::…%enp16s0`: "not an address to listen on (invalid socket address syntax)" — only `%2` was taken, though the daemon prints its own address with a zone and the client takes both; with no zone: "cannot listen on [fe80::…]:PORT: Invalid argument (os error 22)". `allowed_source_hosts = ["fe80::…%enp16s0"]` (or `["::1%lo"]`) started the daemon, and the entry was then a host name that admitted nothing: every delegated pull from that source was refused as needing "an IP- or CIDR-form authorization".

## Intake
Admitted.

## What
- **One reading of an address as text** (`ip_literal`, `IpLiteral { ip, zone }` in `endpoint.rs`): IPv4, or IPv6 bare or in brackets, with a zone after `%`. A zone that is a number is taken as written; a name is given to the system's own resolver — the reading the client's dial already had.
- **`--bind`** takes a zone by name or number, and prints what it listens on with the zone's number, a form `blit` takes back. A link-local address with no zone is refused in words that say one is needed; a zone the system cannot read is refused as no interface to reach the address through.
- **The allowlist fails closed.** An entry written with a zone is NOT read as the bare address: the daemon stops at start, in words that say an entry names an address, matched whatever interface it is reached through, and to write it without its zone. (The agent's first build read such an entry as the address on ANY interface; the working agent sent that back — an allowlist must not admit more than was written, and the same link-local address on another link can be another machine.) A `%` that makes no zoned address stops the daemon too. A zone-less entry still admits a source written with a zone (cr-r49-6).
- A delegated SOURCE written with a zone is an address, never a host name: its zone goes to the resolver as written (a host name's normalizing had lowercased an interface's name).

## Guard proof
- The daemon's `a_daemon_takes_a_zone_by_its_number_and_by_its_name` (the by-name part where the system names `lo`; says so elsewhere); the gate's guards on an entry with a zone and on a source with one; with the real binaries (Linux: it reads the machine's own link-local address, and says so where there is none), `an_address_with_a_zone_is_read_one_way_by_the_daemon_and_the_client`. Changed in place: `a_daemon_listens_on_any_form_of_an_address` (its cases the same; the reading is asynchronous now).
- The agent's mutations: zones read as numbers only; the no-zone check off; zoned entries kept as host names; a zoned source normalized as a host name — each red. And for the allowlist's change, sent back by the working agent: an entry with a zone read as the bare address again — the gate's guard (renamed to the rule: `an_entry_with_a_zone_stops_the_daemon_and_says_to_write_the_address_alone`) and the guard with the real binaries red (the daemon started). Restored: green. Changed in place: `a_source_with_a_zone_is_an_address_and_its_zone_is_read_as_written` (its entry is the address alone now).

## Files changed
- `crates/blit-core/src/remote/endpoint.rs`; `crates/blit-daemon/src/main.rs`, `delegation_gate.rs`; the guards.
- `docs/cli/blit.1.md`, `docs/cli/blit-daemon.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **An allowlist entry cannot limit an address to one interface**; one written so stops the daemon. Honouring the interface is not built.
- `--bind ::1%lo` is refused as "reads `lo` as no interface": true of the system's reading (it reads a zone's name for a link-local address only), and odd to read.
- Windows, by reading: its resolver takes a zone by number only, so a name is refused there — by the daemon as by the client. macOS: names are read (`en0`). Neither was run.
