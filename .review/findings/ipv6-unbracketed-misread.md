# ipv6-unbracketed-misread: a host with a colon outside brackets is refused, never read as an address

**Severity**: MEDIUM
**Status**: Fixed; awaiting review
**Branch**: — (default-branch mode; fixes land on master)
**Commit**: this commit (`Fix ipv6-unbracketed-misread`)
**Reviewer**: none — measured by the consistency sweep's third pass, 2026-11-28; fixed by an Opus 5.5 agent in a checkout of its own and checked by the working agent (D-2026-11-27-6); for the next openreview.

## Evidence
A daemon on `[::1]:61701`: `blit copy ./src/ ::1:/m/p3/` said "starting copy -> [:]:1:/m/p3" and failed a name lookup of `[:]:1`; `list-modules ::1`, `df`, `rm`, `jobs list ::1`, `ls ::1` all dialled `[:]:1`; `::1:61701:/m/p2/` and `list-modules ::1:61701` worked by luck (the text was split at its last colon); `list-modules [::1]:61701:` was refused as "invalid port '61701:'"; `list-modules localhost:61701:` dialled `[localhost:61701]:9031`.

## Intake
Admitted.

## What
- **One reading of a daemon's part, for every command** (`parse_host_port`, `crates/blit-core/src/remote/endpoint.rs`): a host holds no `:` outside brackets. Two or more colons there is a refusal with a TYPE (`AddressRefusal::Unbracketed`), before anything is dialled: "'::1': a host with a ':' in it is an IPv6 address, and an IPv6 address is written in brackets: [::1]:/module/path, [::1]:PORT:/module/path". `HOST:PORT:` with nothing after is refused for what is missing (`NothingAfterPort`), not as a bad port. No address is ever made up from such a word — the forms that worked by luck are refused too.
- A transfer's operand tells the cases apart by the refusal's type, never its words: a bare word shaped like an address (it ends in `:` or `:PORT`) is refused; any other bare word with colons (`a:b:c`, `notes:v2`) is a local path, as before. Windows paths (`C:\data`, `C:/data`, `\\server\share`) and names under `./` are read as before.

| Typed | Before | Now |
|---|---|---|
| `::1:/m/p3/` | the daemon `:` on port 1 | refused: write it in brackets |
| `::1:47601:/m/p2/`, `fd00::1:2:/m/` | a daemon and a port, by luck | refused |
| `::1`, `::1:47601`, `::` (as a HOST) | dialled `[:]:1`, or worked by luck | refused |
| `localhost:47601:`, `[::1]:47601:` | `[localhost:47601]:9031`; "invalid port"; or a local folder of that name | refused: nothing after the port |
| `[::1]`, `[::1]:47601:/m/`, `[fe80::1%eth0]:47601:/m/`, `host:47601:/m/x` | read | read, the same |
| `a:b`, `notes:v2`, `./::1`, `C:\data` | local | local, the same |

## Guard proof
- `a_host_with_a_colon_outside_brackets_is_never_read_as_an_address`; `an_unbracketed_ipv6_daemon_is_refused_and_a_local_name_stays_local`; with the real binaries (`crates/blit-cli/tests/ipv6_endpoints.rs`; says so where the machine has no IPv6 loopback), `an_ipv6_address_without_brackets_is_refused_before_anything_is_dialled` — nothing is dialled, nothing lands, `[::1]:PORT:` is refused for what is missing, `[::1]:PORT` answers.
- The agent's mutations: the old split at the last colon (all three red: `list-modules ::1:PORT` listed the modules); the refusal's type not read by a transfer's operand; the missing-after-port refusal off — each red.

## Files changed
- `crates/blit-core/src/remote/endpoint.rs`, `endpoints.rs`; the guards.
- `docs/cli/blit.1.md`, `CHANGELOG.md`, `docs/plan/CONSISTENCY_SWEEP.md` — the words.

## Known gaps
- **A bare word that IS an IPv6 address but does not end like a port (`fe80::1%eth0`, `2001:db8::abcd`) is still a local folder name for `copy`, `mirror` and `move`** — `blit copy ./src/ fe80::1%eth0` makes a folder of that name — while `list-modules` and `jobs` refuse it. Put to the owner.
- `::/m/` is refused as "missing host before ':'", not in the bracket words.
- A run recorded with an unbracketed form is refused, in the bracket words, by a rerun or a retry of it.
- `blit completions remote` reads its operand another way and calls a refused address a local path.
