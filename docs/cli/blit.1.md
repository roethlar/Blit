# BLIT(1) blit 1.0.0 Manual
% Blit v2 Team
% 2026-11-27

## NAME
blit – copy, mirror and move files between local paths and blit daemons

## SYNOPSIS
```
blit copy   [OPTIONS] SOURCE DESTINATION
blit mirror [OPTIONS] SOURCE DESTINATION
blit move   [OPTIONS] SOURCE DESTINATION
blit check  [OPTIONS] SOURCE DESTINATION
blit scan [--wait SECONDS] [--json]
blit list-modules [--json] HOST
blit ls [-a] [-l] [-h] [--json] TARGET
blit du [-a] [-s] [-d N] [-h] [--json] TARGET
blit df [-h] [-k] [--json] TARGET
blit rm [-r] [-f] [-y] [--json] TARGET...
blit find [--json] [-y] TARGET [EXPRESSION...]
blit completions shell SHELL
blit completions remote [--files] [--dirs] [--prefix PREFIX] TARGET
blit profile [--limit N] [--json]
blit diagnostics perf [--limit N] [--enable | --disable] [--clear] [--json]
blit diagnostics dump [--json] SOURCE DESTINATION
blit jobs list [--recent-limit N] [--json] [HOST]
blit jobs log [--json] [--role ROLE] HOST JOB_ID
blit jobs log [--json] JOB | FILE
blit jobs watch [--timeout-secs N] [--json] HOST TRANSFER_ID
blit jobs cancel [--json] HOST TRANSFER_ID
blit jobs save [--note TEXT] JOB_ID NAME
blit jobs note NAME [TEXT]
blit jobs export JOB | NAME FILE
blit jobs run NAME | FILE
blit jobs retry JOB | FILE
blit jobs delete NAME
blit help [COMMAND...]
blit --version
```

## DESCRIPTION
`blit` copies files. A source or a destination is a path on this machine or
a path on a machine that runs `blit-daemon(1)`. Both may be on daemons: then
the destination daemon fetches the files from the source daemon itself.

- `copy` sends the files of SOURCE to DESTINATION. It deletes nothing.
- `mirror` does what `copy` does, then deletes what the destination holds
  and the source does not. See FILTERS for what is in reach of the deletion.
- `move` does what `copy` does, then removes from SOURCE what it carried.
- `check` compares two trees, or a file and its copy, on this machine and
  changes nothing.
- `scan`, `list-modules`, `ls`, `du`, `df`, `rm` and `find` work on daemons
  and the files they hold.
- `jobs` lists, shows, keeps and runs again the transfers made here and on
  daemons. See JOBS.
- `completions`, `profile` and `diagnostics` are tools around the rest.

Run `blit COMMAND --help` for a command's options; `-h` prints a shorter
form. `blit help COMMAND` is the same as `blit COMMAND --help`.

## LOCATIONS
SOURCE and DESTINATION of `copy`, `mirror` and `move` take these forms:

| Form | Meaning |
|---|---|
| `./name`, `/abs/path`, `../up`, `~/x`, `dir/file` | A path on this machine. |
| `C:\path`, `C:/path`, `\\server\share` | A path on this machine (Windows). |
| `HOST:/MODULE/PATH` | PATH inside the module MODULE of the daemon on HOST. |
| `HOST:/MODULE/` | The top of that module. |
| `HOST://PATH` | PATH inside the daemon's default root. |
| `HOST:PORT:/MODULE/PATH`, `HOST:PORT://PATH` | The same, on another port than 9031. |
| `[IPV6]:/MODULE/PATH`, `[IPV6]:PORT:/MODULE/PATH` | An IPv6 address is written in brackets. |

The rules behind the table:

- A word that begins with `.`, `/`, `\` or `~`, or holds a `/` but no `:/`,
  is a local path.
- A bare word with no `/` at all (`backup`) is a HOST, not a local path.
  `blit copy src dst` is refused for that reason; write `./src` and `./dst`.
  The refusal says so when a file or folder of that name is here.
- `HOST:/MODULE` without the `/` after the module is refused: write
  `HOST:/MODULE/`.
- A HOST holds no `:` outside brackets. An IPv6 address written without
  them (`::1:/m/`, `::1:9031:/m/`), or a bare word shaped like one (`::1`,
  `::1:9031`), is refused before anything is dialled: which part would be
  the port cannot be told. A bare word of any other shape with colons in
  it (`a:b:c`) is a local path.
- A link-local address is written with its interface after a `%`, by name
  or by number: `[fe80::1%eth0]:/m/`, `[fe80::1%2]:9031:/m/`.
- A bare HOST, or `HOST:`, names no module and is refused as a source or a
  destination. `HOST:PORT:` with nothing after it is refused for what it
  does not name: write `HOST:PORT` for the daemon, `HOST:PORT:/MODULE/`
  for a module.
- A remote path uses `/`. `HOST:\module\path` is refused.
- `HOST:PORT//path` (two slashes, no colon) is a local path. `blit` warns
  that it looks like a daemon address; `HOST:PORT://path` is the root form.
- `~` is not expanded by `blit`; the shell expands it.

### The trailing slash
`copy`, `mirror` and `move` decide where the source goes by a slash at the
end of each argument, on every pair of local and remote ends:

| Invocation | Result |
|---|---|
| `blit copy ./src/ ./dst` | the contents of `src` go into `dst` |
| `blit copy ./src/. ./dst` | the same |
| `blit copy ./src ./dst/` | `dst/src/...` |
| `blit copy ./src ./dst`, `dst` an existing directory | `dst/src/...` |
| `blit copy ./src ./dst`, no `dst` | `dst` becomes the copy of `src` |
| `blit copy ./file.txt ./dst/` | `dst/file.txt` |
| `blit copy ./file.txt ./new.txt`, no `new.txt` | `new.txt` |
| `blit copy ./link ./dst/`, `link` a symbolic link | `dst/link`, the link itself |
| `blit copy ./link/ ./dst/` | what `link` points to, as `./src/` |

A `/` (or `/.`, or the source `.` alone) at the end of SOURCE means its
contents. Without one, the source's name is added to DESTINATION when
DESTINATION ends in `/` or is an existing local directory when the command
starts — every attempt `--retry` makes writes where the first did; otherwise
DESTINATION is the exact target. For a remote DESTINATION only the slash
counts: the daemon is not asked whether a directory is there. On Windows
`\` and `\.` count as a slash.

`move` removes what it carried from SOURCE as typed — the directory itself
included, also when SOURCE ends in `/`. A SOURCE that is itself a symbolic
link, typed with nothing after it, is that link: it is moved as the link
(from a Windows source, which sends no links yet, it is refused). Typed
with a `/` after it, it is refused before it asks, saves a job or copies
anything — whatever the link points to, on every route — and so are `..`,
a filesystem's root and — on
Linux — a SOURCE on this machine in a directory you may not write, whose
name the move could never remove. `.` — and a module's own
root, `HOST:/module/` — moves what is in it and leaves the directory.

A SOURCE that is itself a symbolic link, with nothing after it, is the link
itself — dangling or not, wherever it points, out of the tree too: it is
carried as a link (WHAT A TRANSFER CARRIES) and named at DESTINATION as a
file is. Nothing it points to is read. From a daemon it is read by its name
in the directory that holds it, never followed, also where it points out of
the module. With a `/` after it, SOURCE is what the link points to, as `cp`
and `rsync` read it — from a daemon only while that stays in the module.
Links are made on Linux only for now: on macOS, and to a Windows
destination, a SOURCE that is a link with nothing after it fails as a link
that did not land, exit status 2 — name what it points to instead. (From a
Windows source, which sends no links yet, SOURCE is what the link points to
either way.)

A SOURCE that is not there as it was typed — nothing at its name; typed with
a `/` after it, nothing or no directory where it leads — is refused before
anything is asked of a peer, on every route alike: `source 'link/': Not a
directory`, `source 'dangling/': No such file or directory`, exit status 1.

A source and destination that are the same path are refused, and so is a
destination that holds the source. `copy` and `mirror` into a directory
below the source are allowed and leave that directory out of the source;
`move` into one is refused.

## COMMANDS

### copy, mirror, move
```
blit copy   [OPTIONS] SOURCE DESTINATION
blit mirror [OPTIONS] SOURCE DESTINATION
blit move   [OPTIONS] SOURCE DESTINATION
```

SOURCE is a file, a directory, or a symbolic link (The trailing slash). The
options are listed under TRANSFER
OPTIONS. What is sent is decided as HOW A FILE IS JUDGED UP TO DATE says,
limited by FILTERS; WHAT A TRANSFER CARRIES says what arrives.

`mirror` asks before it deletes, unless `-y` or `--dry-run` is given. See
EXIT STATUS for how the question is answered.

`move` asks before it starts, unless `-y` is given. It sends every file
whatever the destination holds; with `--checksum` it leaves out the files
whose contents are already there. It removes anything from the source only when every
file landed; otherwise it keeps the whole source and fails. It then removes
what it carried and nothing else: each file while it is still the file
that was read, and each directory it carried — the empty ones too — once
it is empty, by a removal of itself alone; and each symbolic link it
carried, as the link itself, while it still holds the target that was
sent. A special file (a FIFO, a socket, a device) is not carried — nor,
from a Windows source, a link: each stays where it was, is named, and
makes the exit status 1, and so does the directory that holds one; so
does a file, link
or directory that changed or
arrived after the source was read, and a source that was itself replaced
by something else. Whatever became of its source, a move first prints the
summary of what it copied, as `copy` does — with `--json` the one document,
whose `left_at_source` lists what stayed there, each with its `path`, a
`kind` and its `reason` — and then names what stayed.

`move` refuses `--dry-run`, `--detach`, `--null`, `--ignore-existing`,
`--force`, `--ignore-times`, `--size-only`, `--ignore-case`, `--match-case`
and every filter option, naming the option. `--delete-scope` has no effect
on `copy` or `move`.

### check
`blit check [OPTIONS] SOURCE DESTINATION`

Compares two directory trees on this machine, or a file with a file or with
the directory it was copied into; a daemon path is not taken. A file given
with a directory is compared with the file of its name in it — where `copy`
puts it — with a `/` after the directory or none. A directory given with a
file is refused.
Nothing is changed and nothing is sent. It compares regular files, and
directories by their presence — the empty ones too: a directory a copy
would carry that the destination lacks is missing on the destination, and
one the destination has where the source has nothing is missing on the
source. Symbolic links are compared by the target each holds, never
followed: a link whose target differs is a difference (`link target
differs`), and one only one side has is missing on the other. A link named
as SOURCE with nothing after it is the link itself, as `copy` takes it —
compared by the target it holds; named with a `/` after it, it is what it
points to. Special
files are passed over, so two trees
that differ only in those are reported the same. A file at a path
where the other side has a directory is reported as a difference, `type
mismatch`, whichever side has which and with `--one-way` too; what the
directory holds is reported missing on the other side, file by file.

A file matches when its size is the same and its modification time is the
same, counted in whole seconds — the rule `copy` uses (HOW A FILE IS JUDGED
UP TO DATE). Another time, earlier or later, is reported as `mtime
differs`; a file whose time cannot be read is reported as an error.

A directory `check` cannot list, or an entry it cannot look at, on either
side, is reported as an error of that entry with the system's reason. What
lies under it is neither compared nor reported missing, and the rest is
compared; the summary then says the check is incomplete. With `--one-way`,
such a directory of the destination's is reported only when the source has
a file there.

- `-c`, `--checksum` — compare the contents of same-size files by BLAKE3
  hash instead of their times.
- `--one-way` — report only what the destination lacks or holds
  differently, not what it holds and the source does not.
- `--json` — print one JSON document: `matching`, `differing`,
  `missing_on_src`, `missing_on_dest`, `errors`.
- The filter options of FILTERS, with the same meaning as for `copy`.

### scan
`blit scan [--wait SECONDS] [--json]`

Lists the daemons that announce themselves on the local network by mDNS.

- `--wait SECONDS` — how long to listen (default 2).
- `--json` — print a JSON array.

### list-modules
`blit list-modules [--json] HOST`

Lists the modules of the daemon on HOST (`server` or `server:port`): each
module's name, `rw` or `ro`, and its path on the daemon. `--json` prints a
JSON array. `blit ls HOST` prints the same.

### ls, du, df, rm, find
`ls`, `du`, `df`, `rm` and `find` do on a daemon what the Unix commands of
those names do on a local disk. The daemon does the work, on its own disk,
in one request, so a tree on a network share is listed, measured, searched
or removed without a network filesystem's cost for every file.

Each takes the options listed under it and means by them what its namesake
means; what it prints is its namesake's. Any other option, test or
operator is refused by name before anything is asked of the daemon. The
reference is GNU coreutils and findutils under `C.UTF-8`, on every
platform; where a command differs from its namesake, its section says so.

For all five:

- The path is `HOST:/MODULE/PATH`, or `HOST://PATH` for a daemon's default
  root. It is read as typed: a `/` after it names the directory — what a
  symbolic link there points to — as it does to the Unix commands.
- Only `ls` takes a path on this machine; the other four refuse one.
- A symbolic link met below the path is an entry of its own and is never
  followed.
- On a daemon (Linux and macOS), `ls`, `find` and `du` reach the path
  once, beneath the module's directory, and read the place they reached:
  what is put at the path afterwards is not read.
- A name that is not valid UTF-8 is printed, matched and removed as the
  bytes it is, and what these commands print is a path they take.
- What could not be read is reported on standard error in the namesake's
  words, and the rest of the answer is still given.
- The CLI and the daemon must be the same blit release: a daemon of
  another protocol contract refuses the request.
- `--json` prints one JSON document in place of the lines; a name that is
  not valid UTF-8 has its bytes beside its text (`raw`).
- `-h` is the namesake's `-h` where it has one (`ls`, `du`, `df`). Help is
  `--help`.

#### ls
`blit ls [-a] [-l] [-h] [--json] TARGET`

Names, one per line and nothing else, sorted as `ls` sorts them (`A`, `a`,
`b`); names that begin with `.` are hidden. A path that is no directory is
one line: the path as typed. A symbolic link to a directory is listed
into, unless `-l` is given; with a `/` after it, it is the directory
either way.

- `-a`, `--all` — show names that begin with `.`, and `.` and `..`.
- `-l` — the long form: a `total` line (the entries' allocated space in 1K
  blocks), then for each entry the letter of what it is (`-` a file, `d` a
  directory, `l` a symbolic link, `p`, `s`, `c`, `b` as in `ls`), its
  size, when it was last written (`Nov 20 10:43`; `Jan  2  2025` for a
  time more than half a year past or still to come; this machine's time
  zone) and its name — a link with ` -> ` and where it points.
- `-h`, `--human-readable` — with `-l`, sizes in powers of 1024.

Unlike `ls`: one path to a command; one name to a line always, with no
columns and no quoting on a terminal; `-l` has no permission, link-count,
owner or group columns — a listing does not carry them; a module's `..` is
the module; a path that is a symbolic link out of its module is refused.
TARGET may be a path on this machine, written as a path (`./dir`); a bare
word is a host, whose modules are listed. `blit list` is another name for
`blit ls`.

#### du
`blit du [-a] [-s] [-d N] [-h] [--json] TARGET`

One line for each directory, an entry after everything below it and the
path given last: `SIZE<TAB>PATH`, each path beginning with the path as
typed, sizes in 1K blocks of allocated space. A file with several hard
links is counted once. A file given as the path prints its own line.

- `-a`, `--all` — a line for every file as well.
- `-s`, `--summarize` — the total for the path given, alone.
- `-d N`, `--max-depth N` — lines only for entries at most N levels
  below the path given; the totals count everything.
- `-h`, `--human-readable` — sizes in powers of 1024 (`4.0K`, `12M`).

Unlike `du`: one path to a command; a daemon on Windows counts a file's
length rounded up to 1K, where Unix counts the blocks allocated to it.

#### df
`blit df [-h] [-k] [--json] TARGET`

The filesystem that holds the path, as `df -k` prints it: the header
`Filesystem 1K-blocks Used Available Use%`, then one line with the path
as typed in the first column. A path on another mount than its module
reports that mount.

- `-h`, `--human-readable` — sizes in powers of 1024.
- `-k` — sizes in 1K blocks (the default).

Unlike `df`: one path to a command; the first column is the path asked
about, not a device's name, and there is no `Mounted on` column.

#### rm
`blit rm [-r] [-f] [-y] [--json] TARGET...`

Removes each path, one request to each daemon named. Nothing is printed
when everything went; each entry that could not be removed is reported as
`rm` reports it, and the other paths are still processed. A symbolic link
is treated as `rm` treats it: named plainly, or met inside a tree, it is
removed as the link; on the way to a path, or typed with a `/` after it,
it is followed. A wildcard in a path is not expanded: it is a name.

- `-r`, `-R`, `--recursive` — remove directories and what is in them. A
  directory without it is refused (`Is a directory`).
- `-f`, `--force` — a path that is not there is no error; never ask.
- `-y`, `--yes` — do not ask.

Unlike `rm`: **it asks once, before anything is removed**, as `mirror` and
`move` do, naming the paths; `-y` or `-f` skips the question. A module
itself — also when a link leads to it — and anything in a read-only
module, is refused. And no link is followed out of its module: such a path
is refused. If the module's directory, or one above it, has been replaced
by a symbolic link since the daemon started, every path is refused and
nothing is removed. On a Windows daemon a link typed with a `/` after it is not
removed through, and one named plainly that leads out of the module is
refused.

#### find
`blit find [--json] [-y] TARGET [EXPRESSION...]`

One path to a line, each beginning with the path as typed, for every
entry all the tests given hold for — the path itself included, a
directory before what is in it.

- `-name PATTERN` — the entry's own name fits the pattern: `*`, `?`,
  `[...]` (ranges, `!` or `^` to negate, `[:alpha:]`-style classes) and
  `\` for the next character as itself. A leading `.` is matched like any
  character. Quote the pattern from the shell.
- `-iname PATTERN` — the same, ignoring case as `find` does.
- `-type f|d|l` — a regular file, a directory, a symbolic link.
- `-maxdepth N` — enter nothing more than N levels below the path.
- `-size [+|-]N[c|k|M|G]` — the entry's size, in units rounded UP,
  against N: 512-byte blocks with no letter, bytes with `c`, then kibi-,
  mebi- and gibibytes. `+N` is more than N, `-N` less.
- `-mtime [+|-]N` — whole 24-hour periods since the entry was last
  written, any part of one dropped, by the daemon's clock.
- `-delete` — REMOVE every entry the tests hold for, and print nothing
  but what could not be removed: what is in a directory before the
  directory, a directory only when that leaves it empty (`cannot delete
  ‘PATH’: Directory not empty`), going on past what will not go. It must
  be the last word: in `find` a test written after it does not limit it,
  so anything after it is refused. The same expression without `-delete`
  lists what it would try to remove.
- `-y`, `--yes` — do not ask before `-delete`.

Unlike `find`: one path to a command; no operators (`-o`, `!`,
parentheses) and no other test or action — every test given must hold.
`-delete` **asks once before anything is removed**; it is refused in a
read-only module and never removes a module itself. A link on the way to
PATH, and PATH itself when it is a link typed with a `/` after it, is
followed as `find` follows it — but never out of the module, which is
refused. PATH named plainly is the entry itself: a link is listed, and
removed by `-delete`, as the link, wherever it points. A Windows daemon
refuses `-delete` of a PATH reached through a link, removes nothing
through one typed with a `/` after it, and refuses a PATH that is a link
out of the module. Stopping the command stops the removal on the daemon; what
had gone by then is gone.

### completions
`blit completions shell SHELL`

Writes a shell-completion script to standard output. SHELL is `bash`,
`elvish`, `fish`, `powershell` or `zsh`. For example:

```
blit completions shell bash > ~/.local/share/bash-completion/completions/blit
blit completions shell zsh  > "${fpath[1]}/_blit"
blit completions shell fish > ~/.config/fish/completions/blit.fish
```

`blit completions remote [--files] [--dirs] [--prefix PREFIX] TARGET`

Prints the entries of the daemon directory TARGET (`server:/module/` or a
directory below it), one per line, directories with a `/` after them. The
generated scripts use it to complete `server:/module/<TAB>`.

- `--files` — only files.
- `--dirs` — only directories.
- `--prefix PREFIX` — only entries whose names begin with PREFIX. TARGET
  itself must name a directory.

### profile
`blit profile [--limit N] [--json]`

Prints the performance history kept on this machine (`perf_local.jsonl`):
whether it is being recorded, and the runs per route. It reads no network.

- `--limit N` — the most recent N records (default 50).
- `--json` — print one JSON document.

### diagnostics
`blit diagnostics perf [--limit N] [--enable | --disable] [--clear] [--json]`

Shows the performance history and turns its recording on or off.

- `--limit N` — the most recent N records (default 50; 0 for all).
- `--enable`, `--disable` — record, or stop recording, from now on. The
  choice is kept in `settings.json`.
- `--clear` — remove the history file.
- `--json` — print one JSON document.

`blit diagnostics dump [--json] SOURCE DESTINATION`

Prints what `blit` sees for a SOURCE and DESTINATION written as for `copy`,
and transfers nothing: how each is read (local path, or host, port, module
and path), whether a local one exists, its filesystem and free space, where
the trailing-slash rule puts the source, and whether two local paths are on
one device. Attach it to a bug report. `--json` prints it as JSON.

### jobs
The `jobs` commands are described under JOBS.

### help
`blit help [COMMAND...]` prints the help of `blit`, or of a command:
`blit help jobs log`.

## TRANSFER OPTIONS
The options of `copy`, `mirror` and `move`. Options another section
describes are named here and described there.

- `--dry-run` — compare and report what would be copied and deleted, and
  change nothing. Between two local paths only; refused with a daemon at
  either end. `mirror` asks nothing under it. A name it can see is
  another name's file at the destination is reported as a run reports
  it, exit 2, and what a `mirror` would keep is said. Where nothing
  stands yet it cannot see that two names will be one file: when it would
  make two names — files or links — that differ only in case, it says once
  that only a run
  finds such a clash.
- `-v`, `--verbose` — say more, on standard error: the run ID first (see
  JOBS), then each file as it lands (as it is sent, on a push; a source
  that is one file by its own name; none between two daemons), then
  planning detail.
- `-p`, `--progress` — show progress while the transfer runs. It is on by
  itself when standard output is a terminal and `--json` is not given. On
  a terminal it is one line on standard error, redrawn in place, fitted to
  the terminal's width and gone when the run ends; where standard error
  is not a terminal, or under `TERM=dumb`, it is plain lines, at most one
  a second. A push says `sending` and counts what it has sent; every
  other route says `copying` and counts what has landed. A copy in which
  nothing has moved for five seconds says once that it has stalled, and
  once more when it moves again.
- `-y`, `--yes` — do not ask before deleting (`mirror`) or before moving
  (`move`).
- `--json` — print the summary on standard output as one JSON object. With
  `-p`, progress goes to standard error as JSON lines, each one event:
  `manifest` (`total_files`) before the first file moves; `progress`
  (`files`, `total_files`, `bytes_copied`, `avg_bytes_sec`,
  `current_bytes_sec`, and `counted`: `sent` on a push, `landed`
  elsewhere) each second; `file_complete` (`path`, and `size`,
  the file's own) as a file lands — none between two daemons; `final`
  (`files_transferred`, `total_bytes`, `avg_bytes_sec`, `counted`) once
  for each pass, never for a `move`. In `failures`, `clashes` and `file_complete`,
  a name that is not valid UTF-8 has its bytes (`bytes`, an array) beside
  its text.
- `--detach` — hand a transfer between two daemons to the destination
  daemon and return once it has started. It prints the daemon's transfer ID
  and the `blit jobs cancel` and `blit jobs list` commands for it; the
  daemon finishes the job without `blit`. Refused when either end is local,
  and by `move`. Retry passes do not apply to a detached job; `blit` says
  so unless `--retries 0` is given.

Comparison — see HOW A FILE IS JUDGED UP TO DATE:
`-c`, `--checksum`; `--size-only`; `--ignore-times`; `--ignore-existing`;
`--force`.

- `--delete-scope SCOPE` — what `mirror` may delete: `subset` (the
  default) or `all`. See FILTERS.

Reliability — see HOW A FILE IS JUDGED UP TO DATE: `--resume`;
`-R`, `--retries N`; `-W`, `--retry-wait SECONDS`; `--retry N`;
`--wait SECS`.

- `--drop-windows-metadata` — discard Windows file attributes and named
  data streams. Without it, `blit` refuses to copy them to a destination
  that cannot keep them. With it, `blit` warns that they are lost.

Filtering — see FILTERS: `--exclude PATTERN`, `--include PATTERN`,
`--match-case`, `--ignore-case`, `--exclude-from FILE`,
`--include-from FILE`, `--files-from FILE`, `--min-size SIZE`,
`--max-size SIZE`, `--min-age DURATION`, `--max-age DURATION`.

Jobs — see JOBS: `--save NAME`, `--note TEXT`, `--export FILE`, `--now` (with
`--files-from`: run the job the list is saved as at once).

Performance and debugging:

- `--force-grpc` — send file data over the daemon's control connection
  instead of a separate TCP data connection. The summary then says
  `[gRPC fallback]`.
- `--null` — read and prepare everything, and write nothing: a benchmark of
  the reading side. `copy` between two local paths only; `mirror`, `move`
  and any daemon end refuse it.

## FILTERS
`copy`, `mirror` and `check` take these options. `move` refuses every one
of them, because its source removal would remove the files a filter left
behind. `--exclude`, `--include`, `--exclude-from` and `--include-from` may
be given more than once; the others once.

- `--exclude PATTERN` — leave out what PATTERN names.
- `--include PATTERN` — take only files that PATTERN names.
- `--exclude-from FILE`, `--include-from FILE` — read patterns from FILE.
- `--ignore-case` — read every pattern of the run ignoring capital
  letters.
- `--match-case` — read every pattern exactly as typed. This is the
  default; saying it only silences the note below. The two cannot be given
  together.
- `--files-from FILE` — save a job of what FILE lists: `copy` copies nothing
  until the job is run (`blit jobs run NAME`), or with `--now`; `check`
  compares what it lists. See A LIST OF FILES. `mirror` and `move` refuse it; so does a daemon at either end, for
  now.
- `--min-size SIZE`, `--max-size SIZE` — take only files of at least, at
  most, SIZE.
- `--min-age DURATION`, `--max-age DURATION` — take only files last
  modified at least, at most, DURATION ago.

### The order
A list (`--files-from`) decides what a job holds; the other filters then
apply to what it holds, as to any run — a listed file too. A file is taken
when it
fits an `--include` (if any is given), fits no `--exclude`, and its size
and age are within the limits. A directory an `--exclude` names is not
read at all. `--include`, sizes and ages apply to files; every directory
not excluded is walked. A directory is carried when something carried lies
beneath it, or when it is empty and no `--exclude` names it; one the
filter leaves nothing of is not made.

### Patterns
A pattern is a glob. It is matched against an entry's name and against its
path below the source, written with `/` between the names on every system.

- `*` matches any run of characters, `/` included: `a/*.txt` names
  `a/x.txt` and also `a/b/x.txt`.
- `**` matches any number of directories.
- `?` matches one byte. `[abc]`, `[a-z]`, `[!abc]` and `[^abc]` match one
  byte from, or not from, the class. A letter beyond ASCII is more than one
  byte: `?.txt` does not name `é.txt`, and a class holding such a letter is
  refused, with the spelling to use instead (`{a,é}.txt` for `[aé].txt`).
- `{a,b}` matches either alternative.
- `\` makes the next character plain: `st\*r.txt` names `st*r.txt`; so does
  `st[*]r.txt`. On Windows `\` separates names instead.
- A pattern matches exactly as typed: `*cache` names `cache` and not
  `Cache`, on every system. `--ignore-case` changes that for every pattern
  of the run. When a pattern holds a letter and neither case option is
  given, `blit` prints one line saying so — `patterns match exactly as
  typed; capital letters matter (--ignore-case ignores them)` — on `copy`
  as a note, on `mirror` in its question when it asks one; `-y` silences
  it too.
- A pattern that is not a valid glob is refused before anything is done.

`blit` patterns are not rsync filter rules: there is no `+`/`-` prefix, and
a leading `/` is an absolute path (below), not the top of the source.

### --exclude
- A pattern without `/` names every entry of that name, at any depth. A
  directory it names is left out with everything in it: `--exclude cache`
  leaves out `cache/` and `a/cache/`.
- A pattern with a `/` is a path below the source: `--exclude a/cache`
  leaves out `a/cache` and what is in it, not `cache`.
- `./` at the start anchors a pattern to the top of the source:
  `--exclude ./cache` leaves out `cache` and not `a/cache`.
- A `/` at the end changes nothing: `cache/` is `cache`.
- An absolute path inside a local source is read as the path below the
  source. An absolute path outside it, or any absolute path when the source
  is on a daemon, matches nothing: `blit` says so and goes on.

### --include
When any `--include` is given, a file is taken only when its name or its
path below the source fits one of them; `--include '*.log'` takes every
`.log` file at any depth. `--exclude` still applies to what an include
takes.

### Pattern files
`--exclude-from FILE` and `--include-from FILE` add the patterns of FILE to
those typed. A pattern file is UTF-8 text with one pattern per line.
Spaces at the start and end of a line are dropped; blank lines and lines
that begin with `#` are skipped. Write `[ ]` for a space wanted at an edge.
A line that reads as an rsync rule (`- name`, `+ name`, `!`) is refused,
with the spelling that names an entry really called that. A file that
cannot be read stops the command.

### --files-from
A list saves a job and copies nothing until the job is run — or at once,
with `--now`. See A LIST OF FILES.

### Sizes and ages
SIZE is a number of bytes, with an optional fraction and suffix: `K`, `M`,
`G`, `T` for powers of 1000, `Ki`, `Mi`, `Gi`, `Ti` for powers of 1024
(`100K` is 100000 bytes, `3Ki` is 3072). The suffix is upper case: `3k` is
refused. Both limits include their own value.

DURATION is a number followed by `s`, `m`, `h`, `d` or `w` (seconds,
minutes, hours, days, weeks), or several of them together (`1h30m`); a
bare number is seconds. Zero is refused. Ages are counted from the moment
the command starts. A file whose time lies in the future passes both age
limits.

### What mirror deletes
`--delete-scope subset` (the default) applies the run's filter to the
destination too. A destination entry is deleted only when the filter would
take it and the source does not have it. So, under subset, an entry an
`--exclude` names, a file no `--include` fits, and a file outside the size
or age limits (judged by the destination file's own size and time) are
kept.

`--delete-scope all` deletes every destination entry that the filtered
source does not hold, including the ones the filter left out. When a
filter is given, `mirror`'s question says so.

Each entry is deleted by its name in the directory that holds it, never
through a symbolic link: if a directory on the way to it has become a
link since the destination was read, the deleting stops there with an
error, and nothing the link points to is touched. The deleting starts
from the destination's directory as the run took hold of it — on a daemon,
where the request was found to name it — never from its path again: if
that path has been given to another directory or to a link since,
`mirror` deletes nothing and ends with an error. What is to be deleted is
found by reading that same directory, by name in each directory below it
and never through a symbolic link — and so is what is kept: the spelling
a disk that ignores case gives an excluded name (`Cache` for `--exclude
cache`), and whether a directory holds something the filter leaves out.
(On Windows an entry is still found, checked and deleted by its path.)

On a Linux destination `mirror` removes a symbolic link the source has
nothing at, as the link itself — what it points to is not touched — and a
directory left holding nothing goes with it. Where the run wrote or accepted
something through a destination link — the source has a file or a directory
at the link's name — `mirror` keeps the link, and every link and directory
on the way from it to that place (`report -> middle -> backing` keeps
`middle` and `backing`; an empty `album/` accepted through `album ->
storage` keeps `storage`). On a Windows or macOS destination the
destination's links are passed over and kept, as before.

`mirror` does not take `--files-from`: a list chooses files, and a mirror
would delete what it does not name. It is refused before anything is read
or changed, under either scope, with or without `-y`; so is a saved job
that holds a `mirror` and a list — of an earlier blit's, or edited by hand.
Use `copy --files-from` to save a job that copies the listed files.

What stands at the destination at the name of an entry the source does not
carry (a FIFO, a socket, a device; from a Windows source, a link) is never
deleted by `mirror`,
under either delete scope: whatever it is — a file, a link, a directory with
everything in it — and every directory on the way to it. A disk that ignores
case may hold the name in another spelling (`fifo` for the source's `Fifo`):
that entry is the name's, and is kept. An entry the filters leave out is
kept or removed as its scope says.

A destination directory is kept where the source has a directory at its
path: one it carries, the empty ones too, and one it has and does not carry
— one the filter leaves nothing of, one that holds only what is not carried.
Such a directory is not made, not counted and said nothing of, but its
counterpart is not removed for being empty; what is in it is judged by the
delete scope as anything is (under `--include '*.jpg'`, a destination
`photos/old.jpg` the source lacks goes, and `photos/` stays). One the source
has nothing at is deleted with everything in it, unless something in it is
kept.

`mirror` deletes nothing when the source could not be read completely (a
directory it was refused): it copies what it could read, names what it
could not, and exits 2. It never deletes a file that was not sent because
of a failure, nor a directory that holds one; and when more files failed
than the run can name, it deletes nothing.

A SOURCE that is one file, or one symbolic link, has nothing below it:
`mirror` makes that one entry and removes nothing — and nothing through a
link standing at the destination's name.

## A LIST OF FILES
A list saves a job and copies nothing until it is run — with `--now`, at
once.

`blit copy --files-from LIST SRC DST` reads LIST once, looks every line up
in SRC, on this machine, saves a job of what it found and copies nothing. It
says, in this order, what the list became; that the job was saved — `Saved
as job NAME. Nothing has been copied yet.`; and what to do next — `Run it:
blit jobs run NAME` and `Saved jobs: blit jobs list`. `blit jobs run NAME`
copies it, also after LIST is gone. `-v` names each file and link entry, and
the lines that were duplicates or inside a listed folder. `--json` gives the
same as fields. Each skipped line is there with its number, its text and the
kind of its reason (`names_nothing`, `outside_the_source`,
`climbs_above_the_source`, `inside_the_destination`, `not_carried`,
`not_one_entry`, `through_a_link`, `not_looked_at`); the list of skipped
lines keeps the first 1000 and says when it was cut (`skipped_cut`); a
source that is one entry and no folder is said (`source_is_one`: `file` or
`link`).

The job's name is the one `--save NAME` gives — the job of that name stays
as it was until every line is accounted for, and is then replaced — or the
verb and the local time it was saved, `copy_2026-11-27_15-22-08`, with `_2`
after it if that is taken. `--note TEXT` gives it a note.

With `--now` the job runs at once: `Saved as job NAME. Running it now:`,
then the transfer's own report. If a line was skipped, blit asks first — `23
lines did not match. Show list (l), Abort (A), or Continue (y)`: `l` shows
the skipped lines and asks again, `y` runs what resolved, anything else
leaves the job saved and not run (`Saved as job NAME. Not run.`); `-y` runs
without asking; with nobody to answer, the job is saved, not run, and the
command fails (exit status 1) naming `-y`. `--json` prints one document:
run, the run's own with `list` and `job` inside it; not run, the list's and
the job's (`job.ran` says which).

What a line is:

- A list is text: UTF-8, or UTF-16 or UTF-8 saved with a byte-order mark
  (Windows PowerShell 5.1's `>`). Anything else — bytes that are not text, a
  NUL — refuses the whole list: nothing is saved, and blit says how to save
  it.
- One path to a line, exactly as written, spaces included. A line starting
  with `#` is a comment (name a file that starts with `#` as `./#name`); an
  empty line is passed over. A name that holds a line break cannot be
  listed.
- A path relative to the source, or a full path that lies inside it, in this
  machine's own syntax. `.`, or the source's own path, is the whole source.
  Where the source is one file, or a link typed with nothing after its name
  (the link itself, as WHAT A TRANSFER CARRIES says), only the line naming
  it — its name, `.`, or its full path — is an entry; typed `link/`, the
  source is what the link points to, and its lines are looked up there.

What it becomes:

- A file; a folder — the folder and everything in it, as it stands when the
  job runs (a line inside a listed folder is part of it, whichever comes
  first: listing `Photos` and `Photos/pic.jpg`, `pic2.jpg` in `Photos` is
  copied too); a symbolic link (Linux, macOS) — the link itself.
- Two lines that are one entry are one. An entry is kept under the name the
  source's folder stores for it: `REPORT` and `Report` where the source
  ignores case are one entry, saved as the folder spells it; two hard-linked
  names are two.
- Skipped, each with its line number and why, and the exit status is 2: a
  line that names nothing in the source; one that lies outside it (a full
  path outside it, or a Windows path with no drive); one that climbs above
  it with `..`; one inside the destination (a job never reads what it
  writes); one whose path goes through a symbolic link (nothing is read
  through one); one naming a FIFO, a socket or a device (and on Windows a
  link), which no transfer carries; one that cannot be told to be one
  directory entry.

When the job runs:

- The entries are the manifest: nothing else of the source is looked at, and
  only listed folders are walked.
- Each entry is reached beneath the source's root, a name at a time, never
  through a link, and taken only as what it was: one gone since, one that is
  no longer that (a folder where a file was, a file where a folder was, a
  link where either was), or one with a link now on its way, is skipped and
  said by its number, the rest is copied, and the exit status is 2.
- The job's other options apply to its entries as to any run: a filter
  leaves out what it would leave out of any run, a listed file too; a job
  saved with `--dry-run` runs as a dry run.
- `blit jobs retry` of its run sends exactly the files that failed — one
  file of a listed folder, not the folder — and deletes nothing, whatever a
  filter says of them by then. `--retry` runs the saved selection again, the
  folders walked again, writing where the first attempt settled.

`blit check --files-from LIST SRC DST` resolves LIST by the same rules and
compares the entries it resolved to; it says the skipped lines the same way,
and the exit status is 2 where any was skipped. It saves no job and asks
nothing.

For now a list is taken between two local paths only: `copy --files-from`
with a daemon at either end is refused before anything is read or saved.
`mirror` and `move` take no list.

A job saved with a list by an earlier blit — which kept the list's lines —
is refused when it is run, nothing changed: give the list to the command
again.

## HOW A FILE IS JUDGED UP TO DATE
A source file is sent when the destination has no file of its name. When
it has one, the default is:

1. The sizes differ: the file is sent.
2. The sizes are the same and the modification times differ, counting
   whole seconds: the file is sent — whether the destination's is the
   older or the newer. The source is what the destination is to hold.
3. Otherwise the file is not sent, and neither file is read.

So a file changed within the same second, to the same size, is left alone
whatever its contents; use `--checksum` when that matters. A destination
filesystem that keeps coarser times than the source (FAT keeps even
seconds) has such files sent again on every run; use `--size-only` there.
A source file whose modification time cannot be read is not sent: when the
filters select it, it is reported with the run's failures; when they leave
it out, it is passed over like any other (an age limit needs the time, so
such a file is reported). When the destination's file is of the
source's size and ITS modification time cannot be read, the two cannot be
compared: the file is not sent, the destination's is left as it is, and
it is reported with the run's failures.

- `-c`, `--checksum` — for files of the same size, compare their contents
  (BLAKE3 hashes) and send those that differ, whatever their times. A file
  whose contents already match is not sent, and its time is not changed. A
  daemon started with `--no-server-checksums` refuses it.
- `--size-only` — send a file only when the sizes differ.
- `--ignore-times` — send every file.
- `--force` — send every file. It has the effect of `--ignore-times`.
- `--ignore-existing` — never send a file the destination already has, in
  any state; send only new files.

`--checksum` and `--size-only` cannot be given together, nor
`--ignore-times` with either of them, nor `--ignore-existing` with
`--force`. Of the other combinations, the first of `--ignore-times`,
`--force`, `--size-only`, `--checksum` decides; `--ignore-existing` comes
before all of them.

`move` sends every file; with `--checksum` it leaves out files whose
contents match.

### Partial files and retries
- `--resume` — when a file is sent and a copy of it, or part of one, is
  at the destination, compare the two in 1 MiB blocks — by hash between
  two machines, by the bytes between local paths — a window at a time: 16
  blocks, then twice as many after each window that matched, up to 1024.
  Where fewer than half of a window's blocks match, what stands there is
  taken not to be this file: the comparing stops and the rest is sent
  whole, as a copy without `--resume` sends it, so a resume sends no more
  than starting over. (A file whose beginning differs and whose rest
  matches is therefore sent whole.) Of what was compared, only the blocks
  that differ are written. What a resume wrote is flushed to disk before
  the file is called finished, which a copy without `--resume` does not
  wait for: where a resume writes much, it takes longer than starting
  over by that flush. A file left by an unfinished resume is compared
  only as far as it was written (Linux). Between local paths on Linux a
  resume is first a clone where the filesystem makes one (Btrfs, XFS):
  nothing is copied. A write that
  fails, is cut off or is cancelled leaves its incomplete copy in place,
  one byte longer than its source, for the next `--resume` run, which
  sends only what is missing (not under `--ignore-existing`; and small
  files sent batched together start again).
  It works between local paths, to and from a daemon, and between
  daemons. On Linux and macOS, with `--resume` a destination
  file that has a second name (a hard link) is not written through: it is
  replaced by a fresh file, whatever its size, and the other name keeps
  its contents. On Windows it is written through.
- `-R`, `--retries N` — after the main pass, send again the files that
  failed — locked, gone, changed while read, refused at the destination —
  pass after pass, until a pass has no failure or N passes have run
  (default 1; 0 for none). A retry pass deletes nothing. The files still
  failing are listed at the end; when more failed than are listed, the
  list names the command that lists them all: `blit jobs log RUN_ID`, or
  `blit jobs log HOST RUN_ID` when the destination is a daemon.
- `-W`, `--retry-wait SECONDS` — wait before each retry pass (default 30).
  As a wait begins the run says how many files it will try again, and in
  how long. Ctrl-C during the passes or the waits ends the command at once; see EXIT
  STATUS.
- `--retry N` — run the whole transfer again, up to N times, after a
  network failure such as a dropped connection or a stall (default 0).
  A stall is a connection on which `blit` is owed data and none arrives
  for 30 seconds — on either way of carrying the data, at either end; the
  start of a transfer is owed at once, and a slow link is not a stall. A
  connection that goes silent where nothing is owed (the other end busy
  deleting, say, or a push whose daemon has stopped reading) is given up
  when the other end stops answering, after about two minutes.
  Each run compares again, so files already complete are not sent again;
  with `--resume`, partial files continue. A daemon that refuses the
  connection, resets or closes it, or cannot be reached is tried again
  like any other network failure, whether blit was sending or receiving
  when the connection was lost; a name that does not resolve is not, and neither
  is a refusal the daemon meant (an unknown or read-only module, another
  version). Between two daemons the same holds for this command's own
  connection to the destination daemon — refused, reset, or lost before or
  during the transfer (a `--detach`ed transfer whose connection is lost is
  not tried again: it may be running) — and for the destination
  daemon's own connection to the source: a source it cannot reach, or
  whose connection is refused, reset, closed or lost, is tried again; a
  source it does not allow is not. One loss is not tried again yet: a
  connection cut in the middle of a message.
- `--wait SECS` — wait between those runs (default 5).

## WHAT A TRANSFER CARRIES
Between two local paths, to a daemon and from one:

- A regular file arrives with its contents, its modification time and its
  permission bits. Between two local paths the time is exact; through a
  daemon it is kept to whole seconds.
- Every directory is carried, the empty ones too — under a filter, those
  it selects (FILTERS). A directory's own permissions and times are not
  carried. The summary says how many were made beside the files copied
  (`Directories made: N`; `directories_made` with `--json`) — the missing
  directories above the destination among them, on every route — a dry
  run how many it would make, and `blit jobs` shows it for a run that made
  any. A destination whose directory cannot be made — a file stands on
  the way, or the place is not writable — ends the run, exit 1, and is
  said as such: `the destination's directory dst/afile/sub cannot be made:
  Not a directory`, on every route; where one directory below it cannot
  be made, the files in it fail alone, in the same words. A
  source that is an empty directory makes its destination, and the
  summary says the source is empty.
- A directory where the destination has a file, or a file where it has a
  directory, is not replaced: that entry fails, is named, and the exit
  status is 2 — under `copy` and `mirror` alike, with `--ignore-existing`
  too; what stands there is not deleted. A retry makes a directory that
  failed once nothing stands in its way. The list of what did not land
  counts files and directories apart — `1 file(s) and 1 directory did not
  land at the destination:` — and says `(directory)` after a directory's
  name; where the run cannot tell which of them are directories (more
  failed than it can name) it says entries.
- A symbolic link below the source is carried as the link it is: made again
  at the destination holding the same target, byte for byte — a link to a
  file, to a directory, out of the tree, or to nothing — and never followed:
  nothing it points to is listed, copied or entered. It is taken or left by
  its name as a file is (a size or age limit takes none of them, and
  `--checksum` hashes none), a directory that holds only a link is carried,
  and a list's line (`--files-from`) that names a link makes it an entry of
  its own: the link. A link is made once every file of the run has landed,
  in the directory that holds it, so nothing of the run is written through a
  link the run carries. One already there holding the same target is up to
  date. What stands at a link's name decides: a link holding another target,
  or a file, is replaced by the link — in place: it is removed and the link
  made at once, in the directory that holds it and only while it is still
  what the run found there; a run cut between the two leaves the name empty,
  says so, and the next run makes the link. No file is removed for a link on
  a filesystem blit knows to make none (FAT, exFAT): it asks what the
  filesystem is before it removes one, and there that link fails and the
  file stays. On another filesystem that makes none, the first such file is
  removed before blit can know: it says so, removes no other, and the exit
  status is 2. A directory is never replaced: that link fails, is named, and
  the exit status is 2, under `copy` and `mirror` alike and with
  `--ignore-existing` too, and the directory stays with all it holds.
  `--ignore-existing` keeps anything else that stands there. A file `a` and
  a link `A` on a disk that ignores case are one name there: one is made,
  the other is said as two names that are one, and neither is made over or
  written through the other. Links made are counted: `Links made: 3` after
  the summary, `links_made` with `--json`, in the run's record and `blit
  jobs`, and in a daemon's record of its job; a dry run says how many it
  would make. Links are made on Linux destinations only for now. A Windows
  or macOS destination makes none and says each (`links are not carried to
  this system yet`), as does a filesystem that makes no links: each is a
  link that did not land — named, with `(link)` after its name — everything
  else is copied, and the exit status is 2. A Windows source does not send
  its links yet: there a link is not carried, as the next entry says. A
  source that is itself a link, named with nothing after it, is carried so
  too — the link itself, the run's one entry, made at the destination's name
  for it; named with a `/` after it, what it points to is the source (The
  trailing slash).
- What is neither a file, a directory nor a link that is carried is not
  carried: a FIFO, a socket, a device — and, from a Windows source, a
  symbolic link (neither the link nor what it points to) or a junction,
  which is read as a link. Each one the filters take by its name is counted by what it is and
  said after the summary — `Not carried: 3 (1 link, 1 FIFO, 1 socket)` — and
  with `-v` each is named on a line of its own, with what it is; past 64
  names the list says how many more there are and the command that lists
  them all (the log of the run names every one). `--json` gives
  `not_carried`: its `total`, the count of each kind (`by_kind`: `link`,
  `fifo`, `socket`, `char_device`, `block_device`, `other`), the names it
  carries (`entries`, each with its `kind`, and `bytes` for a name that is
  not text) and whether that list was cut (`truncated`). The exit status is
  2, on every route; a dry run says the same. The run's record tells the run
  as its exit status does: `failed`, with what was not carried as its detail
  (`not carried: 3 (1 link, 1 FIFO, 1 socket)`, after the failed files where
  files failed too), the counts beside it; `blit jobs` shows it so, and a
  daemon's record of its job (`FAILED: not carried: …`). A size or age limit
  takes none of these entries: only the filters that read a name do. A
  directory that holds only what is not carried is not made. (A source that
  is itself such an entry is passed over as before: the source is said to be
  empty.)
- A file is read from where the source was found to hold it. A file, or a
  directory on the way to it, that is replaced by a symbolic link while
  the run is reading is not read through: that file fails, by its name,
  every other file is copied, and the exit status is 2. (On Windows a
  file is still read by its path.)
- The source is walked the same way: each directory below it is entered by
  its name in the directory that holds it, never through a symbolic link.
  A directory replaced by a symbolic link before the walk comes to it is
  the link it has become: it is not entered, nothing below what it points
  to is listed or copied, and it is carried as any link is (from a Windows
  source: counted and said as a link not carried, exit status 2). One
  replaced and put back before the walk could read it is a directory that
  could not be read. `check` walks its two trees so. (On Windows the
  source is still walked by its path.)
- `move` leaves at its source what it did not carry — special files (and,
  from a Windows source, links), and the directories that hold one, and a
  link that holds another target than the one that was sent — names each, and
  exits 1, as before; its summary of what it copied says what was not
  carried, as `copy`'s does. An empty directory is carried, and moves.
- Two source names that are one file at the destination — `A` and `a` on a
  disk that ignores case, or two names that are hard links to one file
  there — are written once: one is copied, the other is not, and is
  reported as `not copied: NAME is the same file as OTHER at the
  destination`; the exit status is 2. Which of the two is copied is not
  promised. Running again does not settle it, and the report says so:
  rename one of the two at the source. Neither a retry pass nor `blit jobs retry` sends such a name
  again: it is reported again the same way, exit 2. (A Windows
  destination does not yet tell: there the second is written over the
  first, as before.)

At the destination:

- A file name that is a hard link to another file is written through: the
  other name shows the new contents too.
- A symbolic link at the destination that points to a place inside the
  destination is written through: the place it points to gets the file,
  and the link stays. `mirror` deletes nothing the run wrote or vouched
  for: a file written through such a link is kept, and the run says so
  (`--dry-run` says it would be kept).
- A symbolic link at the destination that points outside the destination —
  at a file's name, or at a directory on the way to it, whether it stood
  there when the run began or came there while the run was writing — is
  not written through: that file fails, by its name, with words that name the link;
  every other file is copied, and the exit status is 2. The link and what
  it points to are left as they are, by `mirror` too. A name at the
  destination that cannot be looked up (a chain of links longer than the
  system follows, a directory that may not be searched) fails its file the
  same way. The DESTINATION argument itself may be a link to a directory.
  (On macOS a copy between two folders of one machine, and on Windows
  every copy, still write a file by its path: a link that comes onto the
  way while it is being written is followed there.)
- A write that fails removes the file it was writing; no half-written file
  is left (except under `--resume`, above). It is removed by its name in
  the folder that holds it, and only while it is still the file that
  write made — never through a link that came onto the way since (on
  Windows, by its path). Under `--ignore-existing` a write that fails
  removes the partial file it made, with `--resume` too:
  a retry starts that file again. Where the partial could not be removed,
  it is kept and the file is reported as not copied (`an incomplete copy
  was left at the destination`); a retry keeps what stands there, and
  copies the file once nothing does. Without `--ignore-existing`, when the
  write was replacing an older file of that name, the older file is gone
  too.
- A write that fails for one file — a limit on one file's size, say —
  fails that file: the rest of the transfer goes on, and a retry pass tries
  it again.
- A destination that runs out of space stops the whole transfer, rather
  than failing that one file.

At the source:

- A file that cannot be read is reported as a file that did not land.
- A directory that cannot be read is a failure of the run: it is named
  with the files that did not land, what is in it is not sent, and the
  exit status is 2. Everything else is copied. `mirror` deletes nothing
  after such a scan. A retry pass reads the directory again once it can be,
  by the run's own patterns, sizes and ages: what they leave out stays out,
  and what in it still cannot be read is a failure of its own. `move` keeps
  its whole source while any of it is still unread when the retries are
  done — on every route, a `move` from a daemon among them.
- An entry that is listed and cannot be looked at — in a directory that can
  be listed and not entered — is a failure of the run in the same way: it
  is named, everything else is copied, the exit status is 2, and a retry
  pass tries it again.

## JOBS
Every `copy`, `mirror` and `move` is a run, and every run is a job of this
machine. A run has a **run ID** of 32 hexadecimal digits; `-v` prints it
first, and `blit jobs list` lists it. For each run `blit` keeps, in the
configuration directory, what was run, how it went, and its **log**: every
file copied, deleted and failed, with the times of each phase. A run that
ends early — cancelled, stopped, its connection lost — records what it
had done by then, and the command says it as it ends (`before it stopped:
N copied, M deleted, K failed`); where that cannot be known (a push whose
connection was lost), the record says so. The newest
50 are kept; `[jobs] keep = N` in `config.toml` keeps N.

A **saved job** is a command kept under a name, to run again: `--save
NAME` on the command, or `blit jobs save JOB_ID NAME` for a run already
made. A name is made of letters, digits, `-`, `_` and `.`. Saving under a
name that is taken replaces that job. A command refused for what it says
(a bad pattern, a refused option) is not saved. A job keeps its paths
absolute, the patterns its pattern files held, and — made from a list — the
entries the list resolved to, never its lines, so it runs the same from any
directory and after the files are gone. A command with a list always saves
a job (A LIST OF FILES); `blit jobs list` shows, under a job made from a
list, the list's name, its lines, its entries and how many lines were
skipped (`list:`; `--json`: `list`). A job runs only on the machine it was made on.

A saved job can have a **note**: one piece of text, your own description
of the job. `--note TEXT` gives it, with `--save NAME`, with a list, or with
`blit jobs save`; given to a command that saves no job, it is refused and nothing is
done. Saving again under a name keeps the job's note unless `--note` gives
another; `--note ""` removes it. A note is at most 1000 characters. `blit`
keeps it, shows it and writes it in the saved job's file; it never acts on
it. Each command that changes a note says what became of it.

A **job file** is a job written to a file you name, in JSON, with how its
run went when it is a run: `--export FILE` on the command, or `blit jobs
export JOB|NAME FILE`.

On a daemon, each transfer it takes part in has a **transfer ID**
(`t1795796713279-3`). `--detach` prints it; `blit jobs list HOST` lists
them. A daemon keeps its own logs, one for each part it played: the
`initiator`, the `source` or the `destination`.

`jobs` takes a job as a bare word (a run ID or a saved job's name) or as a
file, given as a path that holds a `/` (`./job.json`): `blit jobs run
job.json` looks for a saved job called `job.json`.

### jobs list
`blit jobs list [--recent-limit N] [--json] [HOST]`

Without HOST: the runs made here, newest first, each with how it ended,
then the saved jobs. A run whose source held what it did not carry ended
`failed`, as one whose files failed did — `failed: not carried: 4 (2 FIFO,
2 socket)`, and `1 file(s) failed; not carried: …` where both happened —
with `, 4 not carried` beside its counts; `--json` gives it as the
`outcome` and `detail`, and the counts (`not_carried`). With HOST, such a
job says `FAILED: not carried: 4 (…)`; its record's `ok` stays true, as a
job's whose files failed does — it ran to its end — and `not_carried`
says why it did not succeed. A `--detach` run's outcome is asked of its daemon.
Under a saved job that has a note, the note, on a line of its own after
`note:`; a line break, a tab, or any other character that would move the
line or the text around it is shown as `\n`, `\t` or `\u{…}`. `--json`
gives each saved job's note exactly, as `note` (`null` when it has none).
A job's source, destination and name, and each line of `blit jobs log`,
are shown the same way — and so is every name, and every text blit did
not write, in what blit says to a person: warnings, the `-v` lists,
progress, the lists of files that failed, summaries, questions and
errors. There a byte that is not valid UTF-8 is shown as `\xNN`, the
marks that reorder the text around them (the right-to-left override among
them) as `\u{…}`, and in a name a backslash that would read as one of
these is doubled, so that two names never show as one. `--json` and what
is stored keep every name exactly, and `ls`, `find`, `du` and `check`
print the names they list as they are.
With HOST: the daemon's release, uptime, whether it accepts delegated
transfers, its modules, its active transfers and its recent ones — the
recent ones newest first, as text and under `--json`.

- `--recent-limit N` — at most N transfers. 0, the default, means the
  daemon's default (50), or every run kept here.
- `--json` — print one JSON document.

### jobs log
```
blit jobs log [--json] JOB | FILE
blit jobs log [--json] [--role ROLE] HOST JOB_ID
```

Prints a job's log: from this machine for a run ID, from a log file given
as a path (`./run.jsonl.gz`), or from the daemon on HOST for its transfer
ID.

- `--json` — print the log's JSON lines as stored.
- `--role ROLE` — `initiator`, `source` or `destination`: only the log the
  daemon kept in that part, when it played more than one.

### jobs watch
`blit jobs watch [--timeout-secs N] [--json] HOST TRANSFER_ID`

Follows a daemon's transfer until it ends, then prints how it ended and
names the files that failed. Each line gives the transfer's own totals
since it began, whenever the watch was started, and its rate over that
time.

- `--timeout-secs N` — give up after N seconds (default 0: wait as long as
  it takes).
- `--json` — print JSON lines: one for each update and a last one for the
  outcome.

### jobs cancel
`blit jobs cancel [--json] HOST TRANSFER_ID`

Stops an active transfer on a daemon. `--json` prints the outcome as JSON.
A transfer is cancelled only from the address that started it, or from a
loopback address (127.0.0.1, ::1) of the daemon's machine; from anywhere
else the daemon refuses, the command says so, and the status is 2.

The command that was running the transfer says `the transfer was cancelled
on the daemon`, with what it had done by then, and exits 1. `blit jobs
list` and `blit jobs watch` show the transfer as `CANCELLED`; under
`--json` it has `"cancelled": true`. A cancelled pull stops writing as
the cancel reaches it: what the daemon had still to send is not sent.

### jobs save, note, export, run, delete
`blit jobs save [--note TEXT] JOB_ID NAME` keeps a run made here as the
saved job NAME, with the note TEXT.

`blit jobs note NAME TEXT` gives the saved job NAME the note TEXT, in place
of the one it has; `blit jobs note NAME ""` removes it; `blit jobs note
NAME` shows it. Nothing else of the job changes.

`blit jobs export JOB | NAME FILE` writes a run made here, with how it went,
or a saved job, to FILE. A saved job's file holds its note, as `note`; a
run's file holds none.

`blit jobs run NAME | FILE` runs a saved job or a job file again, as a new
run.

`blit jobs delete NAME` deletes a saved job.

### jobs retry
`blit jobs retry JOB | FILE`

Sends again only the files a run made here failed to send, as a new run
with that run's options. It writes where the run wrote. The retry of a
`mirror` sends those files and deletes nothing. The retry of a `move` is
the move again: it sends what has not landed and removes the source only
once everything has. A directory the run could not read is asked for as
itself: nothing in it is sent, and it fails again — run the transfer again
to read it. A run that reached its end and failed no files is said so,
and nothing is done — exit status 0; where its source held what it did
not carry, that is said too, and that a retry cannot carry it. A run
that did not reach its end — cancelled, its
command stopped, its connection or its daemon lost — is run again, with
its options, and that is said first; its compare sends what did not
land. For a `mirror` that is a copy: it deletes nothing, says that the
mirror's deletions were not made, or not all of them, and names how to
run the mirror itself again (`blit jobs save JOB_ID NAME`, then `blit
jobs run NAME`). For a `move` it is the move again. A job file must hold a run (one written by `--export` or by `blit
jobs export JOB_ID`).

A run records, for each file it failed, what stood at that file's place
at the destination as the run ended, and its retry holds the file to
that. A name that was reported as the same file as another name is not
sent, and is reported again; the exit status is 2. When every file the
run failed is such a name, its retry sends nothing and says so. A place
that was empty is made only if nothing has come to it since. A file that stood there is
written only while it is still that file. Otherwise the file is reported
as not copied and stays failed: run the transfer itself again to replace
what stands there. A run recorded by an earlier blit says nothing of
this, so its retry writes no file that stands at the destination. Under
`--ignore-existing` a file standing there is kept, as in any run.

## EXIT STATUS
Every command:

- `0` — it did what was asked.
- `1` — it failed; the message says why. Nothing was done, or the work
  stopped where the message says.
- `2` — the command line could not be read: an unknown option, a missing
  argument, a value that is not allowed, two options that cannot go
  together. Nothing was done. (Some commands also use 2 for their own
  meaning, below.)
- `141` — nobody was reading its output any more (its reader went away, as
  `| head -1` does): nothing more is written there and nothing is said. A
  transfer first finishes its work and its record. A command that failed
  for a reason of its own ends with that status instead.

The question is asked once, when the command starts: with `--retry` its
answer serves every attempt. The question asked by `mirror`, `move`, `rm` and `find -delete` is written
on standard error, as is `Aborted.`; standard output carries only the
command's answer — with `--json`, its one document. To the question, `y` or
`yes`, in any case, goes ahead. Anything else typed is no: the command
prints `Aborted.`, does nothing and exits 0. When the question gets no
answer — its input ends: Ctrl-D at a terminal, or a standard input that
is closed, as under a scheduler or in a script without the option — the
command does nothing, says so and names the option that skips the
question, and exits 1.

`copy`, `mirror` (and `jobs run`, `jobs retry`, which end as the command
they run):

- `0` — every file landed, or nothing needed sending, and everything the
  source held was carried.
- `1` — the transfer did not run, or stopped: a refused option or
  location, a daemon that could not be reached or refused, a full
  destination, no answer to the question.
- `2` — the transfer ran to its end, and the files it lists did not land
  (under `--dry-run`: would not be copied) — a link the destination does
  not make among them — or the source held what is not carried: a FIFO, a
  socket, a device (WHAT A TRANSFER CARRIES).
- `130` — Ctrl-C during the retry passes or their waits. The files listed
  did not land.

`move`: `0` when every file landed and all of the source is removed; `1`
otherwise — a file did not land, and then nothing is removed from the
source; or something the move does not carry, or that changed after it was
read, was left there and is named; `2` when a name was not copied because
it is the same file at the destination as another source name — nothing
is removed from the source, and every such name is named; `130` as above.

`check`: `0` the trees match; `1` differences were found, a path does not
exist, or a directory was given with a file; `2` something could not be compared — a file, or a directory or
an entry that could not be read on either side.

`ls`: `0`; `1` an entry could not be read; `2` the path itself could not be
listed. `du`, `df`, `rm`: `0`; `1` something could not be read, or a path
was not removed. `rm` exits 0 only when every path is gone. `find`: `0`;
`1` something could not be read or removed; `141` the reader of its output
went away.

`jobs watch`: `0` the transfer ended with every file landed and its source
held nothing it did not carry; `1` it failed, files did not land, or its
source held what it did not carry; `2` the daemon does not have that transfer; `3` the
time given by `--timeout-secs` ran out, or the daemon stopped answering
while the transfer was still active.

`jobs cancel`: `0` the transfer was stopped; `1` no active transfer has
that ID; `2` the daemon cannot cancel it.

## GLOBAL OPTIONS
These are taken by every command.

- `--config-dir PATH` — use PATH as the configuration directory for this
  command. See FILES.
- `-h`, `--help` — print help: `-h` a summary, `--help` all of it. `ls`,
  `du` and `df` use `-h` for sizes; their help is `--help`.
- `-V`, `--version` — print `blit` and its version, `1.0.0+` followed by
  the commit it was built from.

## ENVIRONMENT
- `NO_COLOR` — when it is set to anything but the empty string, `blit`
  prints no colour.
- `TERM` — under `TERM=dumb`, `blit` prints no colour and draws no
  progress line in place.

`blit` colours what it prints only on a terminal: never into a pipe or a
file.

## DIAGNOSTICS
`blit diagnostics` and `blit profile` are under COMMANDS.

- `--diagnostics-counter-file PATH` — write internal byte-path counters to
  PATH, one `<event> <value>` line each. For the test suite and
  benchmarks; not for everyday use. It is shown by `--help`, not by `-h`.

## FILES
The configuration directory is `~/Library/Application Support/com.Blit.Blit`
on macOS, `${XDG_CONFIG_HOME:-$HOME/.config}/blit` on Linux, and
`%LOCALAPPDATA%\Blit` on Windows (files in the old roaming
`%APPDATA%\Blit\Blit\config` are moved there once). `--config-dir`
replaces it for one command.

- `config.toml` — settings you write: `[jobs] keep = N` keeps the newest N
  runs and logs (default 50).
- `settings.json` — whether performance history is recorded, as set by
  `blit diagnostics perf --enable` or `--disable`.
- `perf_local.jsonl` — the performance history.
- `perf_seeds.json` — what the planner learned from earlier runs on each
  route, to start the next run from; rewritten whole after a run, and one
  that cannot be read is replaced by the next.
- `machine-id` — this machine's identity, which a job is bound to.
- `jobs/runs/` — each run: what was run (`ID.spec.json`) and how it went
  (`ID.run.json`).
- `jobs/logs/` — each run's log, one compressed JSON-lines file per run and
  attempt.
- `jobs/saved/` — saved jobs, `NAME.json`, kept until deleted.

## SECURITY
Transfers are not encrypted, and daemons ask for no credentials. Anyone who
can reach a daemon can read every module and write to every module that is
not read-only. See `blit-daemon(1)`, SECURITY, before you run one on a
network you do not control.

## EXAMPLES
Copy the contents of `photos` into `backup/photos`:

    blit copy ./photos/ ./backup/photos/

The same with the folder itself: this makes `backup/photos`:

    blit copy ./photos ./backup/

Make `backup/photos` the same as `photos`, without asking, leaving `.tmp`
files alone at both ends:

    blit mirror -y --exclude '*.tmp' ./photos/ ./backup/photos/

Send every file whose contents differ, whatever its time:

    blit copy --checksum ./photos/ ./backup/photos/

Save a job of the files `list.txt` names, then run it — or both at once with
`--now`:

    blit copy --files-from list.txt ./photos/ ./picked/
    blit jobs run copy_2026-11-28_09-15-02
    blit copy --now --files-from list.txt ./photos/ ./picked/

Compare the two trees afterwards:

    blit check ./photos/ ./backup/photos/

Keep a command as the job `photos`, and run it again later:

    blit copy --save photos ./photos/ ./backup/photos/
    blit jobs run photos

List the runs made here, read one's log, and send again what it failed to
send:

    blit jobs list
    blit jobs log 12b7ae91a57e206ea99677c1df3a0cca
    blit jobs retry 12b7ae91a57e206ea99677c1df3a0cca

Move a folder's contents, without asking:

    blit move -y ./picked/ ./moved/

Copy to the module `backup` of the daemon on `nas`, list the result, and
have the daemon on `nas2` fetch it from `nas` directly (`nas2` must allow
delegated transfers):

    blit copy ./photos/ nas:/backup/photos/
    blit ls -l nas:/backup/photos/
    blit copy nas:/backup/photos/ nas2:/archive/photos/

## SEE ALSO
`blit-daemon(1)`
