# Changelog

All notable changes to Blit are documented in this file.

## [1.0.0] - 2026-10-14

Blit 1.0: a transfer that one bad file cannot end, on either side of the
wire, and a log and a job for every run. Covers everything since `v0.1.3`
(tagged 2026-08-20). User-facing notes: `docs/RELEASE_NOTES_1_0.md`.

**Major version.** `blit-core`'s public API changed (review finding
cr-ssc2-2): `PreparedPayload::TarShard` gained `skipped` and
`PreparedPayload::Skipped` was added; `build_tar_shard` returns
`TarShardBuild`; `TransferSource::open_file` returns `OpenedSourceFile` and
`check_availability` was removed; `TransferSink` gained
`begin_record`/`RecordWriter`, `can_store_raw_names` and `note_raw_name`;
`TransferSummary` gained `failed_paths`/`failed_paths_truncated`;
`transfers::filter::FilterInputs` gained `source_root`, `ignore_case`,
`files_from_read` and `resolved`; `fs_enum::FileFilter` gained
`ignore_case` and `files_from_unnamed`, and `TransferSource` a provided
`files_from_unnamed`; `client::connect_with_timeout` and
`connect_transfer_client` return a `BlitClient<client::BlitChannel>`
(the channel behind `client::BoundedResponses`). The wire
protocol is contract 42: a peer on any other contract version (every 0.1.x
release) is refused at session open, by design; two 1.0.0 builds from any
channel talk to each other.

### Reliability: a file the source cannot deliver no longer ends the run

Previously any source-side per-file failure — a file locked or vanished
after the scan, a name that is not valid UTF-8, a file whose size changed
while it was being read — ended the whole transfer; a growing file inside
a small-file batch could even corrupt the batch and abort it (`tar shard
entry: numeric field was not a number … cksum`).

- Such a file is now skipped (before its record is announced) or
  retracted (after), recorded through the same per-file failure report as
  destination-side failures, and the rest of the manifest lands. Reasons
  recorded by the source start with `source:`. Nothing is ever finalised
  under a header its bytes do not match: single-file records end with an
  explicit ok/failed terminator on both carriers, and small-file batches
  are packed from exactly the bytes the manifest promised, so one
  changing file can never corrupt its neighbours.
- **End-of-run retry passes.** Files that failed are retried automatically
  after the main pass, re-scanned fresh: `--retries <N>` (`-R`, default 1,
  `0` disables) passes, `--retry-wait <SECONDS>` (`-W`, default 30) before
  each. Files that land on retry count once; survivors are reported once
  with `(retried)`. Failures no pass could be given — more failed than the
  report could name — stay failed and are counted on a line of their own
  (`files_not_retried` in `--json`). Mirror deletions run at the end of the main pass and
  never touch the subtree under a failed path. A `--detach` job runs on
  the daemons and has no retry passes; the command says so once.
- **Filenames that are not valid UTF-8 transfer**, rsync-style: the exact
  bytes travel beside the text, a Linux (or other byte-keyed) destination
  creates the real name and the file converges on re-run; a destination
  that cannot store the bytes (Windows; macOS) reports the file as
  `source: filename is not valid UTF-8; the destination cannot store it
  (rename it to transfer)` and continues. Two source names that collapse
  to one text name are reported as a lossy-name collision instead of
  silently overwriting each other. This retires the 0.1.2 known
  limitation "Non-UTF-8 source filenames fail to transfer".
- The local route no longer refuses a whole mirror because a file became
  unreadable between the scan and the copy; that file is reported and the
  mirror completes. A file that vanished before the copy on the local
  route is likewise reported, not fatal.
- A file that cannot be opened when the scan reaches it — on Windows, a
  file held open with no sharing, such as `NTUSER.DAT` or a live database
  — no longer ends the run at scan time. It is listed, reported per file
  (`source: cannot open: …`) if it still cannot be read, retried, and its
  destination counterpart is kept under mirror. A permission refusal at
  scan is handled the same way (D-2026-10-04-1), so one access-denied file
  no longer blocks a mirror's deletions.
- Wording: the end-of-run block now reads "N file(s) did not land at the
  destination:", and the `move` source-delete refusal says the same,
  since a failure may now be the source's.
- Protocol contract 6 → 7 (`docs/TRANSFER_SESSION.md`).

### Job logs, run records and saved jobs

Every run now leaves a record of what it did, on every machine that took
part, and a job you can list, read, re-run and retry.

- **A log for every run.** Local copies, pushes, pulls and remote-to-remote
  jobs each write a compressed JSON log (`.jsonl.gz`) as the run goes:
  every file copied, deleted and failed with its reason, what `-v` would
  have shown, phase start and end times, stall notices. The machine where
  the command was typed keeps its log in the per-user folder
  (`~/Library/Application Support/com.Blit.Blit` on macOS, `~/.config/blit`
  on Linux, `%LOCALAPPDATA%\Blit` on Windows); each daemon involved keeps
  its own under its state directory. One job ID, created where the command
  was typed, names the run on every machine. A run killed mid-way leaves a
  log that the next start finalizes as interrupted. Names that are not
  valid UTF-8 are logged by their exact bytes.
- **`blit jobs list [<host>]`** shows recent runs (and saved jobs) with
  their outcome and failed-file count; **`blit jobs log [<host>] <job-id>`**
  shows a log as text, or the raw events with `--json`. A `--detach` job's
  outcome is fetched from the daemon that ran it; **`blit jobs watch`**
  exits 1 and names the failed files when a detached job has any.
- **Saved jobs.** `blit copy|mirror|move … --save <name>` keeps the run as a
  saved job; `--export <file>` writes it to a file (both together work).
  `blit jobs save <job-id> <name>`, `blit jobs export <job-id|name> <file>`,
  `blit jobs run <name|file>` and `blit jobs delete <name>` manage them. A
  saved job reproduces its run from any working directory, with the
  `--files-from` list it ran with. A command refused for what it says —
  an option the verb does not take, a filter that cannot be used, a source
  and destination that are one path — saves and exports nothing, so a job
  already saved under that name stays as it was.
- **A saved job can carry a note** — your own description of it. `--note
  <text>` with `--save <name>` or `blit jobs save`; `blit jobs note <name>
  <text>` sets or replaces it afterwards, `""` removes it, and with no text
  it is shown. `blit jobs list` shows it under the job, and the saved job's
  exported file holds it. Nothing reads a note for a decision; each command
  that changes one says what became of it.
- **`blit jobs retry <job-id|file>`** starts a new run that sends exactly
  the files that failed, with the original options (a `move` runs whole
  again). It refuses a job from another machine, a run still going or
  waiting, and a run whose failures are not all named.
- **Retention.** Each machine keeps its newest 50 logs and 50 run records;
  `[jobs] keep` in the CLI's per-user `config.toml` and in the daemon's
  `config.toml` changes it. Saved jobs are never pruned.
- **Windows** keeps settings, jobs and logs under `%LOCALAPPDATA%\Blit`
  (the local profile, not the roaming one); files found in the old roaming
  folder are moved once.
- Logging costs no measurable time: a command's start touches no disk and
  the log closes alongside the run's record. If the log directory cannot
  be written the transfer still completes and the report says the log is
  incomplete.
- A dry run or `--null` run is logged as what it planned, not as copies.
- Wire protocol (contract 29): the job ID rides the session-open and
  delegated-pull requests; `GetJobLog` returns a daemon's log by ID; the
  finished-job record carries the failed-file count. In a filtered mirror,
  `ManifestPruned` tells the destination which source paths were excluded,
  so it protects their counterparts in the destination's own spelling. The
  filter at session open carries the run's case mode (`--ignore-case`), so
  a daemon at either end reads every pattern as the command did.

### Patterns: exact by default, `--ignore-case`, pattern files

- A pattern matches exactly as typed on every machine: `--exclude
  '*cache'` names `cache`, not `Cache`. `--match-case` states the default;
  `--ignore-case` ignores capital letters in every `--exclude` and
  `--include` pattern of the run — on the source walk, in a `mirror`'s
  deletion scope, and on a daemon at either end. Letters pair by Unicode
  simple case folding (`Übung`/`übung`, the sigmas; never `ß` with `SS`).
  `copy`, `mirror` and `check` take both options; a saved job keeps the
  one typed.
- When a `mirror` asks before deleting and no mode was typed, the question
  starts with one line: `patterns match exactly as typed; capital letters
  matter (--ignore-case ignores them)`. `copy` prints it once on stderr and
  goes on. It is the same sentence whatever the patterns are: no pattern is
  echoed and no example is given. No line with either mode typed, with
  `-y`, or when no pattern the run uses holds a letter that has another
  case — an exclude that cannot match anything does not bring it, and an
  absolute exclude counts by what it names under the source. Under
  `--delete-scope all`, where a filter chooses what is copied and protects
  nothing at the destination, the question says that instead.
- `?` and a bracket class match one byte in both modes. A class holding a
  letter beyond ASCII (`[aé].txt`) is refused with the spelling that works
  (`{a,é}.txt`), on the command line, in a pattern file, from a saved job
  and by a daemon at session open. A name that is not valid UTF-8 is now
  matched by its own bytes; it used to be matched through a lossy copy in
  which one bad byte counted as three, so `?.txt` did not name it and a
  `mirror` could delete it from under an exclude.
- `--exclude-from FILE` and `--include-from FILE` (repeatable) read one
  pattern per line: both ends of a line are stripped, blank lines and `#`
  comments skipped, a space wanted at an edge written `[ ]`. An rsync rule
  line (`- pattern`, `+ pattern`, `!`), a missing file, or text that is not
  UTF-8 refuses the run, naming the file and the line. A saved job keeps
  the patterns read, not the file.
- A `--files-from` list that holds no name (a file of comments) selects
  nothing at a daemon, as it does locally. It used to reach the daemon as
  no list at all, and the daemon applied the patterns the list overrides.
- A `--files-from` name reaches a daemon as the folders and file it names,
  whichever way the machine that read the list writes a path. A list read
  on Windows sent `sub\name.txt` as typed; a Linux or macOS daemon read
  that as one file name, missed the file in `sub`, and on a mirror could
  select an unrelated file called exactly that for deletion. A line that
  is no relative path of names (`./x`, `../x`, `/abs`) still names
  nothing and is still reported as a file that did not land.
- A source that is ONE FILE is filtered under that file's name
  everywhere. `check` asked its filter about an empty path instead: with
  the file named in `--files-from` it compared nothing and reported
  success on two different files, and with an exclude naming the file it
  compared what `copy` left out. `copy` with the file named in
  `--files-from` copied it and then exited 2 reporting it missing.
- A directory standing where a file is to be copied is no longer taken
  for the file already there. Where its size and time happened to pass
  the comparison — on Btrfs a small directory's can — `copy` reported
  the file copied, no bytes written, exit 0. It is now a failure, as on
  other filesystems.
- A single-file copy whose file fails and is retried (`--retries`) is
  retried: the retry looked for it under an empty name, sent nothing,
  reported `source: missing at retry` and exited 2 with the file there
  and its destination free. `blit jobs retry` of such a run likewise.
  The retry asks for the source itself, by a mark of its own: if the
  file has since been replaced by a directory, nothing in that directory
  is taken for it — the retry reports the file missing — and a retry of
  an `--ignore-existing` job replaces its own incomplete copy of such a
  file. And a retry of a file INSIDE a directory asks for that path and
  no other: if the directory has since become one file of the same
  name, the retry reports the path missing — it used to send that file
  over whatever stood at the destination's root.
- A retry (`--retries`) asks for a failed file whose name is not valid
  UTF-8 by that name's own bytes. It asked by the text the name is shown
  as — the name of another file, where the source has one: that file
  was sent again, the one that had failed never was, and the command
  exited 0. Of two source names that are shown as one text, the one the
  destination refuses is retried by its own bytes, whichever it is.
- `blit jobs retry` writes where the run it retries wrote. `blit copy src
  backup`, with no `/` after either, makes `backup` and writes into it
  when nothing is there, and writes `backup/src/` when a directory is;
  the retry read the two words again, after the first run had made
  `backup`, and sent the files that failed to `backup/src/`. A run's
  record now keeps what it decided.
- Under `--ignore-existing` nothing that is at the destination is ever
  written over — a run's own incomplete copy included. A retry
  (`--retries`, `blit jobs retry`) used to send a path where a failed
  write had left such a copy with the option off, and wrote over
  whatever stood there by then. Now a write that fails removes the file
  it made, with `--resume` too, so a retry finds nothing there and
  copies; and where a copy could not be removed, a retry keeps whatever
  stands at that path and reports it until the file is removed — in
  every later retry of the job too: a retry of a retry forgot where the
  copy had been left, kept the file as any other, and exited 0. With
  `--resume --ignore-existing`, a file that fails part-way starts again
  from the beginning on a retry.
- Under `--ignore-existing` a symbolic link at a destination path is
  something that exists, whatever it points to, and is kept. A link to
  nothing read as an empty place: the file was written THROUGH it, and
  what the link names was made — by a plain `copy --ignore-existing`,
  and by a retry at a path where a copy had been left. And every file
  such a run writes is made by a creation that fails if the name is
  taken, so that anything put there after the run looked — a file, a
  link — is kept too, and that file is reported: `something stands at
  the destination that was not there when this run looked`. That holds
  for a destination on a daemon as for one on this machine, and through
  the write: a copy on this machine writes through what made the name
  and never opens the name again, so a file moved over it meanwhile is
  whole, is not removed if the copy fails, and is reported the same
  way. (As first built on the development branch, the daemon's end was
  not told the option, and the copy on this machine made the name and
  then opened it again by name. No release has that.)
- **A copy between two paths on this machine gives every file its
  source's mode.** A file copied on its own — a large one, or the only
  file of a tree — was left with mode 644 whatever its source's: a
  private file (600) became readable by all, and a program (750)
  stopped being one. Small files copied together, and every file to or
  from a daemon, kept theirs, as `cp` and `rsync` keep them all. (Linux;
  seen by measuring beside those two.)
- **With `--resume`, a partial copy is its owner's alone while it is
  being written** (mode 600), and gets its source's mode when it is
  complete. A partial was made with the usual mask — readable by all —
  and one of a read-only source could not be written by the retry. A
  destination already there is patched in place, as ever, and is its
  owner's alone meanwhile — over the network too; one this run's user
  does not own (a run as root included), or that others may read where
  its source may not (a reader who has it open would read the new
  bytes), is copied whole into a fresh one — and so is one this run
  cannot read, which failed the copy (locally; over the network it
  ended the transfer), and one with more than one name (a hard link),
  whose other names would have changed with it. Such a destination is
  removed — only while it is still what was seen: anything put there
  meanwhile is left as it is, and that file fails — and the fresh copy
  made at the empty name, in place, as every write to a destination
  is. If the fresh copy cannot be made ready, nothing that looks
  finished is left at the name, and a retry lands the file.
  Two limits come with it, accepted: something put at the name in the
  instant between that last look and the removal is removed with it;
  and an automatic retry (`--retries`) copies over whatever stands at
  the name by then — a file the pass before it left as it is included
  — as any later run would.
- A FIFO, or a device, where a copy expects a file no longer holds the
  transfer. At a destination path, an ordinary copy fails that file
  and leaves it as it is, and so does `--resume` to or from a daemon,
  which sends such a file whole; a local `--resume` replaces a
  destination that is no regular file with a fresh copy of the file,
  as before. One put in a source file's place after the scan fails
  that file. Opened as a file is, a FIFO waited for its other end —
  and the whole transfer with it.
- `check` of a single file against a destination of another name
  compares the two. With the source named in `--files-from`, or a
  pattern naming either file, it looked for one file's name on the
  other side and reported the copy "Missing on destination".
- An `--exclude` reported as unable to match anything (an absolute path
  outside the source, or any absolute path when the source is on a
  daemon) is no longer part of the filter or sent to the daemon. It was
  sent as typed, and a daemon on another kind of machine could read the
  same text as a pattern: a Windows `\keep` is the name `keep` to a
  Linux daemon, which then excluded it.
- A filter that cannot be used — a pattern that is no glob or cannot be
  compiled, an unreadable size or age, a pattern file that cannot be read —
  is refused before `mirror` asks its question; the question used to come
  first. A daemon applies the same validation at session open. So is an
  `--exclude` whose rule cannot be compiled once its trailing `/` is
  dropped (`keep\/` on Linux and macOS, an escaped slash): it used to be
  matched in the typed case only, whatever the mode, and a `mirror
  --ignore-case` deleted `KEEP\` from under it.
- An `--include` is matched as a glob and nothing else: `--include
  '[a].txt'` no longer also names a file spelled `[a].txt`.
- A job file edited to hold two options no command takes together
  (`--match-case` with `--ignore-case`, `--checksum` with `--size-only`, …)
  is refused instead of run.
- Each distinct set of patterns is compiled once per process and shared: a
  command with 250 excludes starts in about half the time it took before.
- Under `mirror`, a glob names an entry by its spelling: `--exclude '*ß'`
  does not keep a destination-only `bSS`. This was listed as a known
  limitation; it is the rule, the same on every disk and the one rsync
  follows.

### `du` and `df` behave like the commands they are named after

**Behaviour change from 0.1.x.** The utility verbs exist so that a job on
a server's files runs on the server's own disk, in one request, instead
of paying a network filesystem's cost per file. From 1.0.0 each also
behaves like the Unix command it is named after; `du` and `df` are the
first two, `rm` the third, `find` the fourth, `ls` the fifth.

- **`blit df HOST:/module/path`** reports the filesystem that holds THAT
  path, asked of the operating system directly, as `df -k` prints it —
  `Filesystem 1K-blocks Used Available Use%`, the path as typed in the
  first column. It used to drop the path, look the module up in a list of
  disks and take the longest mount-point match: a module on its own
  filesystem could be reported with another disk's numbers. `-h` prints
  human-readable sizes. `--json` gives `total_bytes`, `used_bytes` and
  `available_bytes` (the old `free_bytes` could not say which it was).
- **`blit du HOST:/module/path`** prints `du`'s lines: one per directory,
  deepest first and the path given last, `SIZE<TAB>PATH` with each path
  beginning with what was typed, sizes in 1K blocks of allocated space.
  `-a` adds files, `-s` prints the total alone, `-d N` / `--max-depth=N`
  limits the lines to N levels below the path given, `-h` prints
  human-readable sizes. A file with several hard links is counted once.
  It used to print a `PATH BYTES FILES DIRS` table with a row for every
  file, the path given twice, byte lengths, and a depth counted from the
  module's root. On Linux the output equals the system `du`'s for the same
  tree and options.
- A directory the daemon cannot read is reported in `du`'s own words, the
  rest is still printed, and the exit status is 1. A name that is not
  valid UTF-8 is printed by its own bytes. A symbolic link is counted as
  a link and never followed.
- On Windows, `df` of a path that is not there says so; it used to
  answer with the numbers of the folder above it. (Fixed from the source;
  not yet run on Windows.)
- `-h` on these two commands is the commands' own `-h`; help is `--help`.
  An option neither command has is refused before anything is asked of a
  daemon.
- The two requests are new on the wire (`Du`, `Df`) and compare the
  contract version before reading anything, so a client and a daemon of
  different builds refuse each other here as they do for a transfer; the
  old `DiskUsage` and `FilesystemStats` requests are gone. The daemon no
  longer depends on the `sysinfo` library.
- For a program built on `blit-core`: `admin::du::stream` now takes
  `UsageOptions` and yields `DuEvent` rows and failures, each with an
  `EntryPath` that keeps a name's exact bytes; `admin::df::query` takes the
  path and returns `FilesystemSpace { total_bytes, used_bytes,
  available_bytes }`; the walk and the size arithmetic are public as
  `blit_core::disk_usage`.

### `rm` behaves like `rm`; a question nobody can answer fails the command

**Behaviour change from 0.1.x**, for `blit rm` and for every command that
asks before it deletes.

- **`blit rm [-r] [-f] HOST:/module/path...`** treats each path as the
  Unix `rm` does. A directory is refused with `Is a directory` unless `-r`
  (`-R`, `--recursive`) is given — it used to delete a whole tree without
  being told to. A path that is not there is an error unless `-f` — it
  used to exit 0 ("path may already be absent"). Any number of paths may
  be given, each processed whatever became of the others — two used to be
  a usage error. A path the daemon cannot reach (below a directory it may
  not search) or will not remove (the module's root, a path that leaves
  the module) is that path's failure and no more. The exit status is 0
  only when every path is gone.
- It prints what `rm` prints: nothing for what was removed, and
  `cannot remove 'PATH': REASON` for each entry that could not be, with
  the path as typed. A removal goes on past an entry it cannot remove and
  leaves the directories above it standing, as `rm -r` does — it used to
  stop at the first. A symbolic link is removed as a link and never
  followed. A recursive removal holds each directory open and removes
  what is in it by name, from the module's root down: a directory swapped
  for a link while it runs is removed as the link, and cannot turn the
  removal elsewhere. (On Windows the tree goes by the standard library's
  own anchored removal, which stops at the first entry it cannot remove.)
  `--json` gives `entries_removed`, `failures` and `unfinished`. On Linux
  the messages, the exit status and what is left on disk equal the system
  `rm`'s for the same tree and paths.
- **A source typed as a directory is one, or nothing is copied.** `blit
  copy HOST:/m/report.pdf/ …` — a file, with a `/` after it — was copied
  as the file, where `cp`, `mv`, `rsync` and blit on this machine say it
  is no directory; and a `move` of it then removed nothing and exited 0,
  the file in both places. A daemon now refuses such a source before
  anything is copied (`source 'report.pdf/': Not a directory`). A `move`
  through a link typed as a directory (`current/`, where `current` is a
  link) copied everything and removed nothing; it is refused before
  copying, as `mv` refuses it — name the directory, or the link without
  the `/`. A `copy` goes through the link as before. And `move
  HOST:/m/dir/.` now removes `dir` once its contents have landed.
- **A move from a daemon removes what it copied, and nothing else.** The
  removal that ends it took whatever stood at the source by then: a
  symbolic link, which no transfer carries, went with the files — `blit
  move HOST:/m/incoming/. …` exited 0 with the link gone and never
  copied — and so would a file that arrived after the source had been
  read. The daemon now keeps an account of what each of the move's
  sessions sent and removes that: each file, if it is still THE FILE IT
  WAS when the daemon first looked at it, before a byte of it was read
  or hashed — its size, the time it was last written to the nanosecond,
  the time it was last changed in any way and which file it is, so that
  one rewritten with as many bytes in the same second, or put back under
  an older time, stays, whenever in the move that was done — and each
  directory a file it carried was in, once that is empty. (A daemon on Windows holds a file by its
  size and the time it was last written only.) A file with several names goes by
  each name that was sent — a later name only while it holds what the
  daemon read of it, which no look at the file can stand in for. An account
  is of the path its session read and answers for no other, and it
  answers only once that session has ended well, with whatever the
  receiving end says did not land struck from it. Anything else stays
  where it is and is named (`cannot remove 'incoming/link': it is a
  symbolic link, which a move does not carry`), and the move exits 1.
  A daemon restarted between the copy and the removal refuses the
  removal, and the source stays whole. **A move whose source is on this
  machine follows the same rule** — locally and when pushing to a daemon it
  used to remove the whole source, the links and special files it never
  carried with it, and exit 0. On every route a directory now goes only if
  the move read it: one that arrived meanwhile stays and is named. (As first built on the development branch, the
  account missed every file the destination had asked for before the
  listing was complete: a move of more than 128 files delivered all of
  them, left part of the source in place and exited 1. And it held each
  file as a second look found it once the listing was complete, so a
  file rewritten in between — as many bytes, its time put back — went
  from the source with exit 0 though its new bytes had been sent to
  nobody. No release has either.)
- **Every entry that could not be removed is named**, as the daemon meets
  it — a tree with a million of them prints a million lines, as `rm`
  does. If a daemon's answer stops before it says it is done, what it
  reported is printed, then `HOST: the removal did not finish: …`, and
  the exit status is 1 (`unfinished` in `--json`). A request that got no
  answer at all — the connection lost once it was sent — is unfinished
  too, and no path is said to be still there; only what a daemon answers
  before it acts (a read-only module, another build) is a refusal.
- **`rm` asks of a directory what `rm` asks.** A directory on the way to
  a path is searched, not read: in one that may be written and not
  listed (mode 0300) `blit rm` answered `Permission denied` where `rm`
  removes the file. And a directory that cannot be read is removed when
  it is empty, as `rm` removes it; with something in it, it is named
  and left.
- **A removal stops when its asker does.** `blit rm` interrupted, or its
  connection lost, ends the removal on the daemon at the entry it has
  reached; it used to run on to the end.
- **A path is taken exactly as typed**, by `rm`, `du`, `df` and `find`
  alike: a `/` after it, a `.` as its last name, a space at either end.
  `rm` refuses a path ending in `.` or `..` in `rm`'s words (`refusing to
  remove '.' or '..' directory: skipping 'PATH'`), `-rf` or not, and goes
  on to the next — `blit rm -rf HOST:/m/work/.` used to delete `work`. A
  path with a `/` after it is removed only if it is a directory: a file is
  `Not a directory` and stays, which `-f` passes over — `blit rm
  HOST:/m/doc/` used to unlink the file. `report ` with a space after it
  is that file and not `report`. `du link/` and `find link/.` measure and
  search the directory a link points to, and say `Not a directory` of a
  file typed so. `rm -r link/`, on a link to a directory, empties the
  directory the link points to and then says `Not a directory`, as `rm`
  does — inside the module: a link that leads out of it is refused, and a
  link to the module itself is refused as the module is. (A Windows daemon
  still removes nothing through such a link.)
- **It still asks first**, once for the whole command and before anything
  is sent, naming the paths: `Remove 'a' and 'b'? [y/N]`. `-y` skips the
  question, and so does `-f`, which means "never ask" in `rm` itself — so
  `blit rm -rf` behaves as `rm -rf` does and a bare `blit rm -r` asks.
- **`mirror`, `move` and `rm`: when no answer can be read, the command
  fails.** "No" still stops it with nothing done and exit status 0. With
  standard input closed — under cron, or in a script that forgot `-y` —
  each of them used to print "Aborted." and exit 0, and a job that did
  nothing looked like one that had run. Each now does nothing, exits 1
  and names the option that skips the question. **A script that relied on
  that exit status must pass `-y`.**
- **`blit move` from a daemon** asks for the source's removal as a
  recursive removal, by name, and reports the source removed only when
  every entry of it went; otherwise it names an entry that stayed and
  fails.
- The request is new on the wire (`Rm`) and compares the contract version
  before it removes anything; the old `Purge` request is gone. An option
  `rm` has and `blit rm` does not (`-i`, `-v`, `-d`, …) is refused by
  name before anything is asked of a daemon.
- For a program built on `blit-core`: `admin::rm::remove` takes the
  module, the paths and `RmOptions` and returns an `RmReport` (entries
  removed, and each `RmFailure` with its operand, path and reason);
  `delete_remote_path` now returns the count removed and fails when any
  entry stayed; `blit_core::deletion::remove_as_rm` is the removal itself.

### `find` behaves like `find`

**Behaviour change from 0.1.x: `blit find` takes `find`'s expression, and
none of the options it had.**

- **`blit find HOST:/module/path [-name PATTERN] [-iname PATTERN]
  [-type f|d|l] [-maxdepth N]`**, every test given holding. It prints one
  path per line and nothing else, each beginning with the path as typed;
  the path itself is an entry and comes first, a directory before what is
  in it. It used to print a padded `PATH BYTES TYPE` table of paths
  relative to the module.
- **`-name PATTERN` is matched against an entry's own name, as `find`
  matches it**: `*` is any run of characters (a leading dot included),
  `?` any one, `[...]` one of a set (ranges, `!` or `^` to negate,
  `[:alpha:]`-style classes, each as `find` has it under `C.UTF-8`: an
  em space is a `[:blank:]`, a no-break space is no `[:space:]`, a digit
  of another script is an `[:alpha:]`), `\` takes the next character as
  itself. As
  in `find`, a name matches when the pattern fits it read as characters
  or as bytes: `?.dat` finds `é.dat`, and so does `??.dat`. **`-iname`**
  compares one character at a time by its lowercase form, as `find` does
  — `-iname 'σ.sig'` finds `Σ.sig` and not `ς.sig`. This is `find`'s rule
  and not the one `--ignore-case` gives a transfer's patterns, which
  pairs all three: each command follows the tool it is named after.
- **What `find`, `du` and `rm` print can be given back to them.** Below
  the default root, `HOST://`, an entry is printed `HOST://child` (it
  was `HOST:/child`, which names a module). And a name that is not valid
  UTF-8, which these commands print by its own bytes, is now a path they
  take: as an operand of `find`, `du`, `df` and `rm`, and as a `-name`
  or `-iname` pattern — `blit find HOST:/m/t -name '*.tmp' | xargs -d
  '\n' blit rm -y` removes it. `find` keeps every `/` typed after its
  path in what it prints below it (`dir//` prints `dir//sub`), as `find`
  does. A name with a `\` in it — one Unix allows — is a path they take
  too: `HOST:/m/quarter\notes.pst` was refused as "a local path". So
  are `\notes` and `C:receipt`, which a daemon on Linux refused as
  Windows paths: a path given to these commands is its names between
  `/`, each one name. A daemon on Windows refuses a name it cannot hold
  as one, and never reads it as two.
- **A name in a message is written so that it reads back**, as each
  command's namesake writes it: `blit rm: cannot remove
  'HOST:/m/bad'$'\377''.dat'`, `"it's"`, `'new'$'\n''line'` from `rm`
  and `du`; the same from `df` where the name needs it; `‘bad\377.dat’`
  from `find`. A name that is not text used to be shown with a
  replacement character — the name of another file. `rm`'s question
  quotes its paths the same way, and `df`'s table prints the path by its
  own bytes. `--json` holds text, so there a name that is not text has
  its bytes beside it: `raw`, next to `path`, in a row or a failure of
  `du` and a failure of `rm` or `find` — printable ASCII as itself, any
  other byte and `\` as `\xNN`. `find --json` keeps `paths` a list of
  strings and lists each path that is not text in `raw_paths`, by its
  place in `paths`. `HOST:/module`, with no `/` after the module, now
  says that it wants one.
- **`[:class:]` in a `-name` pattern is the reference locale's**, by its
  own tables: the classes of `C.UTF-8` as the C library has them (glibc
  2.44), for every code point. A code point no character is assigned to
  is in no class — `[[:print:]]` matched it. And a start typed with a
  final `.` is named `.` for `-name`, the module's root included:
  `blit find HOST:/module/. -maxdepth 0 -name .` prints it, as `find`
  does.
- **`-type f|d|l`** and **`-maxdepth N`** as in `find`. A symbolic link is
  an entry of its own (`-type l`) and is never followed — except the path
  given when it is typed with a `/` after it, which names the directory
  the link points to, as it does to `find`.
- **`-size [+|-]N[c|k|M|G]`** and **`-mtime [+|-]N`**, counted as `find`
  counts them: a size in units rounded UP — 512-byte blocks with no
  letter, bytes with `c`, then `k`, `M`, `G` — so `-size -1k` finds only
  what is empty and `-size 1k` anything from 1 to 1,024 bytes; an age in
  whole 24-hour periods since the entry was last written, any part of
  one dropped, by the daemon's clock. `+N` is more than N, `-N` less. On
  Linux the lines equal the system `find`'s for each way of writing
  either. Any other unit letter is refused by name.
- **`-delete` removes what the tests hold for**, on the daemon's own
  disk, and prints nothing but what it could not remove. What is in a
  directory goes before the directory; a directory goes only when that
  leaves it empty, and one that is not stays with `find`'s words
  (`blit find: cannot delete ‘PATH’: Directory not empty`) and exit
  status 1, the rest still removed. A symbolic link goes as the link. On
  Linux what is left, what is said and the exit status equal the system
  `find`'s, expression by expression and for each way a path is typed.
  **It must be the last word**: in `find` a test written after `-delete`
  does not limit it (`find d -delete -name '*.tmp'` removes all of `d`),
  so anything after it is refused. **It asks once before anything is
  removed**; `-y` skips the question, "no" removes nothing, and with
  nobody to answer nothing is removed and the exit status is 1. A
  read-only module refuses it, and a module itself is never removed
  (`blit find HOST:/module/ -delete` empties it). The same expression
  without `-delete` lists exactly what it would try to remove.
- **`-delete` follows links as `find` does**: a link on the way to the
  path, and the path itself when it is a link typed with a `/` after it.
  `find link/ -delete` empties the directory the link points to and then
  says `Not a directory`, and so does `blit find HOST:/m/link/ -delete`;
  `HOST:/m/alias/entry`, `alias` a link, is removed through `alias`, as
  `blit rm` removes through it. Only within the module: a path a link
  leads out of it is refused. (A Windows daemon still refuses a path
  that goes through a link.)
- **The old options are refused, each with what replaces it**:
  `--pattern X` → `-name 'X'` (it was a glob against the whole path below
  the module, with `**/`; `-name` is against the entry's name, at any
  depth); `--case-insensitive` → `-iname`; `--files` → `-type f`;
  `--dirs` → `-type d`; `--limit N` → pipe through `head -n N`.
- **Any other word of `find` is refused by name** before anything is
  asked of a daemon — `-o`, `!`, parentheses, `-newer`, `-mmin`, `-exec`,
  `-print`, a `-type` other than the three. A test that was dropped in
  silence would find more than was asked for.
- A directory the daemon cannot read is listed, reported in `find`'s
  words (`blit find: ‘PATH’: Permission denied`) and makes the exit status
  1; the walk goes on. It used to be left out without a word. A name that
  is not valid UTF-8 is printed, and matched, by its own bytes. `--json`
  gives `paths`, `raw_paths` and `failures`; a failure to delete has
  `"deleting": true`.
- The walk asks the filesystem nothing no test needs: an entry's kind
  comes with its directory's listing, and paths travel in batches. When
  the reader goes away (`blit find … | head -1`) the command stops
  without a message.
- The request is new on the wire (`FindPaths`) and compares the contract
  version before reading anything; the old `Find` request is gone.
- For a program built on `blit-core`: `admin::find::stream` takes a
  `FindQuery` (name tests, kinds, depth, size and age tests, `delete`)
  and yields `FindEvent::Found` paths and failures, each an `EntryPath`,
  a failure saying whether it was a deletion's; `FindParams` and the
  `FindEntry` row are gone. The walk and the matcher are public as
  `blit_core::find` and `blit_core::find_name`, and
  `blit_core::deletion::Remover` removes an entry by its name in a
  directory it holds open.

### `ls` behaves like `ls`

**Behaviour change from 0.1.x: `blit ls` prints what `ls` prints.** It
printed a `Listing …:` header and a `FILE` or `DIR` row for each entry,
hidden names among them, and could not tell a file from a directory
holding one entry.

- **`blit ls HOST:/module/path`** prints names, one per line and nothing
  else, sorted as `ls` sorts them under `C.UTF-8` (`A`, `a`, `b`); names
  beginning with `.` are hidden. **`-a`** shows them, with `.` and `..`.
  A path that is no directory is one line: the path as typed.
- **`-l`** prints, after `ls -l`'s `total` line, a line for each entry:
  the letter of what it is (`-` a file, `d` a directory, `l` a symbolic
  link; `p`, `s`, `c`, `b` as in `ls`), its size, when it was last
  written — `Nov 20 10:43`, or `Jan  2  2025` for a time more than half
  a year past or still to come, by this machine's clock and time zone —
  and its name, a link with ` -> ` and where it points. **It has no
  permission, link-count, owner or group columns**: a listing does not
  carry them. **`-h`** with `-l` prints sizes as `ls -lh` does (`1.5K`,
  `1.0M`).
- A symbolic link to a directory is listed INTO, as `ls` does — unless
  `-l` is given, when it is the link, or the path ends in `/`, when it
  is the directory either way. A link among a directory's entries is
  always the link.
- What cannot be listed is reported in `ls`'s words (`blit ls: cannot
  access 'PATH': No such file or directory`; `cannot open directory`)
  with `ls`'s exit status: 2 when the path itself could not be listed, 1
  when an entry could not be read. That holds for a path the daemon's
  system will not look up at all — a file below a directory that cannot
  be searched is `cannot access 'PATH': Permission denied`, exit 2, and
  is there in `--json`; `du` and `find` say it their own way. And a link
  that cannot be followed is the link only where `ls` shows it so — one
  to nothing, or round in a ring; any other is `cannot access`.
- A module that is one file is read as the file it is, by `ls`, `du`
  and `find` alike.
- On Linux what is printed, what is reported and the exit status equal
  the system `ls`'s — the long form less those four columns — for
  twenty-six kinds of path under nine combinations of options.
- **A path on this machine is listed by the same rules** (`blit ls
  ./dir`). A bare word is still a host, whose modules are listed.
- A module's `..` is the module: nothing above it is shown. A path that
  is a link out of its module is refused.
- **`--json` is an object**: `listed_into`, `entries` (each with `name`,
  `kind`, `is_dir`, `size`, `mtime_seconds`, a link's `target`, and
  `raw` for a name that is not valid UTF-8) and `failures`. It was an
  array of `name`, `is_dir`, `size`, `mtime_seconds`.
- Any other option of `ls` (`-R`, `-t`, `-r`, `-d`, …) is refused by
  name before anything is asked of a daemon.
- 200,000 names in one directory: 253 ms before, 58 ms now (the system
  `ls`: 28 ms); with `-l`, 232 ms (the system `ls -l`: 319 ms).
  Without `-l` the daemon looks no entry up.
- The request is new on the wire (`Ls`, answered as a stream) and
  compares the contract version before reading anything; `List` is gone.
- For a program built on `blit-core`: `admin::ls::list` (a daemon) and
  `admin::ls::list_here` (this machine) give a `Listing` — the path as
  one `Entry`, or a directory's entries, each with its `EntryFacts` when
  they were asked for, and the `Failure`s. `blit_core::listing` is the
  listing itself. `list_remote`, `list_local` and `DirEntry`, which the
  browse layer uses, keep their shape.

### Directories are carried, the empty ones too

A transfer made a directory only as the parent of a file: an empty
directory did not arrive, `mirror` deleted one both sides had, and `check`
called two trees that differed in them the same.

- Every directory a run selects is carried, on every route: one with
  something carried beneath it, and one that is empty and that no
  `--exclude` names. One the filter leaves nothing of is not made. A
  directory's own time and permissions are still not carried.
- The summary says how many directories were made (`Directories made: N`;
  `directories_made` with `--json`), a dry run how many it would make;
  the run's record and `blit jobs` keep the count.
- A source that is an empty directory makes its destination, exit 0, and
  the summary says the source is empty.
- A directory where the destination has a file is not replaced: that
  entry fails, is named, the exit status is 2, and a retry makes it once
  nothing stands in its way.
- `mirror` keeps a destination directory wherever the source carries one
  at its path; `move` carries an empty directory and removes it from the
  source; `check` compares directories by their presence.
- **Both ends must be this build or later.** The wire contract is 39 and
  the daemon-to-daemon request is version 19: an older or newer peer is
  refused before anything changes.
- For a program built on `blit-core`: `FileHeader.kind`
  (`ManifestEntryKind`), `FileFailure.entry_kind`, and
  `directories_made`, `source_empty` and `failed_paths_directory` on the
  summaries are new; `TransferSink` gained `make_directories` and
  `directories_made`; `SweptEntry` gained `Directory`;
  `moved::Account::record_directory` takes whether the directory was
  carried; the opening and the summary of a session's frames are boxed
  (`Frame::Open`, `Frame::Summary`); `check::compare_trees` compares
  directories.

### What is not carried is said, counted, and kept

A link, a FIFO, a socket or a device in the source was passed over in
silence, exit 0, and under `mirror` whatever stood at its name at the
destination was deleted as extraneous — a whole directory with what was in
it.

- Every such entry the filters take by its name is counted by kind and said
  after the summary (`Not carried: 3 (1 link, 1 FIFO, 1 socket)`), each
  named with `-v`; `--json` gives `not_carried`. The exit status is 2 on
  every route, a dry run too; `move` keeps its own (1). The run's record,
  `blit jobs` and a daemon's record tell the run as its exit status does
  (`failed`, with what was not carried as its detail); the log of the run
  names every one. A symbolic link was one of them until links were
  carried (the next section); from a Windows source it still is, and a
  junction is read as a link.
- `mirror` never deletes what stands at such a name, under either delete
  scope — with everything in it and every directory on the way to it, in the
  spelling a disk that ignores case stores it under. Every name travels to
  the destination exactly, in as many bounded messages as it takes.
- A directory the source has and does not carry — the filter left nothing of
  it, or it holds only what is not carried — keeps its counterpart: it is
  not removed for being empty (`mirror --exclude '*.tmp'` with `src/x/a.tmp`
  removed an empty `dst/x`).
- What did not land is said as what it is: `1 file(s) and 1 directory did
  not land at the destination:`, a directory's line marked `(directory)`,
  and `directory failed, session continues` in the warning.
- A file copied between two local paths to a place whose directories are not
  there counts the directories it makes, as through a daemon; they are made
  beneath the deepest of them that stands, which the run holds.
- `blit jobs retry` of a run that failed nothing and left what it did not
  carry says so, and that a retry cannot carry it (exit 0); `blit jobs
  watch` of such a job exits 1.
- A `--files-from` line naming a FIFO, a socket or a device (and, until
  links were carried, a link) is said
  once, as not carried — it was reported as a file "missing at retry", and
  retried; and a file that failed and became one before its retry is not
  carried, no longer "missing".
- A destination whose directory cannot be made is said as such — `the
  destination's directory … cannot be made: Not a directory` — where it was
  `session INTERNAL: writing payload: creating directory …`.
- **Both ends must be this build or later.** The wire contract is 40 and
  the daemon-to-daemon request is version 20: an older or newer peer is
  refused before anything changes.
- For a program built on `blit-core`: the new module `not_carried`
  (`NotCarriedKind`, `NotCarriedCounts`, `PassedOver`, `NamedNotCarried`,
  `frames`, `named_from_wire`); `ManifestNotCarried`, `NotCarriedEntry`,
  `KeptDirectory`, `NotCarriedCount` and `NotCarriedKind` on the wire;
  `not_carried`, `not_carried_named` and `not_carried_named_truncated` on
  `TransferSummary` and `DelegatedPullSummary`, `not_carried` on
  `TransferRecord`, `LocalMirrorSummary`, `RunTotals`, `RunRecord` and
  `job_log::Summary`; `ProgressEvent::NotCarried` and
  `EventBody::NotCarried` (variants of public enums);
  `SourceScan::passing_over` and `take_passed_over`;
  `job_log::Outcome::of_an_ended_run`, `RunLog::noted_not_carried`,
  `faulted_path::DestinationNotMade`, the session code
  `DESTINATION_NOT_MADE`, `TransferComplete.not_carried`.

### Links are carried as links

A symbolic link below the source was not carried: neither the link nor what
it points to arrived, and since the section above the run said so and ended
with exit status 2.

- A link is now an entry of its own: made again at the destination holding
  the target the source's holds, byte for byte, never followed and never
  entered — a link out of the tree and one that points to nothing as they
  are. It is taken or left by its name; a directory holding only a link is
  carried; a `--files-from` line naming a link takes the link. Nothing of a
  run is written through a link the run carries: links are made once every
  file has landed.
- Links made are counted everywhere — `Links made: N`, `links_made` with
  `--json`, the run's log and record, `blit jobs`, a daemon's record; a dry
  run says how many it would make.
- Links are made on Linux destinations only for now. A Windows or macOS
  destination, and a filesystem that makes no links, says each link it does
  not make — `links are not carried to this system yet` — as a link that did
  not land, exit status 2; a failed link is retried as the link it is. A
  Windows source does not send its links yet (there they are still counted
  as not carried).
- What stands at a link's name: another link or a file is replaced, in place
  — a run cut between the removal and the making leaves the name empty, says
  so, and the next run makes the link; a directory is never replaced — that
  link fails, said as a link's, exit status 2, and the directory is kept
  with all it holds; `--ignore-existing` keeps anything else that stands
  there. A dry run counts the links it would make, replacements among them.
- A destination filesystem that makes no links keeps its files: links that
  replace nothing are made first, and before a file is removed for a link
  the filesystem is asked what it is — on FAT and exFAT the link fails and
  the file stays. On another filesystem that makes none, one file is removed
  before that can be known; it is said, and no other is touched.
- A file `a` and a link `A` where the destination ignores case: one is made,
  the other is said, and neither is made over or written through the other.
- `mirror` on a Linux destination now removes the destination's links the
  source has nothing at, each as itself — they were passed over and kept —
  and keeps every link and directory on the way to what it wrote or accepted
  through a destination link (`report -> middle -> backing`; an empty
  `album/` accepted through `album -> storage`).
- `move` takes each link it carried, as itself, only while it holds the
  target that was sent: a tree of files, directories and links now moves
  whole, exit status 0, where its links were left and named, exit status 1.
  One link whose delivery failed keeps the whole source, as any failed entry
  does.
- `check` compares links by the target each holds — it passed them over, and
  two trees differing only in links were reported the same: a link whose
  target differs is `link target differs`, and one only one side has is
  missing on the other.
- What did not land is said by its kind in a move's refusal and in a
  daemon's row of `blit jobs` (`FAILED: 1 file(s), 1 directory and 1 link
  did not land`).
- **Both ends must be this build or later.** The wire contract is 41 and
  the daemon-to-daemon request is version 21: an older or newer peer is
  refused before anything changes.
- For a program built on `blit-core`: the new module `link`;
  `ManifestEntryKind::Link`, `FileHeader.link` (`LinkTarget`, `LinkFamily`,
  `LinkPointsTo`), `FileFailure.link_failure` (`LinkFailure`) on the wire;
  `failed_paths_kind` REPLACES `failed_paths_directory` on `TransferSummary`
  and `DelegatedPullSummary` (the same field numbers and encoding: a
  directory is 1 as `true` was, a link 2); `links_made` on the summaries,
  `TransferRecord`, `TransferComplete`, `RunTotals`, `RunRecord` and
  `job_log::Summary`; `EntryKind::Link`; `TransferSink::make_links`.

### A source that is itself a link is the link

**What a typed command does changed.** `blit copy link dst/` — a symbolic
link named as the source with nothing after it — made a copy of what the
link points to; it now makes the link.

- `copy link dst/` makes the link itself at the destination, holding the
  source's target byte for byte — a link to a file, to a directory, out of
  the tree, or to nothing — never followed: nothing it points to is read. It
  is named as a single file is (`dst/` makes `dst/link`; a name not there is
  the link) and counted as a link made. Copied again, there is nothing to
  do. What stands at its name is replaced or kept as for any link: another
  link or a file is replaced, a directory is not (exit status 2, kept with
  what it holds).
- From a daemon, `HOST:/module/link` is the link, read by its name in the
  directory that holds it — also where it points out of the module, which is
  no longer refused: nothing it points to is looked at. `HOST:/module/link/`
  is gone through only while it stays in the module, as before.
- `copy link/ dst/` is what it was: what the link points to.
- `move link dst/` moves the link itself — the link at the destination,
  nothing at the source, taken only while it holds the target that was sent;
  it was refused. `move link/ dst/` is refused on every route before
  anything is copied, whatever the link points to, in one set of words (`is
  a symbolic link typed with a '/' after it`).
- `mirror link dst/` is as `mirror` of one file: the link is made, and
  nothing is removed through it.
- A saved job and `blit jobs retry` of `copy link dst/` make the link again.
- **On macOS, and to a Windows destination, links are not made yet**: there
  `copy link dst/` now fails — a link that did not land, exit status 2, and
  a move keeps its source — where it copied what the link points to. Name
  what it points to instead. A Windows source does not send links yet: there
  the operand is what it points to, as before, and `move link` is refused as
  before.
- **Both ends must be this build or later.** The wire contract is 42 and
  the daemon-to-daemon request is version 22 (no new field: what a source
  path typed without a `/` after it means changed): an older or newer peer
  is refused before anything changes.
- For a program built on `blit-core`: `rooted::RootLink`,
  `SourceRoot::hold_as_typed`, `SourceRoot::reach_within_as`,
  `FsTransferSource::of_operand`, `FileFilter::allows_root_link`;
  `transfers::local::run` and `run_remote_push` read their source as the
  operand was typed (a source path naming a link with nothing after it is
  the link), and `resolution::validate_local_transfer_roots` checks a link
  typed as itself by its own place.

### A list saves a job, and copies nothing until it is run

**What a typed command does changed.** `blit copy --files-from LIST SRC
DST`, between two local paths, copied at once. It now reads LIST once,
resolves every line on this machine, saves a job of the entries it resolved
to and copies nothing. It says what the list became (its lines, its entries,
each skipped line with its number and why), `Saved as job NAME. Nothing has
been copied yet.`, and `Run it: blit jobs run NAME` / `Saved jobs: blit jobs
list`. `blit jobs run NAME` runs the job, after LIST is gone too. `--json`
gives the same as fields.

- `--now` (new) runs the job at once. When a line was skipped it asks first
  — `N lines did not match. Show list (l), Abort (A), or Continue (y)`; `-y`
  runs without asking; with nobody to answer, the job is saved, not run,
  exit status 1, naming `-y`.
- The job's name is `--save NAME` (which keeps the job of that name until
  every line is accounted for), or the verb and the local time,
  `copy_2026-11-27_15-22-08`, with `_2` after it if taken. `--note TEXT` is
  taken with a list.
- A line is the path exactly as written, spaces included (they were
  dropped): relative to the source, or a full path inside it (one failed
  before); `#` starts a comment; an empty line is passed over. A folder is
  the folder and everything in it, as it stands when the job runs (it copied
  nothing); `.`, or the source's own path, is the whole source; a link is
  taken as the link. A line that names nothing, lies outside the source or
  inside the destination, climbs above it, goes through a link, or names a
  FIFO, a socket or a device is skipped with its line number and why, and
  the exit status is 2 (such a line used to fail as a file that did not
  land, after a 30-second retry pass).
- A list is UTF-8, or UTF-16 or UTF-8 with a byte-order mark (Windows
  PowerShell 5.1's `>` writes UTF-16; it was refused with a raw error);
  bytes that are not text, or a NUL, refuse the whole list, nothing saved.
- The job's filters (`--exclude`, `--include`, sizes, ages) apply to what
  the list names, a listed file too, as to any run (a list used to override
  them).
- Running: the entries are the manifest. Nothing is matched against a walk
  of the source, and only listed folders are walked (a three-line list in a
  tree of 500,000 files: 28 ms where the old reading took 1.4 s). Each entry
  is reached beneath the source's root, never through a link, and taken only
  as what it was when the list was resolved: one gone, or no longer that, is
  skipped and said by its number, exit status 2.
- `blit jobs retry` of a list's run sends exactly the files that failed —
  one file of a listed folder, not the folder — and deletes nothing.
- `blit check --files-from LIST SRC DST` resolves LIST by the same rules,
  compares the entries it resolved to (a listed folder with everything in
  it, nothing else — it ignored a folder line), says the skipped lines the
  same way and exits 2 where any was skipped; it saves no job and asks
  nothing.
- Not yet: `copy --files-from` with a daemon at either end is refused,
  before anything is read or saved (it was read by the old rule). `mirror
  --files-from` stays refused; `move --files-from` is refused.
- A job a blit before this saved with a list — which kept the list's lines —
  is refused when it is run, nothing changed, with the command to give
  instead.
- No wire change: a daemon refuses a session or a delegated request that
  holds a list of names (a retry's exact paths are still taken).
- For a program built on `blit-core`: the new module `list_jobs` (`resolve`,
  `selection`, `syntax`, `text`); `check::compare_selection`;
  `FileEnumerator::enumerate_selection_carrying`;
  `FsTransferSource::with_selection`; `JobSpec.selection`;
  `SavedJobs::save_new`. REMOVED: `FilterInputs.files_from` and
  `files_from_read`, `FileFilter::load_files_from` and `files_from_text`.

### Fixes

- On ext4 and XFS, when one file's write failed and its partial was removed,
  another file of the same run could fail with a false reason — `not copied:
  B is the same file as A at the destination` — and be left empty at its
  name, not retried. (A run remembers each file it writes by the file's
  number, and those filesystems give a removed file's number to the next one
  made; the memory now ends with the file.)
- On Windows, under `--resume`, a write cut while bytes were still on their
  way — cancelled, the connection lost, a stall — could leave its partial
  file unmarked, so that a later run had nothing to tell it from a finished
  file. The partial is now marked through a handle to the very file the
  write made. (Argued from CI's log; Windows CI is its proof.)
- `check link other` takes the link itself, as `copy` does, compared by the
  target it holds; `check link/ other` what it points to.
- A filesystem that makes no links stops only its own links: a destination
  that spans filesystems gets its links on the others.
- A dry run says a file and a link that differ only in case, as it says two
  files.
- A source that is not there as it was typed is refused alike on every route
  — `source 'link/': Not a directory`, `source 'dangling/': No such file or
  directory`, exit status 1. It was `source path does not exist` on this
  machine, of a link to a file too, and from a daemon an internal error.
- A daemon never answers for what lies outside a module. A path whose way
  leaves the module is refused by a walk that looks at nothing outside it,
  in one set of words that names the path as asked (`path containment: 'x':
  the path leaves the module`) — the refusal used to name where a link led
  and the module's own directory, and told a link to a place that is there
  from one to a place where nothing is, so a client that could put a link in
  a module could ask what exists on the daemon's machine. A path's
  completion and `df` now read the place beneath the module's root as it is
  held: a name exchanged for a link out of the module between the daemon's
  check and its read had them answer for a directory, or a filesystem,
  outside it.
- A pattern nested too deep for `--ignore-case` — it can be read as typed,
  and not once widened to ignore case — was accepted with newer versions of
  the pattern library: an `--include` of that shape then matched nothing
  (`Source is empty`, exit status 0). It is refused before anything is
  copied or deleted, as every pattern that cannot be compiled is.
- `mirror` of one file to a name where nothing stood — `blit mirror a.txt
  dst/`, or `dst/new` — copied the file and then ended `INTERNAL`, exit 1,
  on every route (`mirror delete failed: … Not a directory`). A source that
  is one file has nothing below it at the destination: `mirror` removes
  nothing for it, and the run ends well.
- A first copy of many small files takes about a quarter less time on
  Linux and macOS, on every route (500,000 files: 7.2 s to 5.3 s between
  two local folders, 7.9 s to 5.8 s pushed): each small file's place is
  checked against what the run already proved of its folder. On Windows
  the check is renewed for every folder not made yet, as before.
- Between two local folders, a run with nothing to do takes about a third
  less time (500,000 files: 2.8 s to 1.8 s): the check that each entry's
  place lies inside the destination is proven once for a tree there too,
  and the comparison's workers are handed a batch of entries at once
  instead of a few at a time.
- Through a daemon, the destination checked that each entry's place lies
  inside it by a walk of its own from the filesystem's root — for every
  file, and since directories are carried for every directory. It is
  proven once for a tree and each part of an entry's way is still looked
  at: a push or pull of many small files takes a quarter to a third less
  time, and a tree of many directories is no slower than before they
  were carried (measured on Linux). On Windows the check is renewed at
  each directory, as before.
- A transfer whose sending side failed — a file it could not read, a
  connection given up — could end with `data-plane send pipeline handle
  missing after payload queue closed` in place of what had failed, and
  was then not retried under `--retry`. It names the cause, every time.
- On a disk that ignores case, `mirror` with `--exclude` looked up the
  spelling an excluded name is stored under by the destination's path:
  with that path given to another directory as the deleting began, the
  excluded entry was deleted. It is read in the directory the run holds
  (Linux and macOS).
- What `mirror` deletes was found by reading the destination from its
  path again, though the deleting started from the directory the run
  holds: a path given to another directory in between had that one's
  contents decide what was deleted. Both are of the directory the run
  holds.
- A directory of the source replaced by a symbolic link while the source
  was being read was walked through: what the link pointed to, anywhere on
  the machine, was listed as the source's, and each such file failed. The
  source is walked by name from the directory the run holds, never
  through a link (Linux and macOS).
- Under `--resume`, a new file whose transfer to or from a daemon was cut
  off or cancelled was removed, so the next `--resume` sent it whole. It
  is kept, marked unfinished, and resumed. A cut's message no longer says
  a partial file was preserved where it was not.
- A transfer with `--force-grpc` over a connection that went silent never
  ended. It ends as stalled after 30 seconds where data is owed — and
  `--retry` acts on it — and after about two minutes elsewhere.
- `blit jobs watch`, `blit jobs list HOST` and `blit jobs cancel` printed a
  daemon's words for a failure, and a transfer's ID, as they were; such
  words can hold a file's name. They are shown escaped, as every name is.
- `blit jobs cancel` refused by the daemon exited 1 with a wire message
  and printed nothing under `--json`. It exits 2, says who may cancel a
  transfer, and prints its outcome as JSON.
- A cancelled pull went on writing for as long as the link took to carry
  what the daemon had already queued — 13 seconds at 2 MB/s. The cancel
  goes ahead of what is queued.
- A cancelled transfer was reported in several different wordings, some
  of them another error's, with a source location. Every place says it
  was cancelled: the command that ran it (exit 1), `jobs list`, `jobs
  watch`, and `--json` (`"cancelled": true`).
- A cancelled run's record said "0 copied, 0 deleted" whatever had
  landed. A run that ends early records what it had done by then, and the
  command says it as it ends.
- `blit jobs retry` of a run that was cancelled or interrupted said
  "nothing to retry" and exited 0 with files unsent. It runs that run
  again; a `mirror`'s as a copy that deletes nothing, and says how to run
  the mirror itself again.
- `ls`, `find` and `du` of a path on a daemon that is read through a
  symbolic link found the link's target twice, once to look at it and
  once to list it: exchanged in between, another directory of the module
  was listed. The path is reached once, and what was reached is listed.
- `mirror`'s deleting began from the destination's path, looked up again:
  where that path had been given to another directory since the run
  began, files in that one were deleted — on a daemon, through a link put
  there, a file outside the module. It begins from the directory the run
  holds, and deletes nothing if the path no longer leads there.
- A daemon pulling from another daemon checked its destination's path and
  then wrote by that path: a link put there in between had the whole tree
  written where it led, outside the module. It writes beneath the
  directory it checked and held.
- `--json -p` printed plain text between two local paths, began a push
  with a text line, and gave every finished file a size of 0. Every line
  is one JSON event now, the same on every route; a file's size is
  `size`.
- Progress through a daemon was a new line each second on standard
  output, wider than an 80-column terminal. Every route now has the one
  display: a line on standard error, redrawn in place and fitted on a
  terminal, plain lines elsewhere. The `-v` list of a push or a pull is
  on standard error with it.
- A file's name could set the terminal's title, move the cursor or hide
  lines when blit printed it in a warning, a `-v` list or a list of failed
  files, and a name that is not valid UTF-8 showed as a replacement
  character. Every message for a person now shows such characters
  escaped (`\u{1b}`, `\xff`); `--json` and the listing commands are
  unchanged.
- On a daemon listening on `::`, `blit jobs cancel 127.0.0.1 …` was
  refused as not the transfer's owner, and IPv4 clients were listed as
  `::ffff:…`. An IPv4 client is the IPv4 address it is.
- `blit-daemon --bind` took a link-local address's interface by number
  only, and an allowlist entry written with an interface started the
  daemon and then allowed nothing. `--bind` takes the name too; such an
  allowlist entry stops the daemon at start, and says why.
- An IPv6 address typed without brackets (`::1:/m/`) was read as some
  other host and port, and dialled. It is refused, in words that say to
  write it in brackets.
- Of two files whose names are not valid UTF-8 and show as the same text,
  one was copied and the other refused as a duplicate. A file is now known
  by its exact name through the whole transfer: both are copied, and one
  that fails is reported and retried as itself. Protocol v38: a command or
  daemon of v37 is refused.
- A file a failed write had made was looked at and then removed by its
  path: a link put on the way between the two had another file of that
  name removed. It is removed in the folder that holds it.
- A daemon checked the path a destination named and then wrote by that
  path. It holds the folder the check judged and writes beneath it.
- Where the system has no way to open a file beneath a folder in one step
  (macOS; an older Linux), a destination's files were opened and its
  folders made by name: a link put on the way between blit's check and
  its write was followed. They are opened beneath folders the run holds.
- `copy --help` and `mirror --help` say which files are sent — the default
  comparison, two names that are one file at the destination, a
  destination name that is a link — and the manual says what is left when
  a write fails under `--ignore-existing` and its partial cannot be
  removed.
- `--resume` hashed all of what stood at the destination before anything
  was sent — and where that was not the file's, sent everything anyway. It
  now compares a window at a time and stops where a window is not the
  file's, sending the rest whole: a resume sends no more than starting
  over. A file whose beginning differs and whose rest matches is now sent
  whole. Protocol v37: a command or daemon of v36 is refused.
- A local `--resume` compared and rewrote where a plain copy cloned, and
  took twenty times as long on a filesystem that clones. On Linux a
  resume is now first a clone where the filesystem makes one.
- The files blit keeps for itself — the planner's seeds, the performance
  history and its settings, a daemon's recent transfers — could be torn or
  emptied by two commands at once, by a killed writer's last line, or by
  one byte that is not text. Each is now replaced whole or read a line at
  a time.
- Two commands trimming the performance history at once could tear it, and
  two finishing at once could tear each other's records.
- `--retry` did not run a transfer again when the connection was closed
  while blit was still sending — at the very start of a push or a pull.
  It does now.
- `--dry-run` reported two names that are one file at the destination in
  the words of a run that had failed, and said nothing when two names it
  would make differ only in case. It says what would not be copied, and
  that only a run finds a clash where nothing stands yet.
- `blit jobs retry` of a run in which two names were one file at the
  destination sent the second name again and wrote it over the first. A
  run now records what stood at each failed file's place, and its retry
  keeps to it: such a name is not sent, an empty place is made only if it
  is still empty, and a file is written only while it is the same file.
- A daemon checked the path a request named and then read by that path: a
  directory in a module exchanged for a symbolic link in between had what
  the link pointed to served. A served file is read beneath the directory
  the check judged (Linux and macOS).
- `mirror` checked each entry it deleted by its whole path and then deleted
  by that path: a directory on the way exchanged for a symbolic link
  between the two had what the link pointed to deleted. Each entry is now
  deleted by its name in the directory that holds it (Linux and macOS).
- A symbolic link pointing out of the destination that came to a file's
  place while a run was writing ended the whole run. That file fails alone
  now, and the rest is copied.
- A source file, or a directory on the way to it, exchanged for a symbolic
  link while a run was reading was read through the link: what the link
  pointed to was copied under the file's name. It is not read through now;
  that file fails (Linux and macOS).
- `mirror` and `move` asked their question again on every attempt `--retry`
  made; with the answer piped in, the second attempt found none and
  stopped. The question is asked once.
- Between two daemons, `--retry` did not try again when this command's own
  connection to the destination daemon was reset or lost. It does now.
- `blit check` said nothing of a file at the destination where the source
  has a directory. It is a difference now, whichever side has which.
- A local copy with nothing to send said `Copy complete … Copied: 0
  file(s)` (`"outcome": "transferred"`) under `--checksum` or
  `--size-only`, and `Up to date` otherwise. It is `Up to date` either way.
- `blit jobs watch HOST ID` and `blit jobs log HOST ID`, given a retry
  pass's ID, showed the first pass's failures and log. An ID's failures and
  log are now that pass's own, and the run's other passes are named.
- A file the filters leave out could still stop `mirror` from deleting and
  `move` from removing its source, when it vanished during the scan or
  could not be looked at. Only what a run selects can make its scan
  incomplete.
- A daemon given a state directory kept its list of recent transfers in
  the configuration folder of the user it ran as all the same. It keeps it
  in the state directory with the rest; a list at the old place is not
  read, so `blit jobs list HOST` starts afresh after the upgrade.
- `blit df` gave no reason when a daemon could not be reached.
- A daemon started on an address already in use said it was listening and
  then failed. It now says so only once it is, and otherwise prints one
  line: `blitd: cannot listen on ADDR: REASON`.
- A command whose output was piped into something that stopped reading
  (`blit copy … | head -1`) crashed, printed `Broken pipe`, or carried on,
  depending on the command, and a local transfer that ended so was missing
  from `blit jobs list`. Every command now ends quietly, exit 141, as the
  system's tools do — unless it failed for a reason of its own — and a
  transfer's record is written before its summary is printed.
- The question `mirror`, `move`, `rm` and `find -delete` ask before deleting
  was written on standard output: `--json` could not be parsed, and output
  sent to a file took the question with it. It is asked on standard error.
- A `move` that left anything at its source — a link, an empty directory,
  or all of it because a file failed — printed one error and no summary,
  and with `--json` nothing at all, though files had been copied and
  removed. It now prints its summary (or its one JSON document, with
  `left_at_source`) and then names what stayed.
- A `move` whose source it could never remove — one in a directory you may
  not write (Linux) — copied everything and then failed; and a move of a
  source it refuses saved the job first. Both are refused before the
  question is asked, before a job is saved and before anything is copied.
- **A pull that `--retry` tried again could land one level deeper.** Into a
  destination that was not there, the first attempt made it, and the second
  took it for an existing directory and wrote the tree under the source's
  name inside it, beside the first attempt's files, and reported success.
  Where a command writes is now settled once, when it starts.
- `mirror` deleted the file it had just written when the destination's name
  for it was a symbolic link to a file of another name (`report ->
  backing`: `backing` was not in the source, so it went). Nothing a run
  wrote or vouched for is deleted by it.
- **Two source names that are one file at the destination no longer
  overwrite each other.** `A` and `a` copied to a disk that ignores case,
  or two files copied onto two names that are hard links to one file, were
  each written in turn and both counted as copied: the destination held
  whichever came last, and the run said all was well. One is now copied
  and the other is reported — `not copied: NAME is the same file as OTHER
  at the destination` — and the exit status is 2; `--json` lists every
  such pair under `clashes`. Not yet on a Windows destination, and not yet
  for `blit jobs retry`. Both ends of a remote transfer must be of this
  build (protocol 36).
- With `--resume`, a small file sent in a batch, and a transfer onto an
  empty file, wrote through a destination file that had a second name (a
  hard link), changing the other name's contents — where `--resume`
  replaces such a file and leaves the other name alone. Every `--resume`
  write now does.
- A daemon-to-daemon transfer from a link-local IPv6 source
  (`[fe80::…%eth0]`) could not start: the destination daemon lost the
  interface between checking the source and connecting to it.
- `--retry` did nothing for a daemon-to-daemon transfer whose destination
  daemon could not reach the source: the reason crossed as words. It now
  crosses as a fact, and a source that refuses, resets or cannot be
  reached is tried again; a refusal a daemon meant still is not. (Both
  daemons and the command must be of this build for it.)
- `blit check FILE DIRECTORY` listed a difference with no name. A file given
  with a directory is compared with the file of its name in it, as `copy`
  would have put it; a directory given with a file is refused.
- **`blit check` reported "no differences found", exit 0, for a directory
  it could not read on either side**, and listed the files under one it
  could not read on one side as missing there. What it cannot read is now
  an error of that entry (exit 2): nothing under it is called missing, the
  rest is compared, and the summary says the check is incomplete.
- **A transfer through a daemon ended, exit 1, when one file could not be
  written** (a limit on a file's size, for one), where the same copy
  between two local folders failed that file alone. It now fails that
  file, copies the rest, exits 2, and tries the file again in its retry
  pass — in both directions. A destination that is out of room still
  stops the whole transfer.
- A transfer could still hang after one of its data connections had failed,
  when it was waiting on something other than the next message — a change
  in the number of connections not yet acknowledged, a message it could not
  send because the other end had stopped reading. A failed connection now
  ends every such wait, at either end.
- **One symbolic link at the destination that pointed outside it ended the
  whole run** (`PROTOCOL_VIOLATION: … escapes the destination root`), and
  nothing else was copied. The link is still never written through; the
  file it stands in the way of now fails by its name, everything else is
  copied, and the exit status is 2.
- A transfer's data connections are made to the address the command is
  already connected to, not to the host's name looked up again — a name
  with several addresses could lead them to one the daemon was not
  listening on. (For programs built on `blit-core`: a responder opens its
  data connections where its transport says its connection arrived, and
  uses none when the transport gives no address.)
- A daemon started on a configuration whose section was written as a list
  or a value (`jobs = [7]`), reading it by position or not at all. A
  section that is not a table, and a `[[module]]` that is not one, now stop
  it, naming the line and what the table takes.
- **One entry that could not be looked at ended the whole run.** A source
  directory whose names can be listed and whose entries cannot be opened
  (mode 644 on a directory) stopped `copy`, `mirror` and `move` with exit
  1 and nothing copied. Such an entry is now a failure of its own: it is
  named, the rest is copied, and the exit status is 2.
- A retry pass that could now read a directory it had been refused copied
  everything in it — files the run's `--exclude`, size or age limits leave
  out too. It reads the directory by the run's own rules. (A build before
  this one, as the other end of a remote transfer, still does the former.)
- On Linux a file could fail with "Resource temporarily unavailable" when
  another program renamed a file at the moment blit opened its destination
  through a symbolic link: the kernel reports that its check was
  interrupted and may be asked again, and blit did not ask. It now does.
- A destination file of the source's size whose modification time could
  not be read was written over by a copy, while `blit check` called the
  same pair an error. It is now one outcome: the file is not sent, the
  destination's is left as it is, and it is reported as failed.
- `mirror` could delete, at the destination, a file whose source had failed
  to be sent — when its name was not valid text, or when more files failed
  than the run's report names — and could stop while removing the directory
  such a file was in. A failed file is now kept by its exact name, with the
  directories above it; where the failures cannot all be named, nothing is
  deleted.
- A local `move` kept its source, exit 1, over a directory or a file that
  its own retry pass had then read and delivered. It now goes by what is
  still undelivered when the retries are done, as a move to a daemon does,
  and names each such entry with the reason.
- A `move` from a read-only module copied everything, writing over what the
  destination held, and then failed to remove its source. It is now refused
  before anything is copied.
- A `move` checked that its source was still the directory it had read only
  after it had gone through what was in it, and a module's root replaced by
  a link that led nowhere was reported as moved. The source is now shown to
  be the one that was read before anything in it is touched; anything else
  standing there stops the removal and is said.
- `blit find PATH`, PATH a symbolic link named plainly that leads out of
  its module, was refused; it is the link itself that is named, so it is
  now listed, and removed by `-delete`, as the link — as `find` does. And
  `find -delete` removes a PATH it read through a link only while that
  link is still the one it read: something put in its place during the
  search stays and is said.
- `blit rm` followed a path with more symbolic links in it than the system
  allows, when the last of them was typed with a `/` after it, and removed
  what it led to; the system's `rm` refuses that path. The links of one
  path are now counted once.
- `blit rm` and `blit find -delete` could be led out of a module whose own
  directory, or one above it, was exchanged for a symbolic link after the
  daemon started. The module's directory is now opened one name at a time,
  never through a link, and held; in that state every path is refused and
  nothing is removed.
- **Behaviour change from 0.1.x: a destination file of the source's size
  and another time is copied — newer as well as older.** The default used
  to send a same-size file only when the source was the newer, so a
  destination file changed later, to the same size, was reported up to
  date with other contents. A file is now up to date only when its size
  and its modification time, in whole seconds, are the source's. The rule
  is one for every route and for `blit check`, which used to allow two
  seconds. `--size-only`, `--checksum`, `--ignore-times`, `--force` and
  `--ignore-existing` are unchanged. On a destination that keeps coarser
  times than the source (FAT), use `--size-only`. Both ends of a remote
  transfer must be of this build (protocol 35).
- A local copy of a large file whose source was one or two seconds newer
  than the destination left the old contents and stamped them with the
  source's time, so they looked up to date from then on. The one rule
  above replaces the two that disagreed.
- Times before 1970 are carried and stamped as they are; a file whose
  modification time cannot be read is reported as failed instead of being
  treated as dated 1970.
- A run in which a file failed no longer ends with "Up to date".
- A `move` whose source was replaced by something else before the removal
  says so and exits 1; it used to report the move as done.
- A `move` refuses, before it copies anything, a source it could never
  remove: one that is itself a symbolic link (it used to copy what the link
  pointed to and then fail), `..`, a filesystem's root. `blit move . DEST`
  and a move of a module's root move what is in them and leave the
  directory.
- **A `move` no longer removes an empty directory it did not carry.** No
  transfer carries a directory by itself, and a move used to remove one
  that was empty at its source: it was at neither end afterwards, exit 0.
  A source directory now goes only when a file the move carried was in
  it; any other stays, is named, and the move exits 1. A move of an empty
  directory therefore fails and keeps it.
- A daemon-to-daemon transfer whose source is on an IPv6 address works (it
  failed with `invalid endpoint uri http://[[::1]]:…`), and a daemon can be
  bound to an IPv6 address written without brackets (`--bind ::1`).
- `--retry` tries again after a refused or reset connection, an unreachable
  host, and a daemon lost in mid-transfer. It used to fail at once on a
  daemon that was not listening yet — the case it is for.
- **A source directory that cannot be read is no longer skipped in silence.**
  `copy` used to warn, copy the rest and exit 0. The directory is now a
  failure of the run, named with the files that did not land, exit 2, on
  every route. `mirror`, which refused such a run outright, now copies
  what it could read, deletes nothing, and exits 2. A retry pass takes the
  directory whole once it can be read.
- **A transfer whose other end has wedged fails instead of hanging.** When a
  data connection was given up at the stall limit, the run went on waiting
  on its control stream — for ever, if the other end was stuck. A failed
  data connection now ends the run at either end. And each end reports its
  own failure at once; it waits for the other end's reason only when the
  failure says the other end closed the connection. (The stall limit also
  no longer counts a file before its request has been sent.)
- **`mirror` no longer takes `--files-from`.** Read through a list, `mirror
  -y --delete-scope all --files-from LIST` deleted every destination file
  the list did not name — the whole destination when no line matched — and
  could exit 0. It is now refused before anything is read or changed, on
  every route and by a daemon whoever asks; a saved job that holds a
  `mirror` and a list is refused when run. `copy --files-from` is as it
  was. **A script that mirrors with a list must be changed.**
- `blit move --help` shows what `move` takes: the fourteen options it always
  refuses (`--dry-run`, `--detach`, the filters, `--ignore-existing`,
  `--null`, `--force`, `--ignore-times`, `--size-only`) and `--delete-scope`,
  which does nothing for a move, are no longer listed. Typed, each is refused
  exactly as before.
- **A transfer's data port follows `--bind`.** It used to listen on every
  address of the machine (`0.0.0.0`) whatever the daemon was bound to; it
  now listens only on the address the transfer's client reached. A daemon
  bound to an IPv6 address, which could carry no transfer over its data
  port, now does. **A daemon on the loopback that is reached through a
  forwarder on the same machine must be started with
  `--force-grpc-data`** (or its clients given `--force-grpc`): the data
  port is no longer reachable on the forwarder's address.
- **A daemon no longer starts on a configuration it does not understand.**
  A key or table it does not know used to be dropped in silence: a module
  written with `readonly = true` — the key is `read_only` — started
  writable. Each such key now stops the daemon before it listens, exit 1,
  named with its line, its table and the keys that table takes. **A
  configuration that still holds the retired `use_chroot` or
  `root_use_chroot` must have those lines removed**, and `root_read_only =
  true` with no `root` is refused: it protected nothing.
- A transfer through a daemon no longer fails because its data connections
  were quiet for 30 seconds while nothing was due on them. The stall limit
  now counts only while bytes are owed: a `--checksum` run over a large tree
  that is already in step, and a `mirror` whose scan takes longer than the
  limit, used to end with `writing transfer terminator: Broken pipe`. A
  transfer that is owed bytes and gets none for 30 seconds still fails.
- A transfer of very many small or empty files through a daemon, and a
  listing (`blit find`, `blit du`) read slower than it arrives — through a
  pager, on a slow terminal — no longer ends with "transfer transport peer
  closed" or "h2 protocol error". The HTTP/2 library closes a connection
  that holds too many small frames unread, and every blit stream is made
  of small frames; the connection window, from which the library derives
  that limit, is now the largest HTTP/2 allows on both ends. Present on
  the development branch since 2026-10-17 and in no release. With it, a
  connection carries at most eight streams at once (a ninth request waits
  its turn), and a client holds at most eight responses it has not read
  to the end or dropped — a ninth request waits for one of them, whether
  or not their streams have ended. That bounds what one connection can
  hold unread: 8 MiB on a daemon, 16 MiB on a client. A program built on
  `blit-core` that multiplexes more long-lived streams on one channel, or
  keeps more than eight responses unread, needs another channel.
- A local single-file copy armed its failure cleanup before opening the
  destination, so a destination it could not open (a read-only file, a
  folder in the way) could be deleted without a byte written. The cleanup
  is armed only once the destination is open for writing.
- Ctrl-C during the retry wait or a retry pass killed the process before
  its report: the first pass's counts and the files that did not land were
  never printed. The retries now stop, the report prints, and the run
  exits 130; `move` refuses its source delete and names the files.
- A `--detach` job hid its per-file failures: `jobs list` showed no count
  and `jobs watch` exited 0. Both report them now (see Job logs above).
- A file whose write failed after bytes reached the destination was left
  at the source's size with a fresh mtime, so every later compare took it
  for a finished copy. A failed streamed record or shard member is now
  removed (a failure before the target existed leaves the previous version
  untouched) and an interrupted resume keeps its partial marked. Retry
  passes therefore compare like the main pass: a file that became current
  during the wait is not re-sent, and
  `--ignore-existing` is honored except for this run's own incomplete copy.
- `--exclude` silently matched nothing for the forms people type: an
  absolute path (`--exclude /home/me/.java`) was never compared as one,
  and a bare directory name (`--exclude .java`) dropped only an entry with
  exactly that name, so its contents still transferred. Now a pattern
  with no `/` matches a file or directory name at any depth, and an
  excluded directory takes everything beneath it; a pattern with a `/` is
  relative to the source and excludes that path and its subtree; an
  absolute path under a local source is made relative to it (naming that
  one path) on every route and in `blit check`; an absolute pattern that
  cannot match anything is named once on stderr and the run goes on.
  An absolute path typed in another case than the disk stores it (macOS,
  Windows) excludes the entry anyway, an absolute glob written through a
  symlink (`/alias/*.txt`, macOS `/tmp`) is made relative too — names
  read from the disk match literally even when they hold `[` or `*`, a
  spelling the filesystem itself pairs with the stored name (final sigma,
  NFC for NFD) names that entry, and a typed pattern is glob syntax only
  (`data[1]` is a class naming `data1`) — and on Windows `\` in a relative
  pattern is a separator (`.\cache`, `cache\`), while elsewhere a typed
  escape (`a\*b`) is sent in a form every peer reads alike. An absolute
  path naming an entry the source stores under several names (a hard
  link) excludes every one of them and says so once on stderr. Under
  `mirror`, an excluded entry the destination stores in another spelling
  (`dst/Cache` for an excluded `src/cache`, `dst/x/ς` for an excluded `σ`,
  `dst/x/Cache` for `**/cache`) is out of the deletion scope too, and so
  is the directory holding it. The source also sends paths its glob
  excludes pruned; the destination protects its own spellings of those
  entries. Glob text keeps its typed class members, and `**` followed by
  a crossing glob keeps bounded matcher state in deep trees.
  Excluded directories are pruned, never read, so an unreadable one no
  longer leaves a mirror's scan incomplete. `*.log`, `**/*.log`, `dir/**`
  and exact relative paths match as before. (`blit-core`: `FilterInputs`
  gained `source_root`.)
- A `--detach` job that failed on the daemon showed only
  `delegated_pull handler failed` in `jobs list`; the reason reached the
  job's log alone. The recents record now carries the handler's own
  error, the same text the log records, so `blit jobs list <host>` says
  why (for example `FAILED: delegated transfer: session MODULE_UNKNOWN:
  module 'nosuchmod' not found`); the final subscribe event carries it
  too.

## [0.1.3] - 2026-08-20

Consolidation and self-tuning: the workspace is now three crates with
`blit-core` as the embeddable platform library, every install channel is
live (Homebrew, winget, Scoop, AUR, cargo, GitHub Releases), and
transfers record per-route performance history and warm-start their
tuning from it instead of re-learning every run. Covers all work landed
since `v0.1.2` (tagged 2026-08-08).

### Workspace consolidated to three crates

- `blit-app` and `blit-console-core` are folded into `blit-core`, the
  single platform crate (published on crates.io); the gRPC proto now
  ships inside it. `blit-tui`, `blit-gui`, and `blit-prometheus-bridge`
  are removed: Blit in this repo is the CLI plus the daemon, and UIs are
  developed out of tree. Shipped binaries are unchanged (`blit`,
  `blit-daemon`).
- On crates.io the CLI crate is named `blit-transfer` (the installed
  command is still `blit`).

### Install channels

- Live channels: Homebrew (`roethlar/blit/blit-bin`), winget
  (`Roethlar.Blit`), Scoop, AUR (`blit`, `blit-bin`), cargo
  (`blit-transfer`, `blit-daemon`), and GitHub Releases. The release
  pipeline updates the bot-maintained channels automatically on tag
  publish.

### Adaptive tuning from per-route performance history

- Every transfer session records per-route performance history (schema
  v3 with route identity, serialized writer, atomic compaction), on the
  client and on the daemon side, including remote client sessions and
  delegated coordinators.
- Settled tuning dials persist as per-route seeds: later runs warm-start
  the checker dial and session worker counts from those seeds, then keep
  adapting up and down under load instead of re-learning from scratch.
- Diagnostics report merged daemon + operator perf history with origin
  labels, so telemetry reflects both ends of a route.

### Protocol safety

- A session now refuses a peer with a mismatched protocol contract
  version up front instead of failing mid-transfer, and `blit scan`
  surfaces the protocol version.
- A local destination shaped like a daemon address (`host:/path`) gets a
  warning instead of being treated silently as a local path.

### Fixes

- Streamed-receive mtime pinning compared Unix-epoch seconds against
  1601-epoch seconds on Windows; metadata now stamps through the
  retained descriptor, and streamed receives cache parent readiness.
- Per-file error containment follow-ups: the containment decision is
  cached per session and resume-path descriptors are stamped.
- Progress output: the transfer-rate window stops measuring after the
  last payload byte (no decaying tail rates), stall reporting separates
  visible mid-payload stalls from silent tails, and summary colours are
  byte-observable.

## [0.1.2] - 2026-08-08

A patch version number, but not a small release: this covers everything
landed since 0.1.1 (tagged 2026-07-23). The headline items are per-file
failure containment, a large reduction in comparison cost on real mirror
workloads, live terminal progress, code-signed macOS and Windows binaries,
and one user-visible change to what the default comparison checks. Read
"Behavior change" below even if you skip the rest.

### Behavior change: default compare no longer inspects destination streams

Every run — including a no-op run over an already-mirrored tree — used to
ask the destination whether each file that already matched by size and
modification time also had matching Windows named `$DATA` streams. That
check is gone from the default comparison.

- The default comparison is now size + modification time only. A stray or
  altered named stream on an otherwise size/mtime-matched destination file
  can go undetected until a run made with `--checksum`.
- `--checksum` is unchanged and still performs the exhaustive per-file
  comparison, streams included.
- Streams are still carried whenever a file's content actually transfers.
  This affects detection of an out-of-band stream change on a file blit
  otherwise considers unchanged — not stream fidelity on copy.
- File attributes are unaffected: they are still compared, and an
  attribute-only divergence is now repaired in place (see Reliability).
- Rationale: the remedy for a detected stream divergence was always
  whole-file replacement, so the check never protected the destination
  data — it only found it sooner in order to overwrite it sooner, and it
  accounted for most of the comparison cost on a converged mirror.

### Reliability: one bad file no longer aborts the whole transfer

Previously a single file blit could not write — locked, permission denied,
an attribute it could not apply — ended the entire transfer, discarding
work already done and everything still queued.

- A file that fails is recorded and skipped; the rest of the transfer
  proceeds. Containment covers single-file paths, streaming receive,
  tar-batched shards, and resume block patching, on both local and remote
  routes.
- Runs that completed with failures print an end-of-run block naming the
  failed files and reasons (capped list, with an elided-count note and a
  re-run hint) and exit with status **2** — distinct from clean success
  (`0`) and from a hard abort, which keeps its own non-zero status.
  `--json` output carries both signals: the status and a `files_failed`
  count with a `failures` list.
- **`move` never deletes a source file whose copy did not land.** This
  gate now covers every move route, CLI and TUI. Re-running converges.
- Attribute-only divergence is repaired in place with no file content
  re-sent. This also fixes mirroring to a default-configuration Samba
  share, which synthesizes a HIDDEN attribute on dot-named files that
  previously could never converge.
- Volume-level problems deliberately stay fatal rather than being
  contained per file: a read-only destination mount or an exhausted volume
  ends the session instead of reporting thousands of individually failed
  files.
- Fixed (Linux/macOS): when a path component was an existing file rather
  than a directory, that could abort a whole batch instead of failing only
  the affected entry.

### Performance

Measured on one real workload — roughly 46,000 files / ~8 GB mirrored to
an SMB share — on the maintainer's hardware. These are that workload's
numbers, not a general guarantee.

- **Converged (no-op) SMB mirror check: 283.92 s → 55.57 s, about 5.1x.**
  This is comparison cost, from four changes together: reusing file
  metadata already read during enumeration instead of re-reading it per
  file, one directory scan per destination directory instead of one stat
  per file, a self-tuning concurrency level for the comparison stage, and
  dropping the destination stream check described above.
- **Local-to-local mirror of the same tree: 17.68 s → 8.70 s, about 2x**,
  from running the apply stage's writes in parallel instead of on one
  worker.
- All of it is automatic. No configuration was added and none is
  available: blit works these values out at runtime.

### CLI and terminal output

- Running with `-p` shows one stable in-place progress row — phase, files
  and bytes so far, current file — instead of a spinner that other output
  could scroll away. `-v` per-file lines scroll cleanly above it, and
  warnings no longer erase it.
- The phase names tell the truth about what is happening (enumerating,
  comparing, copying, deleting), and a `--dry-run` never claims to delete.
- The live row and the failure block are colour-coded. Colour is disabled
  automatically for `NO_COLOR`, `TERM=dumb`, non-interactive output, and
  `--json`; redirected output is byte-identical to before. There is no
  `--color` flag and no theming.
- The end-of-run summary separates files copied from files repaired, and
  labels its transfer rate as a whole-run average.
- The enumeration heartbeat on long scans is now quiet by default and
  audible under `--verbose` or `-p`, on both local and remote push routes.

### Packages, signing, and compatibility

- **macOS and Windows binaries in the release archives are code-signed for
  the first time.** macOS: Developer ID Application signature with
  hardened runtime and a secure timestamp, and the binaries are notarized
  by Apple. Windows: Authenticode via Azure Trusted Signing with an
  RFC 3161 timestamp. Linux binaries are not signed.
- Two honest caveats about that signing:
  - **Windows SmartScreen may still warn.** The signature is genuine and
    verifiable, but SmartScreen's "reputation" is earned from download
    volume over time, so a fresh certificate can still produce a warning
    on first download. Check the publisher in the file's Digital
    Signatures tab rather than relying on the absence of a prompt.
  - **The macOS notarization ticket is not stapled**, because a flat
    executable has no bundle to hold one. Gatekeeper resolves the ticket
    online instead, so a first run on a machine with no network path to
    Apple can still be blocked even though the binary is notarized.
- Releases are now built, signed, smoke-tested, and attached to the tag by
  CI rather than uploaded by hand. Publication is atomic: all three
  platform legs must succeed or no release is created or modified at all.
- Archive contents are unchanged in shape: `blit` and `blit-daemon` for
  `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, and
  `x86_64-pc-windows-msvc`, each archive with a SHA-256 sidecar and the
  exact source commit in `BUILD.txt`.
- Both executables report the same `0.1.2+<commit>` build identity, and
  remote sessions still refuse peers whose build identity differs. The
  wire contract version moved 5 → 6 (the summary now carries the failure
  report), so a 0.1.2 peer will not transfer with a 0.1.1 peer.

### Not in this release

Named here because the code is present in the tree and could otherwise be
mistaken for a shipped feature:

- **There is no GUI, and no new TUI.** Work on the Blit Console has begun
  as a library crate (`blit-console-core`: endpoint model, browse state,
  message/update loop, LAN daemon discovery, remote daemon browse), but no
  binary depends on it and none of it is reachable from any command. It
  ships in the source tree, not in any user-facing surface.
- Specifically, the daemon discovery and remote-browse functions inside
  that crate are **not** a new user feature. The shipped ways to find and
  browse daemons are the ones 0.1.1 already had and they are unchanged:
  `blit scan` (mDNS), `blit list <host>`, and `blit ls <host:module/path>`.
- The legacy TUI's F3 pane gained an internal picker mode with no caller
  and no keybinding — nothing opens it. TUI behavior is unchanged.
- Some default-off timing instrumentation was added for latency
  diagnostics. It is off unless explicitly enabled and changes nothing
  about a normal run.

### Known limitations

- **Non-UTF-8 source filenames fail to transfer.** A filename that is
  valid on Linux/ext4 but not valid UTF-8 is corrupted in blit's internal
  path handling. On LOCAL transfers the failure is contained to that one
  file (the run continues and exits 2, per Reliability above). On REMOTE
  transfers it is **not** contained: the corrupted path can fail payload
  preparation at the source and abort the whole session. The only current
  workaround is renaming the affected files.
- **`--exclude` only matches source-relative paths, and a directory
  pattern does not match that directory's contents.** An absolute path, or
  a bare directory name meant to exclude everything beneath it, silently
  matches nothing — the pattern is accepted and no warning is issued. Use
  a source-relative glob with an explicit subtree wildcard, e.g.
  `--exclude '.java/**'` rather than `--exclude .java`.
- Blit still has no built-in TLS and no user authentication. Module access
  controls and per-session data-plane tokens are not an authentication
  system. Run the daemon only on a trusted network or through an
  operator-managed VPN or SSH tunnel.
- Throughput is not a release claim. Hardware ceiling work, small-file
  tuning, and zero-copy receive remain open.
- Cross-OS daemon transfers were not smoke-tested as a matrix for this
  release. Automated testing covers all three platforms and same-OS
  loopback daemon transfers; the six directed cross-OS pairs were not run.

## [0.1.1] - 2026-07-23

### Packages and compatibility

- Release archives contain `blit` and `blit-daemon` for
  `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, and
  `x86_64-pc-windows-msvc`; each archive has a SHA-256 sidecar and embeds the
  exact source commit in `BUILD.txt`.
- Both executables report the same exact `0.1.1+<commit>` build identity.
  Remote sessions require identical build identities and refuse mixed builds
  before transferring data.
- Packaged-release validation checks safe extraction, checksum and build
  identity, CLI/daemon startup, one tiny local copy, and one tiny loopback
  remote copy with exact byte comparison and bounded teardown.

### Transfer correctness and operation

- Local, push, pull, and remote-to-remote operations now use one role-based
  transfer session instead of separate direction-specific transfer engines.
- Windows file attributes and named `$DATA` streams are preserved across
  supported local, TCP, in-stream, tar-batched, and resumed transfers. A
  non-Windows destination refuses Windows metadata unless the operator
  explicitly selects the warned metadata-drop option.
- Transfer progress now carries declared and completed file/byte totals, live
  served and delegated byte counts, and the final carrier through daemon state,
  events, persisted recent rows, CLI output, and TUI output.
- Retry re-runs destination comparison and skips files that already completed;
  `--resume` additionally enables block-level continuation for eligible partial
  files in every transfer layout.
- Failure handling now preserves the first actionable file/worker fault across
  shutdown races, bounds network and child-process waits, and reports daemon
  startup diagnostics without blocking on stderr.

### Security and known limitations

- Blit has no built-in TLS and no user authentication. Module access controls
  and per-session data-plane tokens are not an authentication system. Run the
  daemon only on a trusted network or through an operator-managed VPN or SSH
  tunnel.
- These packages are correctness- and smoke-tested on the three listed target
  triples. Hardware throughput ceilings are not release claims. Mac-to-Mac
  Thunderbolt testing, further small-file tuning, and zero-copy optimization
  remain post-release work.

## [0.1.0] - 2026-05-31

### Transfer Engine
- Local copy, mirror, and move operations with async orchestrator
- Remote push/pull via hybrid TCP data plane + gRPC control plane
- Remote-to-remote transfers (`blit copy server1:/mod/ server2:/mod/`)
- Block-level resumable transfers with Blake3 hashing (`--resume`)
- Multiplexed TCP data plane with auto-tuned stream counts
- Small file batching via tar shards (parallel unpacking on daemon)
- Async read-ahead pipeline with buffer pool (double-buffered I/O)
- Streaming manifest exchange for arbitrarily large file sets
- Adaptive performance predictor using online gradient descent

### Platform Support
- **macOS**: `clonefile()` CoW, FSEvents change journal, `statfs` FS detection
- **Linux**: `copy_file_range()`, metadata snapshot change journal, `statfs` FS detection
- **Windows**: `CopyFileExW`, USN Change Journal, ReFS block clone (when privileged)
- Filesystem capability probing for 12+ filesystem types (APFS, btrfs, XFS, ext4, ZFS, NFS, CIFS, NTFS, ReFS, etc.)
- Device-keyed capability cache

### CLI (`blit`)
- Commands: `copy`, `mirror`, `move`, `scan`, `list`, `du`, `df`, `rm`, `find`
- `diagnostics perf` for performance history management
- Progress spinner (`--progress`), verbose output (`--verbose`)
- `--dry-run`, `--checksum`, `--force-grpc`, `--workers`
- Destructive operations prompt unless `--yes` is supplied

### Daemon (`blit-daemon`)
- TOML configuration with `[[module]]` exports
- mDNS service discovery (`_blit._tcp.local.`)
- Admin RPCs: ListModules, List, Find, DiskUsage, FilesystemStats, CompletePath, Purge
- Hybrid transport: TCP data plane negotiation with gRPC fallback
- `--root` default export, `--no-mdns`, `--force-grpc-data`

### Admin Utilities (built into `blit`)
- Commands: `scan`, `list-modules`, `ls`, `find`, `du`, `df`, `rm`, `completions`, `profile`
- `--json` output for all inspection commands
- Human-readable byte formatting in `df` output
- Local path support for `ls`
- `blit list <bare-host>` smart-dispatches to module listing; `blit list <module/path>` falls through to `ls`
- `find --pattern <GLOB>` uses POSIX shell-glob syntax (`*`, `?`, `[abc]`, `**/`); `*` does not cross `/`. Pattern matches against both the relative path and the file-name basename so `*.csv` finds nested entries.
- `blit completions shell <SHELL>` generates static bash/zsh/fish/powershell/elvish completion scripts via `clap_complete`; pipe to your shell's completion directory.
- `blit completions remote <PREFIX>` is the existing daemon-backed remote-path completion; called internally by the generated shell scripts.
- Originally a separate `blit-utils` binary; merged into `blit` for a single install/distribution surface

### Performance History
- JSONL storage with schema versioning (v0/v1 migration)
- Capped at ~1 MiB with rotation
- Adaptive predictor with per-profile coefficients
- `blit diagnostics perf` for inspection and management

### Documentation
- Man pages: `blit(1)`, `blit-daemon(1)`
- Architecture guide (`docs/ARCHITECTURE.md`)
- Daemon configuration guide (`docs/DAEMON_CONFIG.md`)
- Performance roadmap (`docs/PERFORMANCE_ROADMAP.md`)

### Testing
- Integration tests: admin verbs (10), admin commands (21, in `crates/blit-cli/tests/blit_utils.rs`), remote transfers, transfer edges, parity, resume, move, remote-to-remote
- Unit tests: predictor regression (9), schema versioning (7), filesystem probing (7), mirror planner, checksum, enumeration
- GitHub Actions CI: fmt/clippy checks, tri-platform tests (Linux/macOS/Windows), release artifact builds

### Security
- Path traversal protection
- Block size limits
- Token verification (placeholder)
- Module-level read/write permissions
- No built-in TLS; operators use SSH tunnels, VPN, or reverse proxy

### Known Limitations
- TCP data plane throughput not yet benchmarked at 10+ Gbps (implementation complete, hardware testing pending)
- No built-in TLS encryption
- No authentication beyond module-level access control
- Windows ReFS block clone requires SeManageVolumePrivilege
