use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Appended to `--help` (not `-h`) for copy/mirror/move so the three
/// semantic rules that bit real users are visible without a manpage trip.
const PATH_SEMANTICS_HELP: &str = "\
PATHS (rsync-style trailing-slash semantics):
  blit copy SRC/  DEST/   merge SRC's contents into DEST (no basename nesting)
  blit copy SRC   DEST/   nest SRC under DEST  -> DEST/<basename(SRC)>
  blit copy SRC   DEST    if DEST exists as a dir: nest; else DEST becomes the copy
  blit copy f.txt DEST/   DEST/f.txt (into the directory)
  blit copy f.txt new.txt rename (when new.txt does not exist)

A trailing slash on SRC means \"copy the contents\". Without one, the basename is
appended when DEST is (or ends in) a directory; otherwise DEST is the exact
target path. See blit(1) for the full table.

A SRC that is a symbolic link, with nothing after it, is the link itself - dangling
or not, wherever it points: it is carried as a link, named at DEST as a file is.
With a trailing slash, SRC is what the link points to, and move refuses it. (A
Windows source does not send links yet: there SRC is what the link points to.)";

/// TRANSFER_RULINGS T5 (AC-7): which files a transfer sends, in the `--help`
/// of `copy` and `mirror` — the default comparison and what a destination of
/// coarser times means for it (T1), two names that are one file at the
/// destination (T2), and a destination name that is a link, with
/// `--resume`'s difference; and (TREE_FIDELITY D9, D10, slice 4) what is
/// not carried. The manual says each in full.
const WHICH_FILES_HELP: &str = "\
WHICH FILES ARE SENT:
  A file is sent when the destination has no file of its name, or one of
  another size, or one of the same size whose modification time differs,
  counted in whole seconds - older or newer. Otherwise it is up to date, and
  neither file is read. (A destination that keeps coarser times, as FAT does,
  has such files sent again on every run: use --size-only there.)
  Two source names that are one file at the destination - A and a on a disk
  that ignores case, or two hard links to one file there - are written once:
  the other is reported as not copied, and the exit status is 2.
  A destination name that is a hard link, or a link to a place inside the
  destination, is written through: the other name shows the new contents.
  With --resume, on Linux and macOS, a file that has a second name is
  replaced by a fresh file instead.
  A symbolic link is carried as a link: it is made again at the
  destination holding the same target, and is never followed. Links are
  made on Linux only for now: a Windows or macOS destination says each it
  does not make (exit 2), and a Windows source does not send them yet.
  A FIFO, a socket or a device is not carried: it is counted by kind and
  said (-v names each), and the exit status is 2. mirror keeps what stands
  at its name at the destination. See blit(1).";

/// EXCLUDE_CASE_MATCHING slice 4 (AC-7, AC-10): how a pattern is read, in
/// the `--help` of the verbs that take patterns — `copy`, `mirror` and
/// `check`; `move` takes none and is not shown it.
const PATTERN_HELP: &str = "\
PATTERNS (--exclude, --include, and the files of --exclude-from / --include-from):
  A pattern matches exactly as typed: *cache names cache and not Cache, on
  every machine. --ignore-case ignores capital letters in every pattern of the
  run. ? and a [class] match one byte, with or without it: ?.txt does not name
  \u{e9}.txt, and a class cannot hold such a letter - write {a,\u{e9}}.txt, not
  [a\u{e9}].txt.";

/// LIST_JOBS rules 1-11, 13 (AC-13): what a list is and what a command
/// given one does, in `copy --help`.
const LIST_HELP: &str = "\
A LIST OF FILES (--files-from FILE):
  A list saves a job and copies nothing until it is run - with --now, at once.
  The list is read once, on this machine, and each line looked up in the
  source; the job keeps what it found, not the list, and runs the same after
  the list is gone. The command says what the list became, the job's name
  (--save NAME, or the verb and the time: copy_2026-11-27_15-22-08), the
  command that runs it (blit jobs run NAME) and the one that lists jobs.
  A line is a path exactly as written, spaces included: relative to the
  source, or a full path inside it. A line starting with # is a comment
  (name a file that starts with # as ./#name); an empty line is passed over.
  A folder is the folder and everything in it, as it stands when the job
  runs; a line inside a listed folder is part of it. A link is taken as the
  link itself. A line that names nothing, lies outside the source or inside
  the destination, climbs above it, or names what no transfer carries is
  skipped with its line number and why, and the exit status is 2. With --now
  and a line skipped, blit asks first (-y runs without asking). The job's
  filters apply to what the list names. A list is UTF-8 text, or UTF-16 or
  UTF-8 with a byte-order mark; anything else is refused whole. A name that
  holds a line break cannot be listed. Between two local paths only, for now.";

/// Appended to `blit check --help` so the equivalence model is
/// discoverable. F12 of docs/reviews/codebase_review_2026-05-01.md.
const CHECK_SEMANTICS_HELP: &str = "\
EQUIVALENCE MODEL:
  blit check verifies that a destination tree matches what `blit copy` or
  `blit mirror` would have produced — not full filesystem equivalence.

  Compared:    Regular files (by size+mtime, or hash with --checksum).
               Directories, by their presence - the empty ones too: one a
               copy would carry that the destination lacks is missing on
               the destination; one the destination has where the source
               has nothing is missing on the source.
               Symbolic links, by the target each holds, never followed:
               a link whose target differs is a difference, and one only
               one side has is missing on the other.
  Skipped:     FIFOs, sockets, devices, and other entries that are no
               file, directory or link. Two trees differing only in those
               will be reported identical.
  Mismatches:  File-vs-directory at the same path produces a diff entry
               on the file side.

If you need full filesystem-tree equivalence (owners, permissions, special
files, etc.), use `diff -r` or a similar tool.";

#[derive(Parser)]
#[command(name = "blit")]
#[command(version = blit_core::transfer_session::session_build_id())]
#[command(about = "A fast file transfer tool")]
#[command(after_help = "Run '<command> --help' for detailed options on each command.")]
pub struct Cli {
    /// Override the configuration directory for this invocation
    #[arg(long, global = true, value_name = "PATH")]
    pub config_dir: Option<PathBuf>,

    /// Diagnostics only: write internal byte-path counters to this
    /// file (one `<event> <value>` line per record). Used by the
    /// integration tests and `scripts/bench_remote_remote.sh` to
    /// assert byte-path isolation; not intended for operator use.
    /// Replaces the pre-0.1.1 `BLIT_TEST_COUNTER_FILE` env var
    /// (audit-l39: env vars are out for app + diagnostic config).
    ///
    /// `hide_short_help = true` hides this flag from the short `-h`
    /// summary; it still appears in the full `--help` output so it's
    /// discoverable for troubleshooting.
    #[arg(long, global = true, value_name = "PATH", hide_short_help = true)]
    pub diagnostics_counter_file: Option<PathBuf>,

    /// Diagnostics only (cr-fix2-2): cap how many requested-but-unscanned
    /// paths a retry scan names on the wire, so an integration test can
    /// force the unnamed-remainder path. Not intended for operator use.
    #[arg(long, global = true, value_name = "N", hide = true)]
    pub diagnostics_scan_failure_name_cap: Option<usize>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Copy files between local and/or remote locations (rsync-style slash semantics)
    #[command(after_long_help = format!("{PATH_SEMANTICS_HELP}\n\n{WHICH_FILES_HELP}\n\n{PATTERN_HELP}\n\n{LIST_HELP}"))]
    Copy(TransferArgs),
    /// Mirror a directory, deleting extraneous files at destination (rsync-style slash semantics)
    // mirror-list-deletes-unlisted: `mirror` takes no `--files-from` — a
    // mirror read through a list deleted what the list did not name — and
    // refuses it by name (`transfers::reject_mirror_list`); its help does
    // not offer it. It still parses, which is what lets the refusal say why
    // and what to use instead.
    #[command(after_long_help = format!("{PATH_SEMANTICS_HELP}\n\n{WHICH_FILES_HELP}\n\n{PATTERN_HELP}"))]
    #[command(mut_arg("files_from", |arg| arg.hide(true)))]
    // LIST_JOBS slice 2: `--now` runs a list's job, and `mirror` takes no list.
    #[command(mut_arg("now", |arg| arg.hide(true)))]
    Mirror(TransferArgs),
    /// Move files (copy, then remove from the source what was carried; rsync-style slash semantics)
    // TRANSFER_RULINGS T4 (D-2026-11-27-4): `move`'s help offers only what
    // `move` takes. Each option hidden here but the last is refused by name
    // on every `move` (`transfers::reject_move_options`), in its own words;
    // `--delete-scope` is accepted and does nothing, for no move deletes at
    // its destination. They still parse, which is what lets each refusal say
    // why. cr-ecm2-5 hid the case modes and pattern files first.
    #[command(mut_arg("dry_run", |arg| arg.hide(true)))]
    #[command(mut_arg("detach", |arg| arg.hide(true)))]
    #[command(mut_arg("exclude", |arg| arg.hide(true)))]
    #[command(mut_arg("include", |arg| arg.hide(true)))]
    #[command(mut_arg("match_case", |arg| arg.hide(true)))]
    #[command(mut_arg("ignore_case", |arg| arg.hide(true)))]
    #[command(mut_arg("exclude_from", |arg| arg.hide(true)))]
    #[command(mut_arg("include_from", |arg| arg.hide(true)))]
    #[command(mut_arg("files_from", |arg| arg.hide(true)))]
    #[command(mut_arg("min_size", |arg| arg.hide(true)))]
    #[command(mut_arg("max_size", |arg| arg.hide(true)))]
    #[command(mut_arg("min_age", |arg| arg.hide(true)))]
    #[command(mut_arg("max_age", |arg| arg.hide(true)))]
    #[command(mut_arg("ignore_existing", |arg| arg.hide(true)))]
    #[command(mut_arg("null", |arg| arg.hide(true)))]
    #[command(mut_arg("force", |arg| arg.hide(true)))]
    #[command(mut_arg("ignore_times", |arg| arg.hide(true)))]
    #[command(mut_arg("size_only", |arg| arg.hide(true)))]
    #[command(mut_arg("delete_scope", |arg| arg.hide(true)))]
    #[command(mut_arg("now", |arg| arg.hide(true)))]
    Move(TransferArgs),
    /// Discover daemons advertising via mDNS
    Scan(ScanArgs),
    /// List modules exported by a remote daemon
    ListModules(ListModulesArgs),
    /// List a path on a daemon, as `ls` does
    ///
    /// What the Unix `ls` does, on the daemon's own disk in one request
    /// (or on this machine, for a local path): names one per line, sorted
    /// as ls sorts them (`A`, `a`, `b`), those beginning with `.` hidden.
    /// A path that is no directory is one line, the path as typed. -l
    /// prints, after a `total` line, the letter of what each entry is
    /// (`-` a file, `d` a directory, `l` a link), its size, when it was
    /// last written and its name, a link with ` -> ` and where it points;
    /// it has no permission, link-count, owner or group columns — a
    /// listing does not carry them. A link to a directory is listed into,
    /// as ls does, unless -l is given or the path ends in `/`. What cannot
    /// be listed is reported as ls reports it: exit status 2 for the path
    /// itself, 1 for an entry. A bare host lists its modules.
    #[command(alias = "list")]
    Ls(ListArgs),
    /// Disk usage of a path on a daemon, as `du` reports it
    ///
    /// What the Unix `du` does, on the daemon's own disk and in one
    /// request: one line per directory, deepest first and the path given
    /// last, each SIZE<TAB>PATH with the size in 1K blocks of allocated
    /// space (a file's length rounded up to 1K where the daemon runs on
    /// Windows). A file with several hard links is counted once; a
    /// symbolic link is never followed; a file given as the path prints
    /// its own line. The options are du's — -a, -s, -d N (--max-depth=N),
    /// -h — and any other is refused. An entry the daemon cannot read is
    /// reported as du reports it and makes the exit status 1; the rest is
    /// still printed.
    Du(DuArgs),
    /// Free space on the filesystem that holds a path on a daemon, as `df` reports it
    ///
    /// What the Unix `df -k` does for the path given, on the daemon's own
    /// disk: the size, used and available space of the filesystem that
    /// holds THAT path — a path below the module that sits on another
    /// mount reports that mount — as `Filesystem 1K-blocks Used Available
    /// Use%`, with the path as typed in the first column. -h prints
    /// human-readable sizes; any other option is refused.
    Df(DfArgs),
    /// Remove paths on a daemon, as `rm` does
    ///
    /// What the Unix `rm` does, on the daemon's own disk and in one
    /// request per daemon: a directory needs -r (-R, --recursive), a path
    /// that is not there is an error unless -f, the other paths are still
    /// processed, and the exit status is 0 only when every path is gone.
    /// Nothing is printed on success; each entry that could not be removed
    /// is reported as rm reports it. A symbolic link is treated as rm
    /// treats it: named plainly, or met inside a directory being removed,
    /// it is removed as the link and never followed; on the way to a path,
    /// or named with a `/` after it, it is followed — but never out of the
    /// module, which is refused, and a link to the module itself is the
    /// module. A daemon on Windows removes nothing through a link named
    /// with a `/` after it, and refuses one named plainly that leads out
    /// of the module. A wildcard in a path is not expanded. Unlike rm, it asks
    /// once before anything is removed, as `mirror` and `move` do; -y
    /// skips the question, and so does -f — and when no answer can be
    /// read, nothing is removed and the exit status is 1. A whole module,
    /// and a read-only module, are refused.
    Rm(RmArgs),
    /// Search a path on a daemon, as `find` does
    ///
    /// What the Unix `find` does, walked on the daemon's own disk in one
    /// request: `blit find PATH [-name PATTERN] [-iname PATTERN]
    /// [-type f|d|l] [-maxdepth N] [-size [+|-]N[c|k|M|G]] [-mtime [+|-]N]
    /// [-delete]`. One path per line, each beginning with PATH as typed,
    /// for every entry all the tests given hold for — PATH itself
    /// included. -name matches an entry's own name with `*`, `?`, `[...]`
    /// and `\` as find does (a leading dot is matched like any character;
    /// quote the pattern from the shell); -iname ignores case as find
    /// does. -size counts in units rounded up — 512 bytes with no letter,
    /// `c` bytes, `k`, `M`, `G` — and -mtime in whole days, as find counts
    /// them; `+N` is more than N, `-N` less. A symbolic link is listed and
    /// never followed. An entry the daemon cannot read is reported as find
    /// reports it and makes the exit status 1; the rest is still listed.
    ///
    /// -delete removes what the tests hold for instead of listing it:
    /// what is in a directory before the directory, a directory only when
    /// that leaves it empty, and it goes on past what it cannot remove,
    /// reporting it. It must be the LAST word — in find a test written
    /// after it does not limit it — and it asks once before anything is
    /// removed; -y skips the question. The same expression without it
    /// lists what it would try to remove. A link on the way to PATH, and
    /// PATH itself when it is a link typed with a `/` after it, is
    /// followed as find follows it — but never out of the module, which
    /// is refused. A daemon on Windows refuses -delete of a PATH reached
    /// through a link, removes nothing through one typed with a `/` after
    /// it, and refuses a PATH that is a link out of the module.
    ///
    /// Any other test, action or operator of find is refused by name
    /// before anything is asked of the daemon.
    Find(FindArgs),
    /// Fetch remote path completions for interactive shells
    Completions(CompletionArgs),
    /// Show local performance history summary
    Profile(ProfileArgs),
    /// Compare two trees by size+mtime or hash (no transfer — read-only verification)
    Check(CheckArgs),
    /// Diagnostics and tooling commands
    Diagnostics {
        #[command(subcommand)]
        command: DiagnosticsCommand,
    },
    /// Inspect transfer jobs and their logs, on this machine or a daemon
    Jobs {
        #[command(subcommand)]
        command: JobsCommand,
    },
}

#[derive(Subcommand)]
pub enum JobsCommand {
    /// List the jobs run on this machine, or a daemon's active and recent
    /// transfers
    List(JobsListArgs),
    /// Cancel an active transfer on a remote daemon
    Cancel(JobsCancelArgs),
    /// Watch an active transfer until it completes
    Watch(JobsWatchArgs),
    /// Show a job's log — every file copied, deleted and failed, with phase
    /// times — from this machine, a log file, or a daemon
    Log(JobsLogArgs),
    /// Keep a job run on this machine as a saved job
    Save(JobsSaveArgs),
    /// Show, set or replace a saved job's note: your own description of it
    Note(JobsNoteArgs),
    /// Write a job run on this machine, or a saved job, to a file
    Export(JobsExportArgs),
    /// Run a saved job, or a job file, again
    Run(JobsRunArgs),
    /// Delete a saved job
    Delete(JobsDeleteArgs),
    /// Send again only the files a job run on this machine failed to send
    Retry(JobsRetryArgs),
}

#[derive(Args, Clone, Debug)]
pub struct JobsRetryArgs {
    /// A job run on this machine, as `blit jobs list` shows it, or a job
    /// file written with its run, given as a path (`./job.json`; written by
    /// `--export` or `blit jobs export <job-id>`)
    #[arg(value_name = "JOB|FILE")]
    pub job: String,
}

#[derive(Args, Clone, Debug)]
pub struct JobsSaveArgs {
    /// A job run on this machine, as `blit jobs list` shows it
    pub job_id: String,
    /// The name to keep it under
    #[arg(value_parser = parse_job_name)]
    pub name: String,
    /// Keep TEXT as the saved job's note: your own description of it
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,
}

/// LIST_JOBS rule 12: `blit jobs note NAME [TEXT]`.
#[derive(Args, Clone, Debug)]
pub struct JobsNoteArgs {
    /// The saved job
    pub name: String,
    /// The job's new note, in place of the one it has; "" removes it.
    /// Without TEXT, the note is shown
    #[arg(value_name = "TEXT")]
    pub text: Option<String>,
}

#[derive(Args, Clone, Debug)]
pub struct JobsExportArgs {
    /// A job run on this machine, or a saved job's name
    #[arg(value_name = "JOB|NAME")]
    pub job: String,
    /// The file to write it to
    pub file: PathBuf,
}

#[derive(Args, Clone, Debug)]
pub struct JobsRunArgs {
    /// A saved job's name, or a job file given as a path (`./job.json`;
    /// written by `--export` or `blit jobs export`)
    #[arg(value_name = "NAME|FILE")]
    pub job: String,
}

#[derive(Args, Clone, Debug)]
pub struct JobsDeleteArgs {
    /// The saved job to delete
    pub name: String,
}

/// A saved job's name, checked as the command line reads it.
fn parse_job_name(name: &str) -> Result<String, String> {
    match blit_core::job_record::job_name_problem(name) {
        None => Ok(name.to_string()),
        Some(problem) => Err(problem.to_string()),
    }
}

#[derive(Args, Clone, Debug)]
pub struct JobsListArgs {
    /// Remote host (e.g. server or server:port); without one, the jobs run
    /// on this machine
    pub remote: Option<String>,
    /// Maximum number of recent transfers to return. 0 means
    /// the daemon's default (50), or every job kept on this machine.
    #[arg(long, default_value_t = 0)]
    pub recent_limit: u32,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug)]
pub struct JobsWatchArgs {
    /// Remote host (e.g. server or server:port)
    pub remote: String,
    /// Transfer id to watch — typically obtained from
    /// `blit jobs list <remote>` or the `--detach` output.
    pub transfer_id: String,
    /// Maximum wall-clock seconds to watch before giving up.
    /// 0 = wait forever. Useful for scripts that don't want
    /// to hang on a stuck transfer.
    #[arg(long, default_value_t = 0)]
    pub timeout_secs: u64,
    /// Output as JSON-Lines (one object per stream update,
    /// plus a final outcome line). Default is a
    /// human-readable stream.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug)]
pub struct JobsCancelArgs {
    /// Remote host (e.g. server or server:port)
    pub remote: String,
    /// Transfer id to cancel — typically obtained from
    /// `blit jobs list <remote>`.
    pub transfer_id: String,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug)]
pub struct JobsLogArgs {
    /// A remote host (e.g. server or server:port) followed by a job ID; or,
    /// alone, a job run on this machine (as `blit jobs list` shows it) or a
    /// log file given as a path (`./run.jsonl.gz`)
    #[arg(value_name = "HOST|JOB|FILE")]
    pub target: String,
    /// The job ID on that host — as `blit jobs list <host>` or `--detach`
    /// shows it
    #[arg(value_name = "JOB_ID")]
    pub job_id: Option<String>,
    /// Print the log's JSON lines as stored instead of text
    #[arg(long)]
    pub json: bool,
    /// Only the log the daemon kept in this role (a daemon that was both
    /// ends of a job keeps one log per role)
    #[arg(long, value_enum)]
    pub role: Option<LogRole>,
}

/// The part a daemon played in a job, for `blit jobs log --role`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogRole {
    Initiator,
    Source,
    Destination,
}

#[derive(Subcommand)]
pub enum DiagnosticsCommand {
    /// Manage performance history capture (enable/disable/clear)
    Perf(PerfArgs),
    /// Emit a diagnostic snapshot for a SRC -> DEST invocation (no transfer performed)
    Dump(DiagnosticsDumpArgs),
}

#[derive(Args, Clone, Debug)]
pub struct DiagnosticsDumpArgs {
    /// Source path or remote endpoint (same syntax as `blit copy`)
    pub source: String,
    /// Destination path or remote endpoint (same syntax as `blit copy`)
    pub destination: String,
    /// Emit JSON instead of the default human-readable report
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug)]
pub struct PerfArgs {
    /// Number of recent records to display (0 = all)
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
    /// Enable performance history capture
    #[arg(long, conflicts_with = "disable")]
    pub enable: bool,
    /// Disable performance history capture
    #[arg(long, conflicts_with = "enable")]
    pub disable: bool,
    /// Remove the stored performance history file
    #[arg(long)]
    pub clear: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug, Default)]
#[command(after_long_help = PATH_SEMANTICS_HELP)]
pub struct TransferArgs {
    /// Source path or remote endpoint (host:/module/path).
    ///
    /// Trailing slash means "copy contents" (merge). Without a trailing slash,
    /// the source directory is nested under the destination (if destination is
    /// a container) or used as the exact target (otherwise).
    pub source: String,
    /// Destination path or remote endpoint.
    ///
    /// Trailing slash means "into this directory" (container). See `blit(1)`
    /// for the full rsync-style resolution rules.
    pub destination: String,

    // -- Common options (no heading — rendered in the default "Options"
    // section so first-time users see them at the top).
    /// Perform a dry run without making changes
    #[arg(long)]
    pub dry_run: bool,
    /// Emit detailed transfer diagnostics
    #[arg(long, short = 'v')]
    pub verbose: bool,
    /// Show an interactive progress indicator.
    ///
    /// Auto-enabled when stdout is a TTY (and --json is not set) so
    /// interactive users get feedback by default; piping/redirecting
    /// stdout disables it so scripts aren't affected. Use this flag to
    /// force-enable when stdout is not a TTY (e.g. under `tee`).
    #[arg(long, short = 'p')]
    pub progress: bool,
    /// Skip confirmation prompt for destructive operations (mirror deletions, move)
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Output as JSON. With -p, emits NDJSON progress to stderr. Final
    /// transfer summary is written to stdout as a JSON object.
    #[arg(long)]
    pub json: bool,

    // -- Comparison options: how blit decides which files to transfer.
    /// Force checksum comparison of files (slower but more accurate)
    #[arg(long, short = 'c', help_heading = "Comparison")]
    pub checksum: bool,
    /// Compare only by size, ignoring modification time
    #[arg(long, conflicts_with = "checksum", help_heading = "Comparison")]
    pub size_only: bool,
    /// Transfer all files unconditionally, ignoring size and modification time
    #[arg(long, conflicts_with_all = ["checksum", "size_only"], help_heading = "Comparison")]
    pub ignore_times: bool,
    /// Skip files that already exist on the destination (regardless of
    /// differences). A write that fails under it removes the partial file it
    /// made, so a retry starts that file again; a partial that cannot be
    /// removed is kept, and the file is reported as not copied
    #[arg(long, conflicts_with = "force", help_heading = "Comparison")]
    pub ignore_existing: bool,
    /// Transfer every file, whatever the destination already holds
    #[arg(long, help_heading = "Comparison")]
    pub force: bool,
    /// Mirror deletion scope: `subset` (default) deletes only files in the
    /// source filter scope; `all` deletes any destination file absent from
    /// the (filtered) source set, including files that wouldn't have been
    /// transferred in the first place. `all` is destructive — use with
    /// caution.
    #[arg(long, value_name = "SCOPE", default_value = "subset", value_parser = ["subset", "all"], help_heading = "Comparison")]
    pub delete_scope: String,

    // -- Reliability options: recovery + retries.
    /// Continue eligible partial files by block-level comparison, a window at
    /// a time — stopping where what stands at the destination is not the
    /// file's, and sending the rest whole — or, between local paths on Linux,
    /// by a clone where the filesystem makes one; for local, push, pull, and
    /// remote-to-remote transfers
    #[arg(long, help_heading = "Reliability")]
    pub resume: bool,
    /// Discard Windows file attributes and named data streams.
    ///
    /// This is a lossy cross-platform escape hatch. Without it, Blit refuses
    /// to copy Windows metadata to a destination that cannot preserve it.
    #[arg(long, help_heading = "Reliability")]
    pub drop_windows_metadata: bool,
    /// Number of end-of-run retry passes over files that failed (0 disables).
    ///
    /// After the main pass, files that could not be transferred — locked,
    /// vanished, changed while being read, or refused at the destination —
    /// are re-scanned and retried, pass after pass, until a pass ends with
    /// no failures or N passes have run. Files still failing after the last
    /// pass are reported. (Distinct from --retry, which re-runs the WHOLE
    /// transfer after a transient failure such as a network drop.)
    #[arg(
        long,
        short = 'R',
        value_name = "N",
        default_value_t = 1,
        help_heading = "Reliability"
    )]
    pub retries: u32,
    /// Seconds to wait before each retry pass (see --retries).
    #[arg(
        long,
        short = 'W',
        value_name = "SECONDS",
        default_value_t = 30,
        help_heading = "Reliability"
    )]
    pub retry_wait: u64,
    /// Diagnostics only: record each retry wait to the counter file instead
    /// of sleeping (integration tests must not sleep for real).
    #[arg(long, hide = true)]
    pub diagnostics_no_retry_wait: bool,
    /// ssc-6 internal: the exact-path set a retry pass is limited to. Set
    /// by the orchestrator between passes, never by a flag.
    #[arg(skip)]
    pub retry_only: Option<std::collections::HashSet<PathBuf>>,
    /// ssc-6 internal: `(pass, of, files)` while a retry pass runs, so the
    /// live row can say so. Never a flag.
    #[arg(skip)]
    pub retry_pass: Option<(u32, u32, usize)>,
    /// JOB_LOGS review cr-jl4fix1-2 internal: a `jobs retry` set's names
    /// that are not UTF-8, as their exact bytes, beside `retry_only`'s
    /// text names. Never a flag.
    #[arg(skip)]
    pub retry_only_raw: Option<std::collections::HashSet<Vec<u8>>>,
    /// cr-r49-1 internal: the entries of `retry_only` (by text) and
    /// `retry_only_raw` (by bytes) that are an entry the run's scan could
    /// not read — read again by the run's own rules, every other the exact
    /// path it is. Never a flag.
    #[arg(skip)]
    pub retry_unread: Option<std::collections::HashSet<PathBuf>>,
    #[arg(skip)]
    pub retry_unread_raw: Option<std::collections::HashSet<Vec<u8>>>,
    /// TREE_FIDELITY D7 (slice 3) internal: the entries of `retry_only`
    /// (by text) and `retry_only_raw` (by bytes) that are a directory's
    /// entry the run could not make — asked for as the directory it is.
    /// Never a flag.
    #[arg(skip)]
    pub retry_directories: Option<std::collections::HashSet<PathBuf>>,
    #[arg(skip)]
    pub retry_directories_raw: Option<std::collections::HashSet<Vec<u8>>>,
    /// The same for `retry_left_in_place`. Never a flag.
    #[arg(skip)]
    pub retry_left_in_place_raw: Option<std::collections::HashSet<Vec<u8>>>,
    /// JOB_LOGS review cr-jl4-1 internal: the paths of a `jobs retry` set
    /// whose failed write left this run's own incomplete copy; under
    /// `--ignore-existing` they are retried apart, as such
    /// (`retry_left`). Never a flag.
    #[arg(skip)]
    pub retry_left_in_place: Option<std::collections::HashSet<PathBuf>>,
    /// cr-ecm12-2, cr-ecm13-1 internal: this pass's `retry_only` paths are
    /// those at which a failed write of this run left its own incomplete
    /// copy. The end that writes copies to one only if nothing stands
    /// there, and keeps and reports a file that does. Never a flag.
    #[arg(skip)]
    pub retry_left: bool,
    /// TRANSFER_RULINGS T2 (a later retry) internal: what the run a `jobs
    /// retry` retries left of each failed entry's place at the destination,
    /// handed to the end that writes, which holds each entry to it. Kept by
    /// every pass of the retry. Never a flag.
    #[arg(skip)]
    pub retry_places: Option<std::sync::Arc<blit_core::claims::RetryPlaces>>,
    /// TRANSFER_RULINGS T2 (a later retry) internal: the names that run
    /// recorded as clashes, which a retry of a copy does not send — carried
    /// as this run's failures from its start. Never a flag.
    #[arg(skip)]
    pub retry_clashes: Option<Vec<blit_core::claims::SameFile>>,
    /// cr-ecm13-2 internal: where the run this one retries put its source —
    /// under the destination by its name, or not. Given, it is not asked
    /// of the filesystem again. Never a flag.
    #[arg(skip)]
    pub destination_nested: Option<bool>,
    /// retry-asks-again internal: what the command says before it starts —
    /// its warnings, and for `mirror` and `move` the question before a
    /// deletion, answered yes — has been said, once, when the command
    /// started; no attempt `--retry` makes, nor any part, says or asks it
    /// again. Never a flag.
    #[arg(skip)]
    pub said_before_starting: bool,
    /// JOB_LOGS jl-2 internal: this command's run, made once per command
    /// and shared by every pass and rerun. Never a flag.
    #[arg(skip)]
    pub run: Option<crate::run_log::CommandRun>,
    /// LIST_JOBS internal: the entries a list resolved to — the job's
    /// selection, which its run is given as the manifest. Set from a saved
    /// job, never by a flag.
    #[arg(skip)]
    pub selection: Option<std::sync::Arc<blit_core::list_jobs::Selection>>,
    /// LIST_JOBS internal: under `--json --now`, what the list became and
    /// the job it was saved as (`list`, `job`), carried into the run's own
    /// one document. Never a flag.
    #[arg(skip)]
    pub list_and_job: Option<std::sync::Arc<serde_json::Value>>,
    /// Re-run the WHOLE transfer up to N times on a transient failure
    /// (network drop, stall timeout). Each retry re-runs destination
    /// comparison, so normal comparison skips files now complete; flags that
    /// force copying still apply. With --resume, eligible partial files
    /// continue at block granularity. 0 (default) disables. For retrying
    /// individual files that failed, see --retries.
    #[arg(
        long,
        value_name = "N",
        default_value_t = 0,
        help_heading = "Reliability"
    )]
    pub retry: u32,
    /// Seconds to wait between retries (see --retry).
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = 5,
        help_heading = "Reliability"
    )]
    pub wait: u64,

    // -- Filtering: restrict which files are eligible for transfer.
    // Filters apply identically to all source/destination combinations
    // (local-local, push, pull, remote-remote) — they live on the
    // pipeline's TransferSource so every path enforces them.
    /// Exclude PATTERN (repeatable): a name matches at any depth, a directory excludes its contents, an absolute path under the source is made relative
    #[arg(long, action = clap::ArgAction::Append, value_name = "PATTERN", help_heading = "Filtering")]
    pub exclude: Vec<String>,
    /// Include only files matching this glob pattern (repeatable). When set,
    /// any include match is required; excludes still apply on top.
    #[arg(long, action = clap::ArgAction::Append, value_name = "PATTERN", help_heading = "Filtering")]
    pub include: Vec<String>,
    /// Match --exclude and --include patterns exactly as typed (the default)
    #[arg(long, conflicts_with = "ignore_case", help_heading = "Filtering")]
    pub match_case: bool,
    /// Ignore capital letters in every --exclude and --include pattern
    #[arg(long, help_heading = "Filtering")]
    pub ignore_case: bool,
    /// Read --exclude patterns from FILE, one per line (repeatable); # starts a comment, [ ] writes a space at an edge
    #[arg(long, action = clap::ArgAction::Append, value_name = "FILE", help_heading = "Filtering")]
    pub exclude_from: Vec<PathBuf>,
    /// Read --include patterns from FILE, one per line (repeatable); # starts a comment, [ ] writes a space at an edge
    #[arg(long, action = clap::ArgAction::Append, value_name = "FILE", help_heading = "Filtering")]
    pub include_from: Vec<PathBuf>,
    /// cr-ecm5-3: what `exclude` resolved to against the source, once,
    /// when the command began (`run_command`) — the filter every pass of
    /// it runs with, and what its warnings and its question describe.
    /// `None` until then; resolved on the spot where it is. Never a flag.
    #[arg(skip)]
    pub resolved_excludes: Option<std::sync::Arc<blit_core::transfers::filter::ResolvedExcludes>>,
    /// Save a job of the paths listed in FILE, one per line; copies nothing until it is run (blit jobs run NAME), or with --now
    #[arg(long, value_name = "FILE", help_heading = "Filtering")]
    pub files_from: Option<PathBuf>,
    /// Minimum file size to transfer (e.g. 100K, 10M, 1G)
    #[arg(long, value_name = "SIZE", help_heading = "Filtering")]
    pub min_size: Option<String>,
    /// Maximum file size to transfer (e.g. 1G, 500M)
    #[arg(long, value_name = "SIZE", help_heading = "Filtering")]
    pub max_size: Option<String>,
    /// Only transfer files older than this duration (e.g. 1h, 7d, 30m)
    #[arg(long, value_name = "DURATION", help_heading = "Filtering")]
    pub min_age: Option<String>,
    /// Only transfer files newer than this duration (e.g. 1h, 7d, 30m)
    #[arg(long, value_name = "DURATION", help_heading = "Filtering")]
    pub max_age: Option<String>,

    // -- Performance / debug knobs — niche, kept at the bottom so new
    // users aren't distracted by them.
    /// Keep this command as a saved job NAME; `blit jobs run NAME` runs it
    /// again
    #[arg(long, value_name = "NAME", value_parser = parse_job_name, help_heading = "Jobs")]
    pub save: Option<String>,
    /// Keep TEXT as the saved job's note: your own description of it (with
    /// --save, or a list)
    #[arg(long, value_name = "TEXT", help_heading = "Jobs")]
    pub note: Option<String>,
    /// With --files-from: run the job the list is saved as at once (asking
    /// first when a line was skipped; -y does not ask)
    #[arg(long, help_heading = "Jobs")]
    pub now: bool,
    /// Also write this command's job, and how this run went, to FILE
    #[arg(long, value_name = "FILE", help_heading = "Jobs")]
    pub export: Option<PathBuf>,
    /// Force gRPC control-plane data path instead of hybrid TCP
    #[arg(long, help_heading = "Performance / debug")]
    pub force_grpc: bool,
    /// Fire-and-forget: hand the transfer to the destination
    /// daemon and exit as soon as it starts.
    ///
    /// The CLI awaits the daemon's `Started` event (which
    /// includes the daemon-assigned `transfer_id`), prints
    /// it plus a `blit jobs cancel` hint, and returns. The
    /// destination daemon completes the transfer regardless
    /// of CLI connection state. Useful for long remote→remote
    /// transfers that should outlive the operator's shell.
    ///
    /// Only valid for remote→remote transfers (the daemon-to-daemon
    /// delegated byte path), and not for `blit move`.
    ///
    /// Rejected with a clear error for:
    /// - local-source or local-destination transfers (CLI is in
    ///   the byte path)
    /// - `blit move` (the source-delete step needs the CLI to
    ///   await transfer completion)
    #[arg(long)]
    pub detach: bool,
    /// Discard all writes — local copy only (read+pipeline benchmark).
    ///
    /// Reads and prepares all source data normally but does not write to
    /// the destination. Use this to isolate whether a bottleneck is on
    /// the source or destination side. Example:
    ///
    ///   blit copy /data/large-dataset /tmp/unused --null -v
    ///
    /// **Restrictions** (R54-F1): --null is supported only by `blit copy`
    /// between two local paths. The CLI rejects it with `blit mirror`
    /// (the destination-purge step would still delete files), with
    /// `blit move` (the source-delete step would erase the source with
    /// no copy), and with any remote endpoint (the remote push/pull
    /// paths don't honor the null sink, so the flag would be silently
    /// ignored).
    ///
    /// Performance-history records are tagged (`null_sink` lane) so
    /// real-transfer profiling never learns from null-sink runs.
    #[arg(long, help_heading = "Performance / debug")]
    pub null: bool,

    // -- Hidden flags (don't appear in --help).
    /// Limit worker threads (advanced debugging only)
    #[arg(long, hide = true)]
    pub workers: Option<usize>,
    /// Pin destination-comparison concurrency (advanced diagnostics only)
    ///
    /// HIDDEN ON PURPOSE. Comparison concurrency is discovered at runtime and
    /// needs no operator input — exposing a knob for it would be user-facing
    /// surface that buys nothing, which is the SIMPLE half of FAST, SIMPLE,
    /// RELIABLE. This exists so a diagnostic run can pin an exact value and
    /// compare against the adaptive one; `0` (the default) means "work it out
    /// at runtime", which is what every real run does.
    #[arg(long, hide = true, default_value_t = 0)]
    pub checkers: usize,
    /// Emit verbose TCP data-plane diagnostics (advanced debugging only)
    #[arg(long, hide = true)]
    pub trace_data_plane: bool,
}

impl TransferArgs {
    /// The run tag for the next session this command opens (JOB_LOGS jl-2);
    /// no run ID when the command has no run.
    pub fn next_session(&self) -> blit_core::job_log::RunTag {
        self.run
            .as_ref()
            .map(crate::run_log::CommandRun::next_session)
            .unwrap_or_default()
    }

    /// A test fixture: every switch at its type default (NOT the clap
    /// default — `--retries` reads 0 here, `--delete-scope` is empty),
    /// with the two positionals set. Unit tests set what they exercise.
    #[cfg(test)]
    pub(crate) fn for_tests(source: &str, destination: &str) -> Self {
        Self {
            source: source.to_string(),
            destination: destination.to_string(),
            ..Self::default()
        }
    }

    /// Effective progress setting: explicit `--progress` wins; otherwise
    /// enable automatically when stdout is a TTY and `--json` is off. This
    /// matches rsync/rclone/restic defaults so a first-time interactive
    /// user isn't staring at a silent terminal for 60+ seconds on a big
    /// transfer, while piped/redirected stdout keeps scripts unaffected.
    pub fn effective_progress(&self) -> bool {
        if self.progress {
            return true;
        }
        if self.json {
            return false;
        }
        crate::output::is_terminal()
    }

    /// True when `--delete-scope all` was passed. Maps onto
    /// `MirrorMode::All` on the wire — every destination file absent
    /// from the (filtered) source set is purged, including files
    /// outside the filter scope. Defaults to false (`subset`).
    pub fn delete_scope_all(&self) -> bool {
        self.delete_scope.eq_ignore_ascii_case("all")
    }
}

#[derive(Args, Clone, Debug)]
pub struct ScanArgs {
    /// Seconds to wait for mDNS responses
    #[arg(long, default_value_t = 2)]
    pub wait: u64,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Clone, Debug)]
pub struct ListModulesArgs {
    /// Remote host (e.g. server or server:port)
    pub remote: String,
    #[arg(long)]
    pub json: bool,
}

/// `ls`, as the Unix command, run on the daemon's own disk
/// (UTILITY_VERBS_LOCAL_PARITY slice 5). The options are `ls`'s; any
/// other is refused by name before anything is asked of the daemon. `-h`
/// is `ls`'s `-h`, so help is `--help` alone.
#[derive(Args, Clone, Debug)]
#[command(disable_help_flag = true)]
pub struct ListArgs {
    /// Remote path (host:/module/path), a local path, or a bare host for
    /// its modules
    pub target: std::ffi::OsString,
    /// Do not hide names that begin with `.`
    #[arg(short = 'a', long = "all")]
    pub all: bool,
    /// The long form: what each entry is, its size, when it was last
    /// written, its name
    #[arg(short = 'l')]
    pub long: bool,
    /// With -l, print sizes in powers of 1024 (4.0K, 12M, 1.5G)
    #[arg(short = 'h', long = "human-readable")]
    pub human_readable: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// `du`, as the Unix command, run on the daemon's own disk
/// (UTILITY_VERBS_LOCAL_PARITY slice 1). The options are `du`'s; any other
/// is refused by name before anything is asked of the daemon. `-h` is
/// `du`'s `-h`, so help is `--help` alone.
#[derive(Args, Clone, Debug)]
#[command(disable_help_flag = true)]
pub struct DuArgs {
    /// Remote path to measure (e.g., server:/module/path)
    pub target: std::ffi::OsString,
    /// Print a line for every file, not only for directories
    #[arg(short = 'a', long = "all")]
    pub all: bool,
    /// Print only the total for the path given
    #[arg(short = 's', long = "summarize")]
    pub summarize: bool,
    /// Print lines only for entries at most N levels below the path given
    #[arg(short = 'd', long = "max-depth", value_name = "N")]
    pub max_depth: Option<u32>,
    /// Print sizes in powers of 1024 (4.0K, 12M, 1.5G)
    #[arg(short = 'h', long = "human-readable")]
    pub human_readable: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// `df`, as the Unix command, run on the daemon's own disk
/// (UTILITY_VERBS_LOCAL_PARITY slice 1): the filesystem that holds the
/// path given. `-h` is `df`'s `-h`, so help is `--help` alone.
#[derive(Args, Clone, Debug)]
#[command(disable_help_flag = true)]
pub struct DfArgs {
    /// Remote path whose filesystem to report (e.g., server:/module/path)
    pub target: std::ffi::OsString,
    /// Print sizes in powers of 1024 (16G, 254M)
    #[arg(short = 'h', long = "human-readable")]
    pub human_readable: bool,
    /// Print sizes in 1K blocks (the default)
    #[arg(short = 'k')]
    pub kilobytes: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
    /// Print help
    #[arg(long, action = clap::ArgAction::Help)]
    pub help: Option<bool>,
}

/// `rm`, as the Unix command, run on the daemon's own disk
/// (UTILITY_VERBS_LOCAL_PARITY slice 2). The options are `rm`'s, and `-y`,
/// blit's answer to the question it asks before deleting.
#[derive(Args, Clone, Debug)]
pub struct RmArgs {
    /// Remote paths to remove (e.g., server:/module/path)
    #[arg(required = true, num_args = 1..)]
    pub targets: Vec<std::ffi::OsString>,
    /// Remove directories and everything in them
    #[arg(short = 'r', long = "recursive", visible_short_alias = 'R')]
    pub recursive: bool,
    /// Never ask, and treat a path that is not there as no error
    #[arg(short = 'f', long = "force")]
    pub force: bool,
    /// Skip the question before removing
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
}

/// `find`, as the Unix command, run on the daemon's own disk
/// (UTILITY_VERBS_LOCAL_PARITY slice 3). The expression is `find`'s own
/// single-dash words, read by hand after the path (`crate::find`).
#[derive(Args, Clone, Debug)]
pub struct FindArgs {
    /// Remote path to search (e.g., server:/module/path)
    pub target: std::ffi::OsString,
    /// The tests, every one of which must hold: -name PATTERN,
    /// -iname PATTERN, -type f|d|l, -maxdepth N, -size [+|-]N[c|k|M|G],
    /// -mtime [+|-]N; and, as the last word, -delete
    #[arg(
        value_name = "EXPRESSION",
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    pub expression: Vec<std::ffi::OsString>,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,
    /// Skip the question -delete asks before removing
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Args, Clone, Debug)]
pub struct CompletionArgs {
    #[command(subcommand)]
    pub kind: CompletionKind,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum CompletionKind {
    /// Generate a shell-completion script for one of bash, zsh,
    /// fish, powershell, or elvish. Pipe the output to your shell's
    /// completion-script directory:
    ///
    ///   blit completions shell bash > ~/.local/share/bash-completion/completions/blit
    ///   blit completions shell zsh  > "${fpath[1]}/_blit"
    ///   blit completions shell fish > ~/.config/fish/completions/blit.fish
    Shell(ShellCompletionArgs),

    /// Fetch remote-path completions via the daemon's CompletePath
    /// RPC. Used by interactive shells when the user types a
    /// `server:/module/` prefix and presses Tab; the generated
    /// shell-completion scripts call this internally and stream the
    /// matching paths.
    Remote(RemoteCompletionArgs),
}

#[derive(Args, Clone, Debug)]
pub struct ShellCompletionArgs {
    /// Target shell.
    pub shell: clap_complete::Shell,
}

#[derive(Args, Clone, Debug)]
pub struct RemoteCompletionArgs {
    /// Remote path (e.g., server:/module/)
    pub target: String,
    /// Include only file completions
    #[arg(long)]
    pub files: bool,
    /// Include only directory completions
    #[arg(long)]
    pub dirs: bool,
    /// Additional prefix for filtering
    #[arg(long)]
    pub prefix: Option<String>,
}

#[derive(Args, Clone, Debug)]
pub struct ProfileArgs {
    #[arg(long)]
    pub json: bool,
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
}

/// Arguments for `blit check` — read-only tree comparison.
///
/// Reuses the same filter machinery (`FileFilter` + `build_filter`) that
/// transfers do, so `--exclude '*.tmp'` here behaves identically to
/// `--exclude '*.tmp'` on `blit copy`.
///
/// Equivalence model — `check` verifies *transfer equivalence*, not
/// full filesystem-tree equivalence. That means:
///
///   - **Regular files** are compared by size+mtime (default) or
///     Blake3 hash (with `--checksum`).
///   - **Symlinks** and other non-regular entries (FIFOs, devices,
///     etc.) are skipped silently. The transfer pipeline doesn't
///     replicate symlink contents byte-for-byte either, so two
///     trees that differ only in their symlinks will be reported
///     identical.
///   - **Directories** are compared by their presence, the empty
///     ones too (TREE_FIDELITY D11): one a copy would carry that the
///     destination lacks is missing there, and one the destination has
///     where the source has nothing is missing on the source.
///   - **File-vs-directory mismatches** at the same path produce a
///     diff entry on the entry that's a file (the directory side
///     contributes nothing on its own).
///
/// Use `blit check` to verify that a `blit copy` or `blit mirror`
/// produced an equivalent destination, not as a general-purpose
/// `diff -r`. F12 of `docs/reviews/codebase_review_2026-05-01.md`.
#[derive(Args, Clone, Debug)]
#[command(after_long_help = format!("{CHECK_SEMANTICS_HELP}\n\n{PATTERN_HELP}"))]
pub struct CheckArgs {
    /// Source tree, or one file, to compare from
    pub source: String,
    /// Destination tree to compare against; for a file, the file or the directory it was copied into
    pub destination: String,
    /// Compare by Blake3 hash instead of size+mtime (slower, more accurate)
    #[arg(long, short = 'c')]
    pub checksum: bool,
    /// Only flag files missing on destination (ignore extras on dest)
    #[arg(long)]
    pub one_way: bool,
    /// Output as JSON
    #[arg(long)]
    pub json: bool,

    // Filter flags — same set/semantics as the transfer commands so
    // verification matches the transfer that produced the destination.
    /// Exclude PATTERN (repeatable): a name matches at any depth, a directory excludes its contents, an absolute path under the source is made relative
    #[arg(long, action = clap::ArgAction::Append, value_name = "PATTERN", help_heading = "Filtering")]
    pub exclude: Vec<String>,
    #[arg(long, action = clap::ArgAction::Append, value_name = "PATTERN", help_heading = "Filtering")]
    pub include: Vec<String>,
    /// Match --exclude and --include patterns exactly as typed (the default)
    #[arg(long, conflicts_with = "ignore_case", help_heading = "Filtering")]
    pub match_case: bool,
    /// Ignore capital letters in every --exclude and --include pattern
    #[arg(long, help_heading = "Filtering")]
    pub ignore_case: bool,
    /// Read --exclude patterns from FILE, one per line (repeatable); # starts a comment, [ ] writes a space at an edge
    #[arg(long, action = clap::ArgAction::Append, value_name = "FILE", help_heading = "Filtering")]
    pub exclude_from: Vec<PathBuf>,
    /// Read --include patterns from FILE, one per line (repeatable); # starts a comment, [ ] writes a space at an edge
    #[arg(long, action = clap::ArgAction::Append, value_name = "FILE", help_heading = "Filtering")]
    pub include_from: Vec<PathBuf>,
    #[arg(long, value_name = "FILE", help_heading = "Filtering")]
    pub files_from: Option<PathBuf>,
    #[arg(long, value_name = "SIZE", help_heading = "Filtering")]
    pub min_size: Option<String>,
    #[arg(long, value_name = "SIZE", help_heading = "Filtering")]
    pub max_size: Option<String>,
    #[arg(long, value_name = "DURATION", help_heading = "Filtering")]
    pub min_age: Option<String>,
    #[arg(long, value_name = "DURATION", help_heading = "Filtering")]
    pub max_age: Option<String>,
}

#[cfg(test)]
mod tests {
    //! Tests for the clap surface itself. Anything that can fail at
    //! `cargo build` time isn't worth a runtime check; these target
    //! behavior that only surfaces at parse / generation time.

    use super::*;
    use clap::{error::ErrorKind, CommandFactory};

    #[test]
    fn clap_definition_validates() {
        // clap's debug_assert! validations only fire in debug builds
        // when CommandFactory::command() is called. This test forces
        // them to run so a misconfigured arg/conflict surfaces here
        // rather than the first time a real user hits the bad path.
        Cli::command().debug_assert();
    }

    /// Tuning the program discovers for itself must not become user-facing
    /// surface — SIMPLE constrains the advertised contract, not the
    /// implementation (`.agents/repo-guidance.md`, owner ruling 2026-08-01).
    ///
    /// Asserted against the rendered help of a real subcommand rather than
    /// against the attribute, so it fails if the flag becomes visible by any
    /// route: dropping `hide`, moving it to a shared group, or a clap
    /// default changing under us.
    #[test]
    fn runtime_tuning_knobs_stay_out_of_help() {
        // Rendered from the SUBCOMMAND that actually carries these args. The
        // first version of this test rendered the top-level `Cli`, whose help
        // contains no subcommand arguments at all, so it passed with the flag
        // fully visible — a guard that could not fail.
        let mut command = Cli::command();
        for subcommand in ["copy", "mirror", "move"] {
            let help = command
                .find_subcommand_mut(subcommand)
                .unwrap_or_else(|| panic!("{subcommand} subcommand exists"))
                .render_long_help()
                .to_string();
            // TRANSFER_RULINGS T4: an option all three verbs take — `move`'s
            // help no longer offers `--dry-run`, which it refuses.
            assert!(
                help.contains("--checksum"),
                "{subcommand} help does not look like real help; the \
                 assertions below would prove nothing:\n{help}"
            );
            for hidden in ["--checkers", "--workers", "--trace-data-plane"] {
                assert!(
                    !help.contains(hidden),
                    "{hidden} is advertised in `blit {subcommand} --help`; \
                     runtime tuning is discovered, not configured, and a \
                     diagnostic knob must stay a diagnostic knob:\n{help}"
                );
            }
        }
    }

    /// cr-r47-6: `blit rm --help` and `blit find --help` say what a
    /// Windows daemon does with a link, beside what a Unix one does: its
    /// branches do not follow links as the Unix ones do, and were never run
    /// (D-2026-11-27-5's Windows half is blocked on a host). Read from the
    /// rendered help with its lines joined, so a sentence wrapped anywhere
    /// is still found.
    #[test]
    fn rm_and_find_help_say_what_a_windows_daemon_does_with_a_link() {
        let mut command = Cli::command();
        for (verb, said) in [
            (
                "rm",
                "A daemon on Windows removes nothing through a link named with a `/` after it, \
                 and refuses one named plainly that leads out of the module.",
            ),
            (
                "find",
                "A daemon on Windows refuses -delete of a PATH reached through a link, removes \
                 nothing through one typed with a `/` after it, and refuses a PATH that is a link \
                 out of the module.",
            ),
        ] {
            let help = command
                .find_subcommand_mut(verb)
                .unwrap_or_else(|| panic!("{verb} subcommand exists"))
                .render_long_help()
                .to_string();
            let joined = help.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                joined.contains(said),
                "`blit {verb} --help` says what a Windows daemon does with a link:\n{help}"
            );
        }
    }

    /// What `move` refuses on every invocation, and `--delete-scope`, which
    /// it does nothing with — written out here, not read from the code that
    /// hides them, so a name dropped there is caught here.
    const NOT_TAKEN_BY_MOVE: [&str; 19] = [
        "--dry-run",
        "--detach",
        "--exclude",
        "--include",
        "--match-case",
        "--ignore-case",
        "--exclude-from",
        "--include-from",
        "--files-from",
        "--min-size",
        "--max-size",
        "--min-age",
        "--max-age",
        "--ignore-existing",
        "--null",
        "--force",
        "--ignore-times",
        "--size-only",
        "--delete-scope",
    ];

    /// The long option names a rendered help offers: those that begin one of
    /// its option lines (`  -c, --checksum`, `      --size-only`, or in the
    /// short form `  -y, --yes   Skip ...`), never a name met in prose — a
    /// description line is indented further, and the short form's
    /// description follows a gap of two spaces.
    fn offered_options(help: &str) -> std::collections::BTreeSet<String> {
        help.lines()
            .filter_map(|line| {
                let text = line.trim_start();
                let indent = line.len() - text.len();
                (indent <= 6 && text.starts_with('-')).then_some(text)
            })
            .flat_map(|text| {
                let flags = text.split("  ").next().unwrap_or_default();
                flags
                    .split_whitespace()
                    .map(|word| word.trim_end_matches(','))
                    .filter(|word| word.starts_with("--"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// TRANSFER_RULINGS T5 (AC-7): the help of `copy` and `mirror` says when
    /// a file is up to date, with what a destination of coarser times means
    /// (T1); what becomes of two names that are one file there (T2); that a
    /// destination name which is a link is written through, and `--resume`'s
    /// difference; and `--ignore-existing` says both ends of a failed write.
    /// And (TREE_FIDELITY slice 4) what is not carried: counted, said, exit
    /// 2, and what stands at its name kept by `mirror` — slice 5: a link is
    /// carried as a link, on Linux, never followed. `move` takes no
    /// comparison option and is not shown the section.
    #[test]
    fn the_help_says_which_files_are_sent() {
        for verb in ["copy", "mirror"] {
            let help = rendered_help(verb, true);
            for said in [
                "WHICH FILES ARE SENT:",
                "counted in whole seconds - older or newer",
                "use --size-only there",
                "the other is reported as not copied, and the exit status is 2",
                "is written through: the other name shows the new contents",
                "With --resume, on Linux and macOS, a file that has a second name",
                "removes the partial file it",
                "is kept, and the file is reported as not copied",
                "A symbolic link is carried as a link",
                "holding the same target, and is never followed",
                "Links are\n  made on Linux only for now",
                "A FIFO, a socket or a device is not carried",
                "counted by kind and\n  said (-v names each), and the exit status is 2",
                "mirror keeps what stands\n  at its name at the destination",
            ] {
                assert!(help.contains(said), "{verb} --help lacks {said:?}:\n{help}");
            }
            let short = rendered_help(verb, false);
            assert!(
                !short.contains("WHICH FILES ARE SENT"),
                "{verb} -h stays short:\n{short}"
            );
        }
        assert!(!rendered_help("move", true).contains("WHICH FILES ARE SENT"));
    }

    /// TREE_FIDELITY D3 (`tf-5e`): the `--help` of `copy`, `mirror` and
    /// `move` says what a SRC that is a link is, by how it is typed — the
    /// link itself, or with a `/` what it points to, which `move` refuses.
    #[test]
    fn the_help_says_what_a_source_that_is_a_link_is() {
        for verb in ["copy", "mirror", "move"] {
            let help = rendered_help(verb, true);
            for said in [
                "A SRC that is a symbolic link, with nothing after it, is the link itself",
                "it is carried as a link, named at DEST as a file is",
                "With a trailing slash, SRC is what the link points to, and move refuses it",
            ] {
                assert!(help.contains(said), "{verb} --help lacks {said:?}:\n{help}");
            }
        }
    }

    /// TREE_FIDELITY D11 (slice 5): `check --help` says links are compared by
    /// the target each holds, and no longer that it skips them.
    #[test]
    fn check_help_says_links_are_compared_by_their_targets() {
        let help = rendered_help("check", true);
        for said in [
            "Symbolic links, by the target each holds, never followed",
            "a link whose target differs is a difference",
            "Skipped:     FIFOs, sockets, devices",
        ] {
            assert!(help.contains(said), "check --help lacks {said:?}:\n{help}");
        }
        for unsaid in ["Symlinks, FIFOs", "symlinks-as-targets"] {
            assert!(!help.contains(unsaid), "check --help still says {unsaid:?}");
        }
    }

    fn rendered_help(verb: &str, long: bool) -> String {
        let mut command = Cli::command();
        let subcommand = command
            .find_subcommand_mut(verb)
            .unwrap_or_else(|| panic!("{verb} subcommand exists"));
        if long {
            subcommand.render_long_help().to_string()
        } else {
            subcommand.render_help().to_string()
        }
    }

    /// TRANSFER_RULINGS T4 (AC-5): `move --help` and `move -h` offer none of
    /// the options `move` always refuses, nor `--delete-scope`; they do offer
    /// `--checksum`, an option `move` takes. `copy` and `mirror` offer every
    /// one of them, so this cannot pass by the help being empty or a name
    /// being spelled otherwise.
    #[test]
    fn move_help_offers_nothing_move_does_not_take() {
        for long in [true, false] {
            let form = if long { "--help" } else { "-h" };
            let help = rendered_help("move", long);
            let offered = offered_options(&help);
            assert!(
                offered.contains("--checksum"),
                "`blit move {form}` does not offer --checksum; the assertions \
                 below would prove nothing:\n{help}"
            );
            for option in NOT_TAKEN_BY_MOVE {
                assert!(
                    !offered.contains(option),
                    "`blit move {form}` offers {option}, which move never \
                     takes:\n{help}"
                );
            }
            for verb in ["copy", "mirror"] {
                let help = rendered_help(verb, long);
                let offered = offered_options(&help);
                for option in NOT_TAKEN_BY_MOVE {
                    // mirror-list-deletes-unlisted: `mirror` refuses a
                    // list, and its help does not offer one.
                    if verb == "mirror" && option == "--files-from" {
                        assert!(
                            !offered.contains(option),
                            "`blit mirror {form}` offers --files-from, which mirror \
                             refuses:\n{help}"
                        );
                        continue;
                    }
                    assert!(
                        offered.contains(option),
                        "`blit {verb} {form}` does not offer {option}:\n{help}"
                    );
                }
            }
        }
    }

    /// TRANSFER_RULINGS T4, from the other side: every option `move --help`
    /// offers, typed alone, passes what `move` refuses for its options — so
    /// a refusal added later, and not hidden, fails here.
    #[test]
    fn every_option_move_help_offers_is_one_move_takes() {
        let help = rendered_help("move", true);
        let offered = offered_options(&help);
        assert!(offered.contains("--checksum"), "{help}");
        let command = Cli::command();
        let move_command = command.find_subcommand("move").expect("move");
        for option in &offered {
            if option == "--help" {
                continue;
            }
            let long = option.trim_start_matches("--");
            let arg = command
                .get_arguments()
                .chain(move_command.get_arguments())
                .find(|arg| arg.get_long() == Some(long))
                .unwrap_or_else(|| panic!("{option} is an argument"));
            let mut argv = vec!["blit".to_string(), "move".to_string(), option.clone()];
            if arg.get_action().takes_values() {
                let value = arg
                    .get_possible_values()
                    .first()
                    .map(|value| value.get_name().to_string())
                    .unwrap_or_else(|| "1".to_string());
                argv.push(value);
            }
            argv.extend(["src".to_string(), "dst".to_string()]);
            let cli = Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let Commands::Move(args) = cli.command else {
                panic!("expected Move");
            };
            if let Err(refusal) = crate::transfers::reject_move_options(&args) {
                panic!("`blit move --help` offers {option}, which move refuses: {refusal:#}");
            }
        }
    }

    #[test]
    fn version_reports_the_exact_session_build_identity() {
        let error = match Cli::try_parse_from(["blit", "--version"]) {
            Ok(_) => panic!("--version must exit through clap's display path"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string().trim(),
            format!("blit {}", blit_core::transfer_session::session_build_id())
        );
    }

    /// retry-wait: the `--retry`/`--wait` flags parse, default to no
    /// retries / 5s, and accept explicit values.
    /// ssc-6 (D-2026-09-28-3): the end-of-run retry switches, adapted from
    /// robocopy's /R:n and /W:ss — `--retries`/`-R` default 1 (`0`
    /// disables), `--retry-wait`/`-W` default 30 — parse on every transfer
    /// verb, and their shorts collide with nothing.
    #[test]
    fn retries_and_retry_wait_switches_parse_with_the_ruled_defaults() {
        fn transfer_args(argv: &[&str]) -> TransferArgs {
            match Cli::try_parse_from(argv).expect("parses").command {
                Commands::Copy(a) | Commands::Mirror(a) | Commands::Move(a) => a,
                _ => panic!("transfer verb"),
            }
        }
        for verb in ["copy", "mirror", "move"] {
            let args = transfer_args(&["blit", verb, "src", "dst"]);
            assert_eq!(args.retries, 1, "{verb}: --retries defaults to one pass");
            assert_eq!(args.retry_wait, 30, "{verb}: --retry-wait defaults to 30 s");
            assert!(args.retry_only.is_none() && args.retry_pass.is_none());
            let args = transfer_args(&["blit", verb, "-R", "3", "-W", "7", "src", "dst"]);
            assert_eq!((args.retries, args.retry_wait), (3, 7));
            let args = transfer_args(&[
                "blit",
                verb,
                "--retries",
                "0",
                "--retry-wait",
                "0",
                "src",
                "dst",
            ]);
            assert_eq!((args.retries, args.retry_wait), (0, 0));
        }
        // The switches are advertised (owner-requested, D-2026-09-28-3); the
        // diagnostics one is not.
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("copy")
            .expect("copy")
            .render_long_help()
            .to_string();
        assert!(help.contains("--retries"), "help advertises --retries");
        assert!(
            help.contains("--retry-wait"),
            "help advertises --retry-wait"
        );
        assert!(
            !help.contains("diagnostics-no-retry-wait"),
            "the diagnostics switch stays hidden"
        );
    }

    #[test]
    fn retry_wait_flags_parse_and_default() {
        let cli = Cli::try_parse_from(["blit", "copy", "src", "dst"]).expect("parse defaults");
        let Commands::Copy(args) = cli.command else {
            panic!("expected Copy");
        };
        assert_eq!(args.retry, 0, "retry defaults to 0 (no retries)");
        assert_eq!(args.wait, 5, "wait defaults to 5s");

        let cli =
            Cli::try_parse_from(["blit", "copy", "--retry", "3", "--wait", "10", "src", "dst"])
                .expect("parse explicit");
        let Commands::Copy(args) = cli.command else {
            panic!("expected Copy");
        };
        assert_eq!(args.retry, 3);
        assert_eq!(args.wait, 10);
    }

    #[test]
    fn reliability_help_matches_retry_and_resume_behavior() {
        let command = Cli::command();
        let copy = command
            .find_subcommand("copy")
            .expect("copy subcommand exists");
        let help_for = |id: &str| {
            let argument = copy
                .get_arguments()
                .find(|argument| argument.get_id() == id)
                .unwrap_or_else(|| panic!("{id} argument exists"));
            argument
                .get_long_help()
                .or_else(|| argument.get_help())
                .expect("argument has help")
                .to_string()
        };

        let resume = help_for("resume");
        assert!(resume.contains("eligible partial files"));
        assert!(resume.contains("local, push, pull, and remote-to-remote"));

        let retry = help_for("retry");
        assert!(retry.contains("Each retry re-runs destination comparison"));
        assert!(retry.contains("flags that force copying still apply"));
        assert!(retry.contains("With --resume, eligible partial files continue at block"));
    }

    #[test]
    fn windows_metadata_downgrade_is_explicit_and_defaults_strict() {
        let cli = Cli::try_parse_from(["blit", "copy", "src", "dst"]).expect("parse defaults");
        let Commands::Copy(args) = cli.command else {
            panic!("expected Copy");
        };
        assert!(!args.drop_windows_metadata);

        let cli = Cli::try_parse_from(["blit", "copy", "--drop-windows-metadata", "src", "dst"])
            .expect("parse explicit downgrade");
        let Commands::Copy(args) = cli.command else {
            panic!("expected Copy");
        };
        assert!(args.drop_windows_metadata);
    }

    #[test]
    fn jobs_watch_rejects_retired_poll_interval() {
        let error = match Cli::try_parse_from([
            "blit",
            "jobs",
            "watch",
            "server",
            "transfer-1",
            "--interval-ms",
            "50",
        ]) {
            Ok(_) => panic!("streaming watch has no polling interval"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("--interval-ms"));
    }

    #[test]
    fn jobs_log_takes_a_role() {
        let cli = Cli::try_parse_from([
            "blit", "jobs", "log", "server", "t1-0", "--role", "source", "--json",
        ])
        .expect("parse jobs log");
        let Commands::Jobs {
            command: JobsCommand::Log(args),
        } = cli.command
        else {
            panic!("expected jobs log");
        };
        assert_eq!(
            (
                args.target.as_str(),
                args.job_id.as_deref(),
                args.json,
                args.role
            ),
            ("server", Some("t1-0"), true, Some(LogRole::Source))
        );
        // Alone, it names a job here (or a log file).
        let cli = Cli::try_parse_from(["blit", "jobs", "log", "0123abcd"]).expect("parse");
        let Commands::Jobs {
            command: JobsCommand::Log(args),
        } = cli.command
        else {
            panic!("expected jobs log");
        };
        assert_eq!((args.target.as_str(), args.job_id), ("0123abcd", None));
    }

    #[test]
    fn shell_completions_generate_for_bash() {
        // P0 §2.5: `blit completions shell <SHELL>` must actually
        // emit a non-empty completion script for each supported
        // shell. This is the load-bearing test that the README:33
        // "shell completions" promise is now backed by real script
        // generation, not just the CompletePath RPC.
        let mut cmd = Cli::command();
        let mut buffer: Vec<u8> = Vec::new();
        clap_complete::generate(clap_complete::Shell::Bash, &mut cmd, "blit", &mut buffer);
        let script = String::from_utf8(buffer).expect("utf8 script");
        assert!(
            script.contains("_blit()"),
            "bash completion script should define the _blit function; got first 200 chars:\n{}",
            &script[..script.len().min(200)]
        );
        // The script must mention every top-level subcommand so
        // tab-completion at `blit <Tab>` actually works.
        for verb in [
            "copy",
            "mirror",
            "move",
            "scan",
            "list",
            "find",
            "completions",
        ] {
            assert!(
                script.contains(verb),
                "bash completion script missing verb '{}'",
                verb
            );
        }
    }

    #[test]
    fn shell_completions_generate_for_each_supported_shell() {
        // Every shell variant clap_complete advertises must produce
        // non-empty output. Catches the case where a future shell
        // is added to clap_complete::Shell but our handler doesn't
        // route it (clap_complete::generate is total over the enum,
        // so this should always pass — the test pins it).
        let mut cmd = Cli::command();
        for shell in [
            clap_complete::Shell::Bash,
            clap_complete::Shell::Zsh,
            clap_complete::Shell::Fish,
            clap_complete::Shell::PowerShell,
            clap_complete::Shell::Elvish,
        ] {
            let mut buffer: Vec<u8> = Vec::new();
            clap_complete::generate(shell, &mut cmd, "blit", &mut buffer);
            assert!(
                !buffer.is_empty(),
                "{:?} completion generation produced empty output",
                shell
            );
        }
    }
}
