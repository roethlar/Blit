# BLIT-DAEMON(1) blit 1.0.0 Manual
% Blit v2 Team
% 2026-11-27

## NAME
blit-daemon – serve directories to `blit` clients

## SYNOPSIS
```
blit-daemon [--config PATH] [--bind ADDR] [--port PORT] [--root PATH]
            [--no-mdns] [--mdns-name NAME] [--force-grpc-data]
            [--no-server-checksums] [--metrics]
blit-daemon --help
blit-daemon --version
```

## DESCRIPTION
`blit-daemon` makes directories of this machine reachable by `blit(1)`:
`blit` copies to and from them, and lists, measures, searches and removes
in them. Each directory it serves is a **module**, named in the
configuration file; a client writes `HOST:/MODULE/PATH`. The daemon may also
serve one **default root**, which a client writes `HOST://PATH`.

The daemon listens for clients on one TCP port, 9031 unless told
otherwise. For each transfer it also opens a data port of its own, chosen by the
system, on the address that transfer's client reached; see SECURITY. It announces
itself on the local network by mDNS unless told not to, so `blit scan`
finds it.

A daemon can also fetch files from another daemon itself, when a client
asks for a transfer between two daemons. This is off unless the
configuration turns it on; see DELEGATION.

It runs in the foreground until it is stopped, and writes what it does to
standard output and standard error.

## OPTIONS
An option given on the command line overrides the configuration file.

- `--config PATH` — read the configuration from PATH. Without it the
  daemon reads `/etc/blit/config.toml` on Unix, or
  `C:\ProgramData\Blit\config.toml` on Windows, when that file exists, and
  runs with no configuration file otherwise. A configuration file that
  cannot be read or parsed, that holds a key or table the daemon does not
  know, or that writes a table as something else (a list, a value), stops
  the daemon — the file named here and the default one
  alike.
- `--bind ADDR` — the address to listen on for clients (default
  `0.0.0.0`): an IPv4 or IPv6 address, the latter with or without
  brackets (`::1`, `[::1]`). A host name is refused. A link-local address
  names its interface after a `%`, by name or by number (`fe80::1%eth0`,
  `fe80::1%2`), and is refused without one. The daemon says where it
  listens with the interface's number (`listening on [fe80::1%2]:9031`),
  a form `blit` takes.
- `--port PORT` — the port to listen on for clients (default 9031).
- `--root PATH` — serve PATH as the default root, read-write. It is served
  whether modules are defined or not.
- `--no-mdns` — do not announce the daemon by mDNS.
- `--mdns-name NAME` — announce under NAME instead of `blit@HOSTNAME`.
  Ignored, with a message, when mDNS is off.
- `--force-grpc-data` — carry file data over the client connection instead
  of opening a separate data port. Transfers then say `[gRPC fallback]`.
- `--no-server-checksums` — refuse transfers that ask to compare file
  contents (`blit ... --checksum`); such a transfer fails with
  `CHECKSUM_DISABLED`.
- `--metrics` — count transfers and errors, print a `[metrics]` line on
  standard error after each one, and report the counts in
  `blit jobs list HOST`.
- `-h`, `--help` — print help.
- `-V`, `--version` — print `blit-daemon` and its version, `1.0.0+`
  followed by the commit it was built from.

## CONFIGURATION
The configuration file is TOML. Every key is optional but a module's
`name` and `path`. **A key or table the daemon does not know stops it from
starting**: each is named with its line, the table it is in and the keys
that table takes (`unknown key `readonly` in [[module]] #1 (name =
"test"); did you mean `read_only`?`). Nothing is taken under two
spellings and nothing is guessed. So does a table of the wrong shape:
`[daemon]`, `[delegation]` and `[jobs]` are tables, and each `[[module]]` is
one; written otherwise — `jobs = [7]`, `module = "x"`, `[module]` with
single brackets — each is named with its line, what it is written as and
what that table takes.

```toml
[daemon]
bind = "0.0.0.0"          # --bind
port = 9031               # --port
no_mdns = false           # --no-mdns
mdns_name = "nas"         # --mdns-name
root = "/srv/blit"        # --root
root_read_only = true     # the default root refuses writes
no_server_checksums = false   # --no-server-checksums
motd = "text"             # printed on the daemon's own output at start

[[module]]
name = "backup"           # required: what clients write
path = "/mnt/backups"     # required: the directory served
read_only = true          # refuse writes and removals (default false)
comment = "text"          # kept for people; clients are not shown it
delegation_allowed = true # see DELEGATION (default true)

[delegation]
allow_delegated_pull = false   # see DELEGATION (default false)
allowed_source_hosts = []      # see DELEGATION

[jobs]
keep = 50                 # job logs kept (the newest)
```

### Modules
Each `[[module]]` serves one directory. Names must be unique and not
empty. A module's path must exist when the daemon starts, or the daemon
does not start. `read_only = true` refuses every write, `rm` and
`find -delete` in the module, and a `move` from it — before anything is
copied, since a move removes its source. A client can never remove a module itself,
and nothing it reads, writes, lists, measures or removes can reach outside
the module's directory: a path whose way leaves the module — through a
symbolic link on it, or at its end when the request goes through that — is
refused by a walk beneath the module's root that looks at nothing outside
it, whether what the link points to is there or not, and always in the same
words, naming the path as it was asked and nothing of the daemon's machine:
`path containment: 'x': the path leaves the module`. A listing (`ls`,
`find`, `du`, the completion of a path) and a measure (`df`) are made of the
place reached beneath the module's root held, never of a path looked up
again. A link
asked for as itself (`HOST:/module/link`, nothing after it) is data: it is
read by its name in the directory that holds it, and carried as the link;
nothing it points to is looked at. A tree it serves is
walked and its files are read, and a file it receives is written, beneath
the directory the request was found to name — a destination not there yet is made beneath the deepest
part of it that was — never through a symbolic link put there afterwards
(Linux and macOS; a daemon pulling from another daemon writes so too). A
module's directory is
resolved when the daemon starts; if it, or a directory above it, is later
replaced by a symbolic link, `rm` and `find -delete` refuse and remove
nothing until the daemon is started again.

`blit list-modules HOST` shows each module's name, whether it is
read-only, and its path on this machine.

### The default root
`root` (or `--root`) is served as `HOST://PATH`, read-write unless
`root_read_only = true`; `--root` is always read-write. `root_read_only =
true` with no `root` in the file is refused: it would protect nothing.

With no module defined, the default root is served as the module
`default` as well. With no module and no root, the daemon serves its
working directory as `default`, and warns. With modules and no root, a
`HOST://` request is refused, and the daemon warns at start.

## DELEGATION
`blit copy HOST1:/m/a/ HOST2:/m/b/` asks the daemon on HOST2 to fetch the
files from HOST1 itself, so the data does not pass through the client. The
daemon at the destination must allow it:

- `allow_delegated_pull = true` turns it on. It is off by default; the
  client then fails with the daemon's reason, and there is no other route.
- `allowed_source_hosts` limits which sources the daemon will fetch from:
  host names, IP addresses and CIDR blocks (`"10.0.0.0/8"`, `"nas.lan"`,
  `"[::1]"`). Empty means any source. Every address a source name resolves
  to must be allowed. A loopback, link-local, unique-local or unspecified
  address is allowed only by an IP or CIDR entry, never by a host name. An
  address is matched without its interface: `"fe80::1"` allows a source
  written `fe80::1%eth0`, and the daemon reaches it on that interface. An
  entry cannot limit an address to one interface: one written with an
  interface (`"fe80::1%eth0"`) stops the daemon at start, as does any
  other entry that cannot be read.
- `delegation_allowed = false` on a module keeps that module from being
  the destination of such a transfer. It cannot allow what the daemon-wide
  switch forbids.

`blit scan` and `blit jobs list HOST` show whether a daemon has delegation
on.

## FILES
- `/etc/blit/config.toml`, `C:\ProgramData\Blit\config.toml` — the default
  configuration file.
- The state directory: `$STATE_DIRECTORY` when it is set (systemd sets it
  for a unit with `StateDirectory=`), otherwise the configuration
  directory of the user the daemon runs as, as `blit(1)` FILES names it.
  It holds `jobs/logs/` (a log for each part the daemon played in each
  transfer; `[jobs] keep` of them), `perf_local.jsonl` (the daemon's
  performance history), `perf_seeds.json` (what its planner learned, as
  `blit(1)` FILES says), `recents.jsonl` (the recent transfers that `blit
  jobs list HOST` shows, kept across restarts, each with the directories and
  the links its destination made and how many entries its source did not
  carry, by kind)
  and `machine-id`. A
  `recents.jsonl` an earlier blit kept in the configuration directory is
  not read.

## ENVIRONMENT
- `STATE_DIRECTORY` — where the daemon keeps its state; see FILES.
- `XDG_CONFIG_HOME` — on Linux, the parent of the user configuration
  directory; see `blit(1)`, FILES.

## EXIT STATUS
The daemon runs until it is stopped. It exits 1 when it cannot start: a
configuration file that cannot be read or parsed, or holds a key or table
it does not know or a table of the wrong shape, a module path that does not exist, a bad `allowed_source_hosts` entry, an address it cannot listen
on. It exits 2 when its command line cannot be read.

## SECURITY
- Nothing is encrypted. File data, file names and requests cross the
  network as they are.
- There are no credentials. Anyone who can reach the daemon's port can
  list every module and its path, read every file served, and write to and
  remove from every module that is not read-only.
- `--bind 127.0.0.1` limits who can reach the client port, and the data
  port with it: each transfer's data port listens only on the address of
  this machine that the transfer's client reached, on a port the system
  picks, while that transfer runs. A data connection is accepted only with
  a random token the daemon gives that transfer's client. A daemon reached
  through a forwarder on its own machine needs `--force-grpc-data`: its
  data port is where the forwarder reached it, not where the client did.
- Delegation lets a client make this daemon connect to another machine;
  keep it off unless you need it, and list the sources you trust.
- Run daemons only on networks you trust, or behind a VPN or firewall
  rules that admit only the machines that should reach them.

## SEE ALSO
`blit(1)`
