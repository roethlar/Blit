//! Jobs on the machine where a command is typed (JOB_LOGS jl-3, plan
//! "Three artifacts"): each run's **JobSpec** — what to run again, written
//! once at submission — and its **RunRecord** — how that run went, updated
//! as it goes. Both are versioned JSON documents, read only when this build
//! knows their format and version (each older version gets its own
//! migration when the version moves on). A run's logs are `job_log`'s;
//! these are the index of a machine's jobs and what `blit jobs` acts on.
//!
//! The store is one folder, `<per-user folder>/jobs/runs/`, holding per run
//! `<run>.spec.json`, `<run>.run.json` and, while the run's command lives,
//! `<run>.lock`, which it holds: a `running` record whose lock can be taken
//! belongs to a command that died, and reads as `interrupted`. Records are
//! replaced whole (temp file, then rename), so a reader never sees half of
//! one. Pruning keeps the newest records, never a running or waiting one.

use crate::job_log::Outcome;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SPEC_FORMAT: &str = "blit-job-spec";
pub const RECORD_FORMAT: &str = "blit-run-record";
pub const FILE_FORMAT: &str = "blit-job";
/// The version this build writes, and the newest it reads.
pub const VERSION: u32 = 1;

const SPEC_SUFFIX: &str = ".spec.json";
const RECORD_SUFFIX: &str = ".run.json";
const LOCK_SUFFIX: &str = ".lock";
const TEMP_SUFFIX: &str = ".tmp";
/// The folder-wide lock pruning holds. Not a run's name: a run ID has no
/// dot.
const PRUNE_LOCK: &str = "prune.lock";
/// The saved jobs' folder-wide lock. Not a saved job: those end `.json`.
const SAVED_LOCK: &str = "saved.lock";

/// What to run again: everything that decides what a transfer does, and
/// nothing about how it is shown. Local paths are absolute, made from the
/// folder the command was typed in, so the job means the same thing from
/// anywhere; a `--files-from` list is kept by its contents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSpec {
    pub format: String,
    pub version: u32,
    /// The machine the job belongs to; only it runs the job again (R4).
    pub machine: String,
    /// That machine's host name when the job was made — for people; the
    /// machine ID is the identity (host names change).
    #[serde(default)]
    pub host: String,
    pub created_ms: u64,
    /// `copy`, `mirror` or `move`.
    pub verb: String,
    /// The folder the command was typed in.
    pub cwd: String,
    pub source: SpecEndpoint,
    pub destination: SpecEndpoint,
    pub options: SpecOptions,
    /// The `--files-from` list's lines, as an earlier blit kept them. Read so
    /// that such a job is known, and refused when it is run (LIST_JOBS rule
    /// 14): nothing of the old reading of a list is kept. This blit writes
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_from: Option<Vec<String>>,
    /// LIST_JOBS rule 7: the entries the job's list resolved to — blit's
    /// own form, never the list's lines. Checked as it is read
    /// ([`crate::list_jobs::Selection::check`]). A blit from before lists
    /// refuses a job that holds one (this document denies fields it does not
    /// know).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<crate::list_jobs::Selection>,
}

/// One end of a job's transfer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SpecEndpoint {
    /// An absolute local path, its trailing separator kept (it means "the
    /// contents of" a source, "into" a destination).
    Local { path: String },
    /// A daemon's path, as typed (`host:/module/path`), with its parts for
    /// readers.
    Remote {
        locator: String,
        host: String,
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        module: Option<String>,
        path: String,
    },
}

impl SpecEndpoint {
    /// The endpoint as a command line names it.
    pub fn as_arg(&self) -> &str {
        match self {
            SpecEndpoint::Local { path } => path,
            SpecEndpoint::Remote { locator, .. } => locator,
        }
    }
}

/// Every option that changes what a transfer does. A spec naming an option
/// this build does not know is refused rather than run without it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpecOptions {
    pub dry_run: bool,
    pub checksum: bool,
    pub size_only: bool,
    pub ignore_times: bool,
    pub ignore_existing: bool,
    pub force: bool,
    /// `subset` or `all`.
    pub delete_scope: String,
    pub resume: bool,
    pub drop_windows_metadata: bool,
    pub retries: u32,
    pub retry_wait: u64,
    pub retry: u32,
    pub wait: u64,
    pub exclude: Vec<String>,
    pub include: Vec<String>,
    /// EXCLUDE_CASE_MATCHING: the case mode as typed — `--match-case`,
    /// `--ignore-case`, or neither. Kept so a run made again from its
    /// record reads every pattern as the original did: a record that
    /// dropped `--ignore-case` would replay a mirror under the exact
    /// reading and delete what the original was told to keep. Absent from
    /// a record when not typed, so earlier records read unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub match_case: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignore_case: bool,
    pub min_size: Option<String>,
    pub max_size: Option<String>,
    pub min_age: Option<String>,
    pub max_age: Option<String>,
    pub force_grpc: bool,
    pub detach: bool,
    pub null: bool,
    /// The person agreed, when making the job, to what it deletes.
    pub yes: bool,
}

impl SpecOptions {
    /// cr-ecm1-4: two options this spec holds that no transfer takes
    /// together, as they are typed. The command line refuses each of these
    /// pairs before a spec is ever written; a job file is text anyone can
    /// edit, and one holding a pair must be refused the same way rather
    /// than run under whichever of the two the code happens to read.
    pub fn conflict(&self) -> Option<(&'static str, &'static str)> {
        [
            (
                self.match_case && self.ignore_case,
                ("--match-case", "--ignore-case"),
            ),
            (
                self.checksum && self.size_only,
                ("--checksum", "--size-only"),
            ),
            (
                self.checksum && self.ignore_times,
                ("--checksum", "--ignore-times"),
            ),
            (
                self.size_only && self.ignore_times,
                ("--size-only", "--ignore-times"),
            ),
            (
                self.ignore_existing && self.force,
                ("--ignore-existing", "--force"),
            ),
        ]
        .into_iter()
        .find_map(|(both, pair)| both.then_some(pair))
    }
}

/// One run of a job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRecord {
    pub format: String,
    pub version: u32,
    pub run_id: String,
    pub machine: String,
    /// 1 for a new run; a retry of a run is its next attempt (jl-4).
    pub attempt: u32,
    /// The run a retry finishes (jl-4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The saved job this run ran, when it ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_job: Option<String>,
    /// What the run did, in words, for a listing (the spec is the job).
    pub verb: String,
    pub source: String,
    pub destination: String,
    pub started_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
    pub state: RunState,
    /// How the run ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub files_copied: u64,
    /// TREE_FIDELITY D9 (slice 3): the directories the run's destination
    /// made. A record from before this field reads as zero.
    #[serde(default)]
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the run's destination made. A
    /// record from before this field reads as zero.
    #[serde(default, skip_serializing_if = "crate::job_log::is_zero")]
    pub links_made: u64,
    /// TREE_FIDELITY D9 (slice 4): what the run's source did not carry, by
    /// kind. A record from before this field reads as none.
    #[serde(
        default,
        skip_serializing_if = "crate::not_carried::NotCarriedCounts::is_empty"
    )]
    pub not_carried: crate::not_carried::NotCarriedCounts,
    #[serde(default)]
    pub files_deleted: u64,
    #[serde(default)]
    pub files_failed: u64,
    #[serde(default)]
    pub bytes_copied: u64,
    /// Each file that failed, exactly as named, with its reason.
    #[serde(default)]
    pub failures: Vec<Failure>,
    /// More files failed than `failures` names (a daemon's summary caps
    /// its list); the run's log names them all.
    #[serde(default)]
    pub failures_truncated: bool,
    /// The failed files whose write left this run's own incomplete copy at
    /// the destination, and whether that list is whole (review cr-jl4-1:
    /// an `--ignore-existing` retry sends those with the flag off).
    #[serde(default)]
    pub left_in_place: Vec<String>,
    #[serde(default)]
    pub left_in_place_truncated: bool,
    /// The same for failed files whose names are not UTF-8, by their exact
    /// bytes escaped as `Failure::raw` is; `left_in_place` then names only
    /// files named by their text (review cr-jl4fix2-1). A record from before
    /// this list classifies no such file as left in place.
    #[serde(default)]
    pub left_in_place_raw: Vec<String>,
    /// The two lists above keep each file by its own identity (review
    /// cr-jl4fix2-1). A record from before this was so (review
    /// cr-jl4fix3-1) filed a raw-named file under its text: read now, such a
    /// file whose text is in `left_in_place` is ambiguous, and a retry of
    /// it is refused unless the run's log names its exact identity.
    #[serde(default)]
    pub left_in_place_exact: bool,
    /// A move removed its source.
    #[serde(default)]
    pub source_removed: bool,
    /// cr-ecm13-2: whether the run put its source UNDER the destination by
    /// the source's name — which, for a destination typed without a `/`,
    /// is decided by whether a directory stood there when the run began.
    /// A retry of the run is given this answer and does not ask again.
    /// Absent in a record from before it was kept, and for a run that
    /// ended before it had read its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_nested: Option<bool>,
    /// cr-ecm35-6: every entry of `failures` is a failed file — so in every
    /// record written since cr-ecm34-7. One from before may hold the
    /// synthetic entry, named `(not retried)`, that counted the failures no
    /// retry pass was given: read now, an entry by that name in such a
    /// record is a file only when the run's log says it is one.
    #[serde(default)]
    pub failures_are_files: bool,
    /// cr-ecm39-3: the leftover account says, for every failed file, whether
    /// its failure left the run's own copy — one not known marks the account
    /// incomplete (cr-ecm38-3; a daemon's answer since cr-ecm35-5). A record
    /// from before may call the account whole although its run's log said a
    /// failure's disposition was not known: read now, such a record's
    /// `--ignore-existing` retry needs the run's whole log to say none was.
    #[serde(default)]
    pub dispositions_exact: bool,
    /// retry-of-unfinished-run-noop: whether the run reached its end — ran
    /// through every pass it was given, so that `files_failed` and
    /// `failures` are all that did not land. `Some(false)` for a run that
    /// stopped before it: cancelled, interrupted, killed, its connection or
    /// its daemon lost, or refused once it had started — and for a run
    /// whose command is still going. Its retry is then the run again, with
    /// its own options: a run that never reached its end never listed its
    /// failures. `None` in a record from before this was kept, read by
    /// [`RunRecord::reached_its_end`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reached_end: Option<bool>,
    /// cancelled-record-zero-counts: the run stopped before its end and what
    /// it had done by then is not known — its destination said nothing, a
    /// daemon whose connection was lost — so its counts are no account.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub counts_not_known: bool,
    /// LIST_JOBS "Running": how many of a list's entries the run did not
    /// take as what they were when the list was resolved — gone, or no
    /// longer that — each said as the run ended. Such a run did not succeed.
    /// A record from before this field reads as none.
    #[serde(default, skip_serializing_if = "crate::job_log::is_zero")]
    pub entries_skipped: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub path: String,
    pub reason: String,
    /// The name's exact bytes, escaped, when it is not valid UTF-8 (as a
    /// log's `raw`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at the file's place
    /// at the destination as the run ended. Absent, nothing is known of it —
    /// a record from before this was kept, or a place the run could not
    /// look at — and a retry writes nothing that stands there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::job_log::PlaceAtEnd>,
    /// TREE_FIDELITY D7 (slice 3): the entry is a directory's — one the
    /// destination could not make — which a retry asks for as the directory
    /// it is. Absent, it is a file's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub directory: bool,
}

/// Where a run is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum RunState {
    /// Its command is going.
    Running,
    /// It ended, and the record says how.
    Finished,
    /// Its command stopped before it ended (Ctrl-C, or the process died).
    Interrupted,
    /// It goes on on a daemon (`--detach`); how it ends is the daemon's to
    /// say, and the record is filled in from it once it has.
    Waiting {
        /// The daemon, as `host:port`.
        daemon: String,
        /// The daemon's own ID for the job.
        job_id: String,
    },
}

impl RunState {
    pub fn as_str(&self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Finished => "finished",
            RunState::Interrupted => "interrupted",
            RunState::Waiting { .. } => "waiting",
        }
    }
}

impl RunRecord {
    /// A record for a run of `spec` starting now.
    pub fn starting(run_id: &str, spec: &JobSpec) -> Self {
        Self::starting_at(run_id, spec, now_ms())
    }

    /// A record for a run of `spec` that started at `started_ms`
    /// (milliseconds since the Unix epoch): its command's start, when the
    /// record is written after it (review cr-jl5-2).
    pub fn starting_at(run_id: &str, spec: &JobSpec, started_ms: u64) -> Self {
        Self {
            format: RECORD_FORMAT.into(),
            version: VERSION,
            run_id: run_id.into(),
            machine: spec.machine.clone(),
            attempt: 1,
            parent: None,
            saved_job: None,
            verb: spec.verb.clone(),
            source: spec.source.as_arg().to_string(),
            destination: spec.destination.as_arg().to_string(),
            started_ms,
            ended_ms: None,
            state: RunState::Running,
            outcome: None,
            detail: None,
            files_copied: 0,
            directories_made: 0,
            links_made: 0,
            not_carried: Default::default(),
            files_deleted: 0,
            files_failed: 0,
            bytes_copied: 0,
            failures: Vec::new(),
            failures_truncated: false,
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            left_in_place_raw: Vec::new(),
            left_in_place_exact: false,
            source_removed: false,
            destination_nested: None,
            failures_are_files: true,
            dispositions_exact: false,
            // Not until it has: a command that dies leaves it so.
            reached_end: Some(false),
            counts_not_known: false,
            entries_skipped: 0,
        }
    }

    /// retry-of-unfinished-run-noop: whether the run reached its end (see
    /// [`reached_end`](Self::reached_end)). A record from before that was
    /// kept says it by its outcome and its account, never by its words: an
    /// `ok` run reached its end; a `failed` one did when it counted or named
    /// a file that failed — it ran to the end of a pass and listed what did
    /// not land — and stopped on an error before its end when it counted
    /// none; a cancelled, interrupted or detached one did not.
    pub fn reached_its_end(&self) -> bool {
        if let Some(reached) = self.reached_end {
            return reached && self.state == RunState::Finished;
        }
        self.state == RunState::Finished
            && match self.outcome {
                Some(Outcome::Ok) => true,
                Some(Outcome::Failed) => self.files_failed > 0 || !self.failures.is_empty(),
                _ => false,
            }
    }
}

impl JobSpec {
    pub fn new(
        machine: &str,
        verb: &str,
        cwd: String,
        source: SpecEndpoint,
        destination: SpecEndpoint,
        options: SpecOptions,
        files_from: Option<Vec<String>>,
    ) -> Self {
        Self {
            format: SPEC_FORMAT.into(),
            version: VERSION,
            machine: machine.into(),
            host: host_name(),
            created_ms: now_ms(),
            verb: verb.into(),
            cwd,
            source,
            destination,
            options,
            files_from,
            selection: None,
        }
    }

    /// LIST_JOBS rule 14: the job was saved with a list by an earlier blit,
    /// which kept the list's lines — refused when it is run, in words that
    /// say to give the list to the command again.
    pub fn holds_an_earlier_list(&self) -> bool {
        self.files_from.is_some()
    }
}

/// LIST_JOBS rule 14: why a job saved with a list by an earlier blit is not
/// run.
pub const EARLIER_LIST_REFUSAL: &str = "this job was saved with a --files-from list by an \
     earlier blit, which kept the list's lines to read again at each run; this blit reads a list \
     once, when the command is given, and keeps what it resolved to. Nothing was run. Give the \
     list to the command again: `blit copy --files-from LIST SOURCE DESTINATION` saves a job \
     that runs (add `--save NAME` to keep this job's name)";

/// LIST_JOBS rule 9: the name a job is saved under when none is given — the
/// verb and the local time it was saved, `copy_2026-11-27_15-22-08` (a job's
/// name holds no `:`, and neither does a Windows file name).
pub fn generated_name(verb: &str, at: chrono::DateTime<chrono::Local>) -> String {
    format!("{verb}_{}", at.format("%Y-%m-%d_%H-%M-%S"))
}

/// This machine's host name, or empty when it has none to give.
pub fn host_name() -> String {
    hostname::get()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A job as a file of its own (jl-3b): a saved job (`--save`, `blit jobs
/// save`) or an exported one (`--export`, `blit jobs export`) — what to
/// run, under a name when it has one, and the run it was taken from when
/// it was a run's (which `blit jobs retry` needs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobFile {
    pub format: String,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// LIST_JOBS rule 12: the saved job's note — one piece of text, the
    /// user's own description of the job. Kept, shown and exported as
    /// given; nothing reads it for a decision. A job without one is written
    /// without the field, exactly as a blit from before notes writes it, so
    /// that blit reads it still; a blit from before notes refuses a job
    /// that has one (this document denies fields it does not know).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub spec: JobSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunRecord>,
}

impl JobFile {
    pub fn new(name: Option<String>, spec: JobSpec, run: Option<RunRecord>) -> Self {
        Self {
            format: FILE_FORMAT.into(),
            version: VERSION,
            name,
            note: None,
            spec,
            run,
        }
    }
}

/// The longest note a saved job takes, in characters (LIST_JOBS rule 12): a
/// description, not a document.
pub const NOTE_MAX_CHARS: usize = 1000;

/// Why `note` cannot be given as a saved job's note, in words, or `None`
/// when it can. Only its length is asked: the text is the user's, as typed.
/// A job file edited by hand to hold a longer one still reads — a note
/// decides nothing, and so cannot make a job unreadable.
pub fn note_problem(note: &str) -> Option<String> {
    let length = note.chars().count();
    (length > NOTE_MAX_CHARS).then(|| {
        format!(
            "a job's note is at most {NOTE_MAX_CHARS} characters, and this one has \
             {length}; shorten it"
        )
    })
}

/// What a command that saves a job asks of the job's note (LIST_JOBS rule
/// 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteChange {
    /// No note was given: a job replaced under that name keeps its note.
    Keep,
    /// This text was given; an empty one removes the note.
    Set(String),
}

impl NoteChange {
    /// `--note TEXT` as typed, or no `--note`.
    pub fn given(note: Option<&str>) -> Self {
        match note {
            Some(text) => NoteChange::Set(text.to_string()),
            None => NoteChange::Keep,
        }
    }
}

/// What became of a saved job's note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteChanged {
    /// It had none, and has none.
    None,
    /// It had none, and has this one.
    Set(String),
    /// It had `before`, and has `now`.
    Replaced { before: String, now: String },
    /// It has the note it had.
    Kept(String),
    /// It had this one, and has none.
    Removed(String),
}

impl NoteChanged {
    fn between(before: Option<String>, now: Option<String>) -> Self {
        match (before, now) {
            (None, None) => NoteChanged::None,
            (None, Some(now)) => NoteChanged::Set(now),
            (Some(before), None) => NoteChanged::Removed(before),
            (Some(before), Some(now)) if before == now => NoteChanged::Kept(now),
            (Some(before), Some(now)) => NoteChanged::Replaced { before, now },
        }
    }
}

/// What [`SavedJobs::save`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    /// A job saved under that name before was replaced.
    pub replaced: bool,
    /// What became of the note.
    pub note: NoteChanged,
    /// The job replaced could not be read, and why: whatever note it had is
    /// not kept.
    pub unread: Option<String>,
}

/// A job file from a document's bytes: refused unless it and the documents
/// inside it are formats and versions this build reads.
pub fn read_job_file(bytes: &[u8]) -> io::Result<JobFile> {
    let mut file: JobFile = read_versioned(bytes, FILE_FORMAT)?;
    let inner = |format: &str, version: u32, expected: &str| {
        if format != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("its {expected} is not one (format {format:?})"),
            ));
        }
        if version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("its {expected} is version {version}; this blit reads {VERSION}"),
            ));
        }
        Ok(())
    };
    inner(&file.spec.format, file.spec.version, SPEC_FORMAT)?;
    check_selection(&file.spec)?;
    if let Some(run) = &file.run {
        inner(&run.format, run.version, RECORD_FORMAT)?;
    }
    // An empty note, written by hand, is no note: what `blit jobs note NAME
    // ""` leaves.
    if file.note.as_deref() == Some("") {
        file.note = None;
    }
    Ok(file)
}

/// Whether `name` can name a saved job; see [`job_name_problem`].
pub fn valid_job_name(name: &str) -> bool {
    job_name_problem(name).is_none()
}

/// Why `name` cannot name a saved job, in words, or `None` when it can: 1
/// to 64 letters, digits, `-`, `_` or `.`, not starting with `.`, and not
/// shaped like a run ID (32 lowercase hex digits), so a bare word names
/// one job only (reviews cr-jl3b-1, cr-jl3bfix1-1: every refusal says its
/// own reason).
pub fn job_name_problem(name: &str) -> Option<&'static str> {
    if !(1..=64).contains(&name.len()) {
        return Some("a job name is 1 to 64 characters long");
    }
    if name.starts_with('.') {
        return Some("a job name may not start with `.`");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Some("a job name is made of letters, digits, `-`, `_` and `.`");
    }
    if name.len() == 32 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Some(
            "32 lowercase hex digits are a run ID's shape, kept for run IDs; choose \
             another name",
        );
    }
    None
}

/// Whether a `blit jobs` target names a file: it is a path — it holds a
/// separator (`./job.json`, `/tmp/x.jsonl.gz`). A bare word is a saved
/// job's name or a run ID, whatever files the current folder holds
/// (review cr-jl3b-1).
pub fn names_a_path(target: &str) -> bool {
    target.contains('/') || (cfg!(windows) && target.contains('\\'))
}

/// A machine's saved jobs: `<per-user folder>/jobs/saved/<name>.json`, kept
/// until deleted (never pruned).
#[derive(Clone, Debug)]
pub struct SavedJobs {
    dir: PathBuf,
}

impl SavedJobs {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        if let Some(problem) = job_name_problem(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name:?} cannot name a saved job: {problem}"),
            ));
        }
        Ok(self.dir.join(format!("{name}.json")))
    }

    /// The folder-wide lock held while a saved job is read and written
    /// again (LIST_JOBS rule 12): a note set while the job is saved anew
    /// would otherwise write the job it read back over the new one, and a
    /// job deleted meanwhile would come back.
    fn hold(&self) -> io::Result<File> {
        let lock = open_lock(&self.dir.join(SAVED_LOCK))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Keep `spec` as the saved job `name`, replacing one of that name, its
    /// note as `note` asks — a job replaced keeps its note unless one is
    /// given (LIST_JOBS rule 12).
    pub fn save(&self, name: &str, spec: &JobSpec, note: NoteChange) -> io::Result<Saved> {
        let path = self.path(name)?;
        if let NoteChange::Set(text) = &note {
            if let Some(problem) = note_problem(text) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
            }
        }
        fs::create_dir_all(&self.dir)?;
        let _held = self.hold()?;
        let (replaced, before, unread) = match fs::read(&path) {
            Ok(bytes) => match read_job_file(&bytes) {
                Ok(file) => (true, file.note, None),
                Err(error) => (true, None, Some(error.to_string())),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (false, None, None),
            Err(error) => (path.exists(), None, Some(error.to_string())),
        };
        let now = match note {
            NoteChange::Keep => before.clone(),
            NoteChange::Set(text) => (!text.is_empty()).then_some(text),
        };
        let mut file = JobFile::new(Some(name.into()), spec.clone(), None);
        file.note = now.clone();
        write_document(&path, &file)?;
        Ok(Saved {
            replaced,
            note: NoteChanged::between(before, now),
            unread,
        })
    }

    /// LIST_JOBS rule 9: keep `spec` under the first of `stem`, `stem_2`,
    /// `stem_3`, … that no saved job has, with the note `note` asks for.
    /// The name is RESERVED as the job is saved — chosen and written under
    /// the folder's lock, which every save holds — so two commands at one
    /// moment get two names. The name it was saved under.
    pub fn save_new(
        &self,
        stem: &str,
        spec: &JobSpec,
        note: NoteChange,
    ) -> io::Result<(String, Saved)> {
        if let NoteChange::Set(text) = &note {
            if let Some(problem) = note_problem(text) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
            }
        }
        fs::create_dir_all(&self.dir)?;
        let _held = self.hold()?;
        for n in 1u32.. {
            let name = if n == 1 {
                stem.to_string()
            } else {
                format!("{stem}_{n}")
            };
            let path = self.path(&name)?;
            match fs::symlink_metadata(&path) {
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let mut file = JobFile::new(Some(name.clone()), spec.clone(), None);
            file.note = match note {
                NoteChange::Set(text) if !text.is_empty() => Some(text),
                _ => None,
            };
            write_document(&path, &file)?;
            let saved = Saved {
                replaced: false,
                note: NoteChanged::between(None, file.note),
                unread: None,
            };
            return Ok((name, saved));
        }
        unreachable!("a free name is found before the numbers end")
    }

    /// Give the saved job `name` the note `note` — an empty one removes it
    /// — and keep the rest of the job as it is (`blit jobs note`).
    pub fn set_note(&self, name: &str, note: &str) -> io::Result<NoteChanged> {
        let path = self.path(name)?;
        if let Some(problem) = note_problem(note) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, problem));
        }
        let _held = match self.hold() {
            Ok(held) => held,
            // No folder: no saved job at all.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(no_saved(name)),
            Err(error) => return Err(error),
        };
        let mut file = self.load(name)?;
        let before = file.note.take();
        let now = (!note.is_empty()).then(|| note.to_string());
        if before != now {
            file.note = now.clone();
            write_document(&path, &file)?;
        }
        Ok(NoteChanged::between(before, now))
    }

    /// The saved job `name`.
    pub fn load(&self, name: &str) -> io::Result<JobFile> {
        let path = self.path(name)?;
        match fs::read(&path) {
            Ok(bytes) => read_job_file(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(no_saved(name)),
            Err(error) => Err(error),
        }
    }

    /// Remove the saved job `name`.
    pub fn delete(&self, name: &str) -> io::Result<()> {
        let path = self.path(name)?;
        let _held = match self.hold() {
            Ok(held) => held,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(no_saved(name)),
            Err(error) => return Err(error),
        };
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(no_saved(name)),
            other => other,
        }
    }

    /// Every saved job, by name; one this build cannot read is listed with
    /// why. A missing folder holds none.
    pub fn list(&self) -> io::Result<Vec<(String, io::Result<JobFile>)>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut jobs: Vec<(String, io::Result<JobFile>)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry
                    .file_name()
                    .to_str()?
                    .strip_suffix(".json")?
                    .to_string();
                valid_job_name(&name).then(|| {
                    let job = fs::read(entry.path()).and_then(|bytes| read_job_file(&bytes));
                    (name, job)
                })
            })
            .collect();
        jobs.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(jobs)
    }
}

/// The words for a saved job that is not there, the same from every
/// command that names one.
fn no_saved(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("no saved job named {name}"),
    )
}

/// A local endpoint as the spec keeps it: `path` made absolute against
/// `cwd` the way the command read it, its trailing separator kept. `None`
/// when the result is not valid UTF-8 (a spec must name it exactly).
pub fn absolute_local(cwd: &Path, path: &str) -> Option<String> {
    let joined = cwd.join(path);
    let mut text = joined.to_str()?.to_string();
    let trailing = path.ends_with('/') || (cfg!(windows) && path.ends_with('\\'));
    let sep = if cfg!(windows) { '\\' } else { '/' };
    if trailing && !text.ends_with(['/', '\\']) {
        text.push(sep);
    }
    Some(text)
}

/// Read a document `kind` (`format`) from `bytes`: refused unless it names
/// that format and a version this build reads, then parsed whole as that
/// version. The version is read first, untyped, so a newer document's
/// fields are never forced into this version's shape.
fn read_versioned<T: for<'de> Deserialize<'de>>(bytes: &[u8], format: &str) -> io::Result<T> {
    use serde_json::Value;
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let Ok(Value::Object(head)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(invalid(format!("not a {format} document")));
    };
    let named = head.get("format").and_then(Value::as_str).unwrap_or("");
    if named != format {
        return Err(invalid(format!(
            "not a {format} document (format {named:?})"
        )));
    }
    match head.get("version").and_then(Value::as_u64) {
        Some(1) => serde_json::from_slice(bytes)
            .map_err(|error| invalid(format!("a damaged {format} document: {error}"))),
        Some(v) if v > u64::from(VERSION) => Err(invalid(format!(
            "written by a newer blit ({format} version {v}; this one reads up to {VERSION})"
        ))),
        Some(v) => Err(invalid(format!(
            "{format} version {v}, which no blit writes"
        ))),
        None => Err(invalid(format!("a {format} document without a version"))),
    }
}

/// A job spec from a document's bytes.
pub fn read_spec(bytes: &[u8]) -> io::Result<JobSpec> {
    let spec = read_versioned(bytes, SPEC_FORMAT)?;
    check_selection(&spec)?;
    Ok(spec)
}

/// LIST_JOBS "The saved selection": a list's selection is checked as its
/// job is read — a job file is text anyone can edit.
fn check_selection(spec: &JobSpec) -> io::Result<()> {
    match &spec.selection {
        // A list's job is a copy (LIST_JOBS slice 2; `mirror` with a list is
        // slice 4's, and `move` takes none).
        Some(_) if spec.verb != "copy" => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "its list's selection is refused: a job made from a list is a copy, and this one \
                 is a {}",
                spec.verb
            ),
        )),
        Some(selection) => selection
            .check()
            .map_err(|refused| io::Error::new(io::ErrorKind::InvalidData, refused)),
        None => Ok(()),
    }
}

/// A run record from a document's bytes.
pub fn read_record(bytes: &[u8]) -> io::Result<RunRecord> {
    let mut record: RunRecord = read_versioned(bytes, RECORD_FORMAT)?;
    // Review cr-jl4fix4-2: a record from between the raw list and the
    // exact marker keeps identities already; only one with neither key is
    // text-only.
    if !record.left_in_place_exact {
        if let Ok(serde_json::Value::Object(keys)) =
            serde_json::from_slice::<serde_json::Value>(bytes)
        {
            if keys.contains_key("left_in_place_raw") && !keys.contains_key("left_in_place_exact") {
                record.left_in_place_exact = true;
            }
        }
    }
    Ok(record)
}

/// Write `value` to `path` whole: a temp file beside it, synced, then
/// renamed over it.
///
/// Review cr-jl3a-2: each write stages in a file of its own — two writers
/// of one document (two `blit jobs` commands settling the same run) never
/// share one — and the folder is synced after the rename, so the new
/// document survives a crash.
pub fn write_document(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no file", path.display()),
        )
    })?;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = std::ffi::OsString::from(".");
    staged.push(name);
    staged.push(format!(".{}{TEMP_SUFFIX}", crate::job_log::new_run_id()?));
    let temp = dir.join(staged);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        // Through a buffer: written straight to the file, the serializer
        // makes a system call per token — most of a record's cost
        // (JOB_LOGS jl-5).
        let mut out = io::BufWriter::new(&mut file);
        serde_json::to_writer_pretty(&mut out, value)?;
        out.write_all(b"\n")?;
        out.flush()?;
        drop(out);
        crate::job_log::sync_all(&file)?;
        drop(file);
        fs::rename(&temp, path)?;
        crate::job_log::sync_dir(dir);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// A machine's run records: `<per-user folder>/jobs/runs/`.
#[derive(Clone, Debug)]
pub struct RunStore {
    dir: PathBuf,
}

/// A run in the store whose command is going: holds the run's lock, so the
/// record reads `running` until it is replaced, or `interrupted` if the
/// command dies first. Dropping it lets go.
#[derive(Debug)]
pub struct LiveRun {
    _lock: File,
    lock_path: PathBuf,
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// A run as the store lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredRun {
    pub record: RunRecord,
    pub spec_path: PathBuf,
    pub record_path: PathBuf,
}

impl RunStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, run_id: &str, suffix: &str) -> PathBuf {
        self.dir.join(format!("{run_id}{suffix}"))
    }

    /// Record a run starting: its spec, written once, and its record,
    /// `running`, under the run's lock, held until the returned
    /// [`LiveRun`] drops.
    pub fn begin(&self, spec: &JobSpec, record: &RunRecord) -> io::Result<LiveRun> {
        if !crate::job_log::valid_id(&record.run_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{:?} cannot name a run", record.run_id),
            ));
        }
        fs::create_dir_all(&self.dir)?;
        let lock_path = self.path(&record.run_id, LOCK_SUFFIX);
        let lock = open_lock(&lock_path)?;
        lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("run {} is already going", record.run_id),
            ),
            fs::TryLockError::Error(error) => error,
        })?;
        let live = LiveRun {
            _lock: lock,
            lock_path,
        };
        write_document(&self.path(&record.run_id, SPEC_SUFFIX), spec)?;
        write_document(&self.path(&record.run_id, RECORD_SUFFIX), record)?;
        Ok(live)
    }

    /// Replace a run's record.
    pub fn update(&self, record: &RunRecord) -> io::Result<()> {
        write_document(&self.path(&record.run_id, RECORD_SUFFIX), record)
    }

    /// A run's spec and record.
    pub fn load(&self, run_id: &str) -> io::Result<(JobSpec, RunRecord)> {
        if !crate::job_log::valid_id(run_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{run_id:?} is not a job ID"),
            ));
        }
        let spec = read_spec(&fs::read(self.path(run_id, SPEC_SUFFIX))?)?;
        let record = self.settled(read_record(&fs::read(self.path(run_id, RECORD_SUFFIX))?)?);
        Ok((spec, record))
    }

    /// `record` as it stands: a `running` record whose command has died
    /// (its lock is free) becomes `interrupted`, on disk too.
    fn settled(&self, mut record: RunRecord) -> RunRecord {
        if record.state != RunState::Running {
            return record;
        }
        let lock_path = self.path(&record.run_id, LOCK_SUFFIX);
        let Ok(lock) = open_lock(&lock_path) else {
            return record;
        };
        if lock.try_lock().is_err() {
            // Its command is going.
            return record;
        }
        // Re-read under the lock: the command may have finished between.
        if let Ok(now) =
            fs::read(self.path(&record.run_id, RECORD_SUFFIX)).and_then(|bytes| read_record(&bytes))
        {
            record = now;
        }
        if record.state == RunState::Running {
            record.state = RunState::Interrupted;
            record.outcome.get_or_insert(Outcome::Interrupted);
            record.reached_end = Some(false);
            record
                .detail
                .get_or_insert_with(|| "its command stopped before the run ended".into());
            if let Err(error) = self.update(&record) {
                log::warn!(
                    "job records: could not mark run {} interrupted: {error}",
                    record.run_id
                );
            }
        }
        drop(lock);
        let _ = fs::remove_file(&lock_path);
        record
    }

    /// Every run in the store, newest first, each settled (see
    /// [`load`](Self::load)). A record this build cannot read is skipped
    /// with a warning; a missing folder holds none.
    pub fn list(&self) -> io::Result<Vec<StoredRun>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut runs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(run_id) = name.to_str().and_then(|n| n.strip_suffix(RECORD_SUFFIX)) else {
                continue;
            };
            if !crate::job_log::valid_id(run_id) {
                continue;
            }
            let record = match fs::read(entry.path()).and_then(|bytes| read_record(&bytes)) {
                Ok(record) => record,
                Err(error) => {
                    log::warn!("job records: skipping {}: {error}", entry.path().display());
                    continue;
                }
            };
            runs.push(StoredRun {
                spec_path: self.path(run_id, SPEC_SUFFIX),
                record_path: entry.path(),
                record: self.settled(record),
            });
        }
        runs.sort_by(|a, b| {
            b.record
                .started_ms
                .cmp(&a.record.started_ms)
                .then_with(|| b.record.run_id.cmp(&a.record.run_id))
        });
        Ok(runs)
    }

    /// Remove the oldest runs beyond the newest `keep`, never one running
    /// or waiting on a daemon; returns the runs removed. Holds the folder's
    /// prune lock throughout, so two runs finishing at once do not race.
    ///
    /// JOB_LOGS jl-5 (FAST): newest by when each record was last written —
    /// a record is replaced whole, so an ended run's time is its end and a
    /// running one's its start; the order the log folder's
    /// [`prune`](crate::job_log::prune) keeps — with names breaking ties.
    /// Only the records beyond the newest `keep` are read, each settled
    /// (see [`load`](Self::load)); one this build cannot read is left.
    pub fn prune(&self, keep: usize) -> io::Result<Vec<String>> {
        let lock = match open_lock(&self.dir.join(PRUNE_LOCK)) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        lock.lock()?;
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name();
            let Some(run_id) = name.to_str().and_then(|n| n.strip_suffix(RECORD_SUFFIX)) else {
                continue;
            };
            if !crate::job_log::valid_id(run_id) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if meta.is_file() {
                records.push((modified, run_id.to_string()));
            }
        }
        // Newest first; names break ties so the order is the same every time.
        records.sort_by(|a, b| b.cmp(a));
        let mut removed = Vec::new();
        for (_, run_id) in records.into_iter().skip(keep) {
            let record_path = self.path(&run_id, RECORD_SUFFIX);
            let record = match fs::read(&record_path).and_then(|bytes| read_record(&bytes)) {
                Ok(record) => self.settled(record),
                Err(error) => {
                    log::warn!(
                        "job records: not pruning {}: {error}",
                        record_path.display()
                    );
                    continue;
                }
            };
            if matches!(record.state, RunState::Running | RunState::Waiting { .. }) {
                continue;
            }
            match fs::remove_file(&record_path) {
                Ok(()) => {
                    let _ = fs::remove_file(self.path(&run_id, SPEC_SUFFIX));
                    removed.push(run_id);
                }
                Err(error) => {
                    log::warn!("job records: could not prune run {run_id}: {error}")
                }
            }
        }
        Ok(removed)
    }
}

/// What a daemon says of a run that went on on it (`--detach`).
#[derive(Clone, Debug, PartialEq)]
pub enum DaemonAnswer {
    /// The run ended: its record, filled in from the daemon.
    Ended(Box<RunRecord>),
    /// The run goes on.
    Going,
}

/// What a daemon's log of a run says, as read for the run's record.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogRead {
    /// Logs read (one per session of the run on that daemon).
    pub logs: usize,
    /// One of them is still being written, or waits for recovery.
    pub unfinished: bool,
    /// One says events were lost (`log-incomplete`).
    pub incomplete: bool,
    /// log-not-its-own: one is not the log asked for — another run's, or one
    /// that does not open with its `run-start`, or (cr-jlr1-1) one whose
    /// `run-start` is not its writer's, rebuilt from the log's name — and
    /// nothing was taken from it.
    pub not_its_own: bool,
    /// Its `run-end`: when, how, and why.
    pub ended: Option<(u64, Outcome, Option<String>)>,
    pub summary: Option<crate::job_log::Summary>,
    pub failures: Vec<Failure>,
    /// The failures whose event says the write left its own incomplete
    /// copy, by text and escaped bytes (review cr-jl4fix2-1: the status is
    /// the entry's, not its text's).
    pub left_in_place: Vec<(String, Option<String>)>,
    /// cr-ecm34-6, cr-ecm35-5: the failures whose event does not say whether
    /// their write left its copy — a log written before the field, or a file
    /// past a cut list — by identity; a later copy of one, or a later event
    /// that says, settles it. While any stays, `left_in_place` is not the
    /// whole list.
    pub left_unknown: Vec<(String, Option<String>)>,
    /// cr-ecm41-2, cr-ecm42-2: the session's log being read, held on its own
    /// to the shape every reader asks of a log (cr-ecm42-1, [`LogShape`]) —
    /// its own summary, holding the evidence, then its own end; another
    /// session's do not stand for it.
    ///
    /// [`LogShape`]: crate::job_log::LogShape
    shape: crate::job_log::LogShape,
    /// cr-ecm43-4: a session's log is being read — begun, not yet ended.
    open: bool,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at each failed file's
    /// place as its session ended (`file-place`), by identity.
    pub places: Vec<((String, Option<String>), crate::job_log::PlaceAtEnd)>,
    /// cancelled-record-zero-counts: the files the logs say were copied
    /// whole, and the entries they say were deleted — a run's account where
    /// it ended before its summary.
    pub copied: u64,
    pub deleted: u64,
}

impl LogRead {
    /// cr-ecm41-2: one session's log begins; its events are numbered from 0.
    /// cr-ecm43-4: one begun while another is read ends that one here, held
    /// to its shape like any other. cr-ecm43-2: `expected` is the log asked
    /// for — its run-start must name it; with none, the log is not whole.
    pub fn begin_log(&mut self, expected: Option<crate::job_log::LogKey>) {
        if self.open {
            self.end_log();
        }
        self.logs += 1;
        self.shape = expected
            .map(crate::job_log::LogShape::of)
            .unwrap_or_default();
        self.open = true;
    }

    /// cr-ecm41-2: that log ends here. It lost nothing only where it gave
    /// its own summary and its end — another session's do not stand for it.
    pub fn end_log(&mut self) {
        if !self.shape.whole() {
            self.incomplete = true;
        }
        self.open = false;
    }

    /// Review cr-jl3a-1: the log alone says how the run ended only when it
    /// is finished, ends with its `run-end` and `summary`, and lost nothing.
    /// cr-ecm41-1: and its summary says every event reached it.
    /// cr-ecm43-4: and the session still being read is whole so far: asked
    /// before its `end_log`, a log that went on past its end was complete.
    pub fn complete(&self) -> bool {
        self.logs > 0
            && !self.unfinished
            && !self.incomplete
            && (!self.open || self.shape.whole())
            && self.ended.is_some()
            && self
                .summary
                .is_some_and(|summary| summary.all_events_logged)
    }

    /// Take in one line of the log: its failures (each once), summary and
    /// end, and whether anything was lost — a `log-incomplete` event or a
    /// line that cannot be read.
    pub fn read_line(&mut self, line: crate::job_log::LogLine) {
        use crate::job_log::{EventBody, LogLine};
        // log-line-outside-a-log: a line given with no log begun is no log's.
        // Nothing is taken from it, and the read is not whole: taken, a
        // failure read after a whole log's end was kept in a read still
        // called complete.
        if !self.open {
            self.incomplete = true;
            return;
        }
        let LogLine::Event(event) = line else {
            self.shape.lost();
            self.incomplete = true;
            return;
        };
        // cr-ecm41-2: every event its writer numbered, in order, and nothing
        // after its end. Read without, a log missing two events in its middle
        // named a file that had landed as the one that failed, in a record it
        // called whole.
        self.shape.take(&event);
        // log-not-its-own: a log that is not the one asked for gives the read
        // nothing — no failure, no summary, no end. Taken, another run's
        // whole log read for this one was rightly not complete, and then
        // ended this run as that one had ended, where its daemon no longer
        // knew the job.
        if !self.shape.its_own() {
            self.incomplete = true;
            self.not_its_own = true;
            return;
        }
        match event.body {
            EventBody::FileFailed {
                path,
                reason,
                raw,
                left_in_place,
                directory,
            } => {
                let identity = (path.clone(), raw.clone());
                // cr-ecm36-6: an unknown is settled by what the destination
                // shows — a copy, a removal, a leftover confirmed — never by
                // a later failure saying it left nothing: that attempt may
                // never have touched the destination.
                match left_in_place {
                    None if !self.left_unknown.contains(&identity) => {
                        self.left_unknown.push(identity)
                    }
                    Some(true) => self.left_unknown.retain(|unknown| unknown != &identity),
                    None | Some(false) => {}
                }
                if left_in_place == Some(true)
                    && !self
                        .left_in_place
                        .iter()
                        .any(|left| left.0 == path && left.1 == raw)
                {
                    self.left_in_place.push((path.clone(), raw.clone()));
                }
                match self
                    .failures
                    .iter_mut()
                    .find(|seen| seen.path == path && seen.raw == raw)
                {
                    // TREE_FIDELITY D7 (slice 3): a directory's, whichever
                    // of its failures said so.
                    Some(seen) => seen.directory |= directory,
                    None => self.failures.push(Failure {
                        path,
                        reason,
                        raw,
                        place: None,
                        directory,
                    }),
                }
            }
            // TRANSFER_RULINGS T2 (a later retry): what stood at a failed
            // file's place as the session ended — the latest said wins.
            EventBody::FilePlace { path, raw, place } => {
                self.places
                    .retain(|(seen, _)| seen.0 != path || seen.1 != raw);
                self.places.push(((path, raw), place));
            }
            // Review cr-jl4fix1-1: the run's terminal state — a file a
            // later event landed, by the same identity, failed no more.
            // Review cr-jl4fix5-1: a send is not a landing; only a copy
            // clears a leftover (these are destination logs, which record
            // no sends — kept for the principle).
            EventBody::FileCopied { path, raw, .. } => {
                self.copied += 1;
                self.places
                    .retain(|(seen, _)| !(seen.0 == path && seen.1 == raw));
                self.failures
                    .retain(|failed| !(failed.path == path && failed.raw == raw));
                self.left_in_place
                    .retain(|left| !(left.0 == path && left.1 == raw));
                self.left_unknown
                    .retain(|unknown| !(unknown.0 == path && unknown.1 == raw));
            }
            EventBody::FileSent { path, raw } => {
                self.failures
                    .retain(|failed| !(failed.path == path && failed.raw == raw));
            }
            // cr-ecm36-6: a file removed from the destination leaves nothing
            // of the run's there.
            EventBody::FileDeleted { path, raw } => {
                self.deleted += 1;
                self.left_in_place
                    .retain(|left| !(left.0 == path && left.1 == raw));
                self.left_unknown
                    .retain(|unknown| !(unknown.0 == path && unknown.1 == raw));
            }
            EventBody::Summary(summary) => self.summary = Some(summary),
            EventBody::RunEnd { outcome, detail } => {
                self.ended = Some((event.ts_ms, outcome, detail));
            }
            EventBody::LogIncomplete { .. } => self.incomplete = true,
            _ => {}
        }
    }

    /// `record` ended as this log says, its failures `truncated` or not.
    fn ended_record(&self, record: &RunRecord, truncated: bool) -> RunRecord {
        let mut ended = record.clone();
        let (ended_ms, outcome, detail) = self.ended.clone().unwrap_or((
            now_ms(),
            Outcome::Interrupted,
            Some("its log has no end".into()),
        ));
        ended.ended_ms = Some(ended_ms);
        ended.state = match outcome {
            Outcome::Interrupted => RunState::Interrupted,
            _ => RunState::Finished,
        };
        ended.outcome = Some(outcome);
        ended.detail = detail;
        // retry-of-unfinished-run-noop: the daemon's run reached its end
        // when its log says it ended `ok`, or `failed` after its summary —
        // the account of a run that ran through; cancelled, interrupted, or
        // failed with no summary, it stopped before.
        ended.reached_end = Some(match outcome {
            Outcome::Ok => true,
            Outcome::Failed => self.summary.is_some(),
            Outcome::Cancelled | Outcome::Interrupted | Outcome::Detached => false,
        });
        if let Some(summary) = &self.summary {
            ended.files_copied = summary.files_copied;
            ended.directories_made = summary.directories_made;
            ended.links_made = summary.links_made;
            ended.not_carried = summary.not_carried;
            ended.files_deleted = summary.files_deleted;
            ended.files_failed = summary.files_failed;
            ended.bytes_copied = summary.bytes_copied;
        } else {
            // cancelled-record-zero-counts: a run that ended before its
            // summary did what its log says it did.
            ended.files_copied = self.copied;
            ended.files_deleted = self.deleted;
            ended.files_failed = self.failures.len() as u64;
        }
        ended.failures = self.failures_with_places();
        // cr-ecm36-7: a list the log's file events made names files only.
        ended.failures_are_files = true;
        ended.failures_truncated = truncated;
        (ended.left_in_place, ended.left_in_place_raw) = self.left_in_place_lists();
        ended.left_in_place_exact = true;
        ended.left_in_place_truncated = truncated || !self.left_unknown.is_empty();
        ended.dispositions_exact = true;
        ended
    }

    /// The failures the log names, each with the place the log said it had
    /// as its session ended (TRANSFER_RULINGS T2, a later retry), if it said.
    fn failures_with_places(&self) -> Vec<Failure> {
        self.failures
            .iter()
            .map(|failure| {
                let mut failure = failure.clone();
                failure.place = self
                    .places
                    .iter()
                    .find(|((path, raw), _)| *path == failure.path && *raw == failure.raw)
                    .map(|(_, place)| place.clone());
                failure
            })
            .collect()
    }

    /// The left-in-place identities as a record keeps them: the names of
    /// those named by their text, the escaped bytes of the rest.
    fn left_in_place_lists(&self) -> (Vec<String>, Vec<String>) {
        let mut text = Vec::new();
        let mut raw = Vec::new();
        for (path, bytes) in &self.left_in_place {
            match bytes {
                Some(bytes) => raw.push(bytes.clone()),
                None => text.push(path.clone()),
            }
        }
        (text, raw)
    }
}

/// How a waiting run ended, from what its daemon said (plan "Detached
/// jobs", review cr-jl3a-1): its log of the run when that is
/// [complete](LogRead::complete); otherwise the daemon's own job state —
/// `job`, `None` when it was not asked — decides: still active, it goes on;
/// finished, it ended as the job record says, keeping the failures the log
/// names (marked truncated, as the log is not whole); unknown to the
/// daemon, a finished log with its `run-end` is the best account left
/// (truncated), and anything less an error.
pub fn settle(
    record: &RunRecord,
    read: &LogRead,
    job: Option<&crate::admin::jobs::WatchSnapshot>,
) -> eyre::Result<DaemonAnswer> {
    use crate::admin::jobs::WatchSnapshot;
    if read.complete() {
        // A list shorter than the summary's count is not the whole list.
        let named_all = read
            .summary
            .is_some_and(|summary| read.failures.len() as u64 >= summary.files_failed);
        return Ok(DaemonAnswer::Ended(Box::new(
            read.ended_record(record, !named_all),
        )));
    }
    let (daemon, job_id) = match &record.state {
        RunState::Waiting { daemon, job_id } => (daemon.as_str(), job_id.as_str()),
        _ => return Ok(DaemonAnswer::Ended(Box::new(record.clone()))),
    };
    match job {
        Some(WatchSnapshot::Active(_)) => Ok(DaemonAnswer::Going),
        Some(WatchSnapshot::Finished(job)) => {
            let mut ended = record.clone();
            ended.ended_ms = Some(job.start_unix_ms.saturating_add(job.duration_ms));
            ended.state = RunState::Finished;
            let (outcome, detail) = match (job.ok, job.files_failed) {
                // TREE_FIDELITY D9 (slice 4): by the one rule, what its
                // source did not carry among what it failed.
                (true, failed) => Outcome::of_an_ended_run(
                    failed,
                    &crate::not_carried::NotCarriedCounts::from_wire(&job.not_carried),
                ),
                // cancel-has-no-kind: by its kind, which needs no words.
                (false, _) if job.cancelled => (Outcome::Cancelled, None),
                (false, _) => (Outcome::Failed, Some(job.error_message.clone())),
            };
            ended.outcome = Some(outcome);
            ended.detail = detail;
            // retry-of-unfinished-run-noop: a job the daemon scored `ok`
            // ran to its end, its failed files counted; one it did not
            // stopped before.
            ended.reached_end = Some(job.ok);
            ended.files_copied = job.files;
            ended.directories_made = job.directories_made;
            ended.links_made = job.links_made;
            ended.not_carried = crate::not_carried::NotCarriedCounts::from_wire(&job.not_carried);
            ended.files_deleted = job.entries_deleted;
            ended.bytes_copied = job.bytes;
            ended.files_failed = job.files_failed;
            ended.failures = read.failures_with_places();
            ended.failures_are_files = true;
            ended.failures_truncated = job.files_failed > 0;
            (ended.left_in_place, ended.left_in_place_raw) = read.left_in_place_lists();
            ended.left_in_place_exact = true;
            ended.left_in_place_truncated = job.files_failed > 0;
            ended.dispositions_exact = true;
            Ok(DaemonAnswer::Ended(Box::new(ended)))
        }
        Some(WatchSnapshot::NotFound) | None => {
            if read.logs > 0 && !read.unfinished && read.ended.is_some() {
                return Ok(DaemonAnswer::Ended(Box::new(
                    read.ended_record(record, true),
                )));
            }
            let why = if read.logs == 0 {
                "and no log of it"
            } else if read.not_its_own && read.ended.is_none() {
                "and the log kept there under its name is not its own"
            } else {
                "and its log there is unfinished"
            };
            Err(eyre::eyre!(
                "{daemon} has no record of job {job_id} (run {}) any more, {why}",
                record.run_id
            ))
        }
    }
}

/// Ask the daemon a waiting run went on on how it ended — its log of the
/// run, by run ID, and, unless that is complete, its job state — and
/// [`settle`] it. An error when the daemon cannot be reached or knows
/// nothing of the run. A record not waiting is returned as it is.
pub async fn ask_daemon(record: &RunRecord) -> eyre::Result<DaemonAnswer> {
    use crate::admin::jobs;
    use crate::job_log::{LogLines, Role};
    use crate::remote::endpoint::RemoteEndpoint;
    use eyre::WrapErr;
    use std::sync::{Arc, Mutex};

    let RunState::Waiting { daemon, job_id } = &record.state else {
        return Ok(DaemonAnswer::Ended(Box::new(record.clone())));
    };
    let remote = RemoteEndpoint::parse(daemon)
        .wrap_err_with(|| format!("parsing the daemon address {daemon:?}"))?;

    let read = Arc::new(Mutex::new(LogRead::default()));
    let sink = Arc::clone(&read);
    let run_id = record.run_id.clone();
    let fetched = jobs::read_job_logs(
        &remote,
        &record.run_id,
        Some(Role::Destination),
        false,
        move |header, lines| {
            let mut read = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // cr-ecm43-2: the log asked for — this run's, as a destination —
            // kept by the participant and in the attempt its header names.
            read.begin_log(
                crate::job_log::LogKey::new(
                    run_id.as_str(),
                    header.participant.as_str(),
                    Role::Destination,
                    header.attempt,
                )
                .ok(),
            );
            read.unfinished |= !header.finished;
            for line in LogLines::new(lines) {
                read.read_line(line?);
            }
            read.end_log();
            Ok(())
        },
    )
    .await;
    let mut read =
        std::mem::take(&mut *read.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    if fetched.is_err() {
        // Whatever arrived before the failure is not the whole log.
        read.incomplete = true;
    }
    if read.complete() {
        return settle(record, &read, None);
    }
    let state = jobs::query(&remote, 0)
        .await
        .wrap_err_with(|| format!("asking {daemon} how job {job_id} ended"))?;
    settle(record, &read, Some(&jobs::watch_snapshot(&state, job_id)))
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: &str = "0123456789abcdef0123456789abcdef";

    /// cr-ecm43-2: the log these tests' detached reader asks for — this
    /// run's, kept by `m1` as its destination, its first attempt.
    fn asked() -> crate::job_log::LogKey {
        crate::job_log::LogKey::new(RUN, "m1", crate::job_log::Role::Destination, 1).unwrap()
    }

    /// A log's run-start, as its writer writes it first, naming `run_id`'s
    /// log kept by `m1` as its destination.
    fn started(run_id: &str) -> crate::job_log::EventBody {
        crate::job_log::EventBody::RunStart(Box::new(crate::job_log::RunStart {
            format: crate::job_log::FORMAT.into(),
            version: crate::job_log::VERSION,
            run_id: run_id.into(),
            participant: "m1".into(),
            role: crate::job_log::Role::Destination,
            attempt: 1,
            host: String::new(),
            build: String::new(),
            run: Default::default(),
            rebuilt_from_name: Some(false),
        }))
    }

    fn set_mtime(path: &Path, secs: i64) {
        std::fs::set_times(
            path,
            std::fs::FileTimes::new().set_modified(crate::wire_metadata::system_time_of(secs)),
        )
        .unwrap();
    }

    /// retry-of-unfinished-run-noop: whether a run reached its end, by its
    /// record. One of this build says it; one from before says it by its
    /// outcome and account — a `failed` run that counted no failed file
    /// stopped on an error before its end. A detached run's daemon says it.
    #[test]
    fn a_record_says_whether_its_run_reached_its_end() {
        let running = RunRecord::starting(RUN, &spec());
        assert_eq!(running.reached_end, Some(false));
        assert!(!running.reached_its_end());
        let ended = |outcome, failed, reached| RunRecord {
            state: RunState::Finished,
            outcome: Some(outcome),
            files_failed: failed,
            reached_end: reached,
            ..running.clone()
        };
        for (record, reached) in [
            (ended(Outcome::Ok, 0, Some(true)), true),
            (ended(Outcome::Failed, 2, Some(true)), true),
            (ended(Outcome::Failed, 0, Some(false)), false),
            (ended(Outcome::Failed, 2, Some(false)), false),
            // From before the field: its outcome and its account.
            (ended(Outcome::Ok, 0, None), true),
            (ended(Outcome::Failed, 2, None), true),
            (ended(Outcome::Failed, 0, None), false),
            (ended(Outcome::Cancelled, 0, None), false),
            (ended(Outcome::Interrupted, 0, None), false),
        ] {
            assert_eq!(record.reached_its_end(), reached, "{record:?}");
        }
        let interrupted = RunRecord {
            state: RunState::Interrupted,
            ..ended(Outcome::Interrupted, 0, None)
        };
        assert!(!interrupted.reached_its_end());

        let mut waiting = running.clone();
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        for (ok, reached) in [(true, true), (false, false)] {
            let job = crate::generated::TransferRecord {
                transfer_id: "t1-0".into(),
                ok,
                files: 3,
                ..crate::generated::TransferRecord::default()
            };
            let read = LogRead::default();
            match settle(
                &waiting,
                &read,
                Some(&crate::admin::jobs::WatchSnapshot::Finished(job)),
            )
            .unwrap()
            {
                DaemonAnswer::Ended(ended) => {
                    assert_eq!(ended.reached_its_end(), reached, "{ended:?}")
                }
                DaemonAnswer::Going => panic!("the job finished"),
            }
        }
    }

    /// cancel-has-no-kind: a detached run its daemon cancelled is recorded
    /// as cancelled, by the job's kind, whatever words its row keeps.
    #[test]
    fn a_detached_run_its_daemon_cancelled_is_recorded_cancelled() {
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let job = crate::generated::TransferRecord {
            transfer_id: "t1-0".into(),
            ok: false,
            cancelled: true,
            files: 2,
            error_message: "words for people".into(),
            ..crate::generated::TransferRecord::default()
        };
        let read = LogRead::default();
        match settle(
            &waiting,
            &read,
            Some(&crate::admin::jobs::WatchSnapshot::Finished(job)),
        )
        .unwrap()
        {
            DaemonAnswer::Ended(ended) => {
                assert_eq!(ended.outcome, Some(Outcome::Cancelled), "{ended:?}");
                assert_eq!(ended.detail, None, "{ended:?}");
                assert_eq!(ended.files_copied, 2);
            }
            DaemonAnswer::Going => panic!("the job finished"),
        }
    }

    /// cancelled-record-zero-counts: a detached run whose daemon's log
    /// ended before its summary did what the log says it did.
    #[test]
    fn a_log_with_no_summary_gives_the_account_its_lines_give() {
        let read = LogRead {
            copied: 3,
            deleted: 2,
            ended: Some((1, Outcome::Cancelled, None)),
            ..LogRead::default()
        };
        let ended = read.ended_record(&RunRecord::starting(RUN, &spec()), false);
        assert_eq!(
            (ended.files_copied, ended.files_deleted, ended.files_failed),
            (3, 2, 0)
        );
        assert!(!ended.reached_its_end());
    }

    fn spec() -> JobSpec {
        JobSpec::new(
            "m1",
            "copy",
            "/home/me".into(),
            SpecEndpoint::Local {
                path: "/home/me/src/".into(),
            },
            SpecEndpoint::Remote {
                locator: "server:/backup/me".into(),
                host: "server".into(),
                port: 9031,
                module: Some("backup".into()),
                path: "me".into(),
            },
            SpecOptions {
                checksum: true,
                delete_scope: "subset".into(),
                exclude: vec!["*.tmp".into()],
                ..SpecOptions::default()
            },
            Some(vec!["a.txt".into()]),
        )
    }

    #[test]
    fn a_run_reads_back_as_written_and_settles_when_its_command_ends() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path().join("runs"));
        let job = spec();
        let record = RunRecord::starting(RUN, &job);
        let live = store.begin(&job, &record).unwrap();

        let (read_spec, read_record) = store.load(RUN).unwrap();
        assert_eq!(read_spec, job);
        // Its command holds the lock: still running.
        assert_eq!(read_record.state, RunState::Running);
        assert!(
            store.begin(&spec(), &record).is_err(),
            "one command per run"
        );

        let mut done = read_record;
        done.state = RunState::Finished;
        done.outcome = Some(Outcome::Ok);
        done.files_copied = 3;
        store.update(&done).unwrap();
        drop(live);
        assert_eq!(store.load(RUN).unwrap().1, done);
        assert!(!dir.path().join("runs").join(format!("{RUN}.lock")).exists());
    }

    #[test]
    fn a_record_left_running_without_its_lock_settles_as_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        drop(
            store
                .begin(&spec(), &RunRecord::starting(RUN, &spec()))
                .unwrap(),
        );
        // As a killed command leaves it: the record says running, and no
        // one holds its lock.
        let record = store.load(RUN).unwrap().1;
        assert_eq!(record.state, RunState::Interrupted);
        assert_eq!(record.outcome, Some(Outcome::Interrupted));
        // On disk too.
        let on_disk =
            read_record(&fs::read(dir.path().join(format!("{RUN}.run.json"))).unwrap()).unwrap();
        assert_eq!(on_disk.state, RunState::Interrupted);
    }

    /// Review cr-jl3a-2: writers of one document at once never share a
    /// staging file — every write lands whole, and none fails.
    #[test]
    fn concurrent_writes_of_one_record_each_land_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{RUN}.run.json"));
        let record = RunRecord::starting(RUN, &spec());
        let writers: Vec<_> = (0..8u64)
            .map(|n| {
                let (path, mut record) = (path.clone(), record.clone());
                std::thread::spawn(move || {
                    for round in 0..40 {
                        record.files_copied = n * 1000 + round;
                        write_document(&path, &record).expect("every write lands");
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let landed = read_record(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(landed.files_copied % 1000, 39, "a whole last write");
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(left.len(), 1, "no staging file left: {left:?}");
    }

    #[test]
    fn documents_of_another_format_or_a_newer_version_are_refused() {
        let mut value = serde_json::to_value(spec()).unwrap();
        assert!(read_spec(&serde_json::to_vec(&value).unwrap()).is_ok());
        value["version"] = 2.into();
        let error = read_spec(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(error.to_string().contains("newer blit"), "{error}");
        value["version"] = 0.into();
        assert!(read_spec(&serde_json::to_vec(&value).unwrap()).is_err());
        value["version"] = 1.into();
        value["format"] = "blit-run-record".into();
        assert!(read_spec(&serde_json::to_vec(&value).unwrap()).is_err());
        // An option this build does not know: refused, not run without it.
        value["format"] = SPEC_FORMAT.into();
        value["options"]["compress"] = true.into();
        let error = read_spec(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(error.to_string().contains("compress"), "{error}");
    }

    #[test]
    fn pruning_keeps_the_newest_and_never_a_live_or_waiting_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let ids: Vec<String> = (0..5).map(|n| format!("{n:032x}")).collect();
        let mut live = Vec::new();
        for (n, id) in ids.iter().enumerate() {
            let mut record = RunRecord::starting(id, &spec());
            record.started_ms = 1000 + n as u64;
            let guard = store.begin(&spec(), &record).unwrap();
            record.state = match n {
                // The oldest is waiting on a daemon; the next is running.
                0 => RunState::Waiting {
                    daemon: "server:9031".into(),
                    job_id: "t1-0".into(),
                },
                1 => RunState::Running,
                _ => RunState::Finished,
            };
            store.update(&record).unwrap();
            if n == 1 {
                live.push(guard);
            }
        }
        // JOB_LOGS jl-5: newest by when each record was last written, not
        // by start or by name — run 2 ended after run 3 (and 4), so it is
        // the one kept over run 3.
        for (n, secs) in [(0, 100), (1, 200), (2, 500), (3, 300), (4, 400)] {
            set_mtime(&dir.path().join(format!("{}.run.json", ids[n])), secs);
        }
        let removed = store.prune(2).unwrap();
        // Newest two kept (2, 4); 3 removed; 1 is running, 0 waiting.
        assert_eq!(removed, vec![ids[3].clone()]);
        let left: Vec<String> = store
            .list()
            .unwrap()
            .into_iter()
            .map(|run| run.record.run_id)
            .collect();
        assert_eq!(
            left,
            vec![
                ids[4].clone(),
                ids[2].clone(),
                ids[1].clone(),
                ids[0].clone()
            ]
        );
        assert!(!dir.path().join(format!("{}.spec.json", ids[3])).exists());
    }

    /// JOB_LOGS jl-5 (FAST): pruning reads only the records beyond the
    /// newest `keep` — never the ones it keeps — so its cost does not grow
    /// with the history kept.
    #[test]
    fn pruning_reads_only_the_records_it_may_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let ids: Vec<String> = (0..4).map(|n| format!("{n:032x}")).collect();
        let record_path = |n: usize| dir.path().join(format!("{}.run.json", ids[n]));
        for (n, id) in ids.iter().enumerate() {
            let mut record = RunRecord::starting(id, &spec());
            record.state = RunState::Finished;
            drop(store.begin(&spec(), &record).unwrap());
            set_mtime(&record_path(n), 100 + n as i64);
        }
        // The newest is one this build cannot read (a newer blit wrote it)…
        fs::write(record_path(3), b"{ not a record this build reads").unwrap();
        set_mtime(&record_path(3), 103);
        // …and, on Unix, the next cannot be read at all.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(record_path(2), fs::Permissions::from_mode(0o000)).unwrap();
        }

        let removed = store.prune(2).unwrap();

        assert_eq!(removed, vec![ids[1].clone(), ids[0].clone()]);
        assert!(record_path(3).exists() && record_path(2).exists());
        assert!(!dir.path().join(format!("{}.spec.json", ids[0])).exists());
    }

    /// TRANSFER_RULINGS T2 (a later retry): a detached run's record takes
    /// each failed file's place from its daemon's log (`file-place`) — the
    /// latest said — and a record written so reads back as it was written.
    /// One from before the field has none: nothing is known of the place.
    #[test]
    fn a_detached_runs_record_keeps_each_failed_files_place() {
        use crate::job_log::{Event, EventBody, LogLine, PlaceAtEnd, Summary};
        let event = |seq, body| {
            LogLine::Event(Event {
                ts_ms: 5,
                seq,
                body,
            })
        };
        let place = |path: &str, place: PlaceAtEnd| EventBody::FilePlace {
            path: path.into(),
            raw: None,
            place,
        };
        let mut read = LogRead::default();
        read.begin_log(Some(asked()));
        for (seq, body) in [
            started(RUN),
            EventBody::FileFailed {
                path: "y.txt".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
            place("y.txt", PlaceAtEnd::Empty),
            place(
                "y.txt",
                PlaceAtEnd::OtherName {
                    path: "x.txt".into(),
                    raw: None,
                },
            ),
            EventBody::Summary(Summary {
                files_failed: 1,
                all_events_logged: true,
                ..Summary::default()
            }),
            EventBody::RunEnd {
                outcome: Outcome::Failed,
                detail: None,
            },
        ]
        .into_iter()
        .enumerate()
        {
            read.read_line(event(seq as u64, body));
        }
        read.end_log();
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let DaemonAnswer::Ended(ended) = settle(&waiting, &read, None).unwrap() else {
            panic!("ended");
        };
        assert_eq!(
            ended.failures[0].place,
            Some(PlaceAtEnd::OtherName {
                path: "x.txt".into(),
                raw: None,
            })
        );
        let written = serde_json::to_vec(&*ended).unwrap();
        assert_eq!(read_record(&written).unwrap(), *ended);
        let mut older: serde_json::Value = serde_json::from_slice(&written).unwrap();
        older["failures"][0]
            .as_object_mut()
            .unwrap()
            .remove("place");
        let older = read_record(&serde_json::to_vec(&older).unwrap()).unwrap();
        assert_eq!(older.failures[0].place, None, "a record from before");
    }

    /// cr-ecm41-2: the detached reader takes a session's log as whole only
    /// with every event its writer numbered, in order, and its own summary
    /// and end, nothing after the end. Two events out of its middle, a log
    /// was taken as whole, and its record named a file that had landed as
    /// the one that failed.
    #[test]
    fn a_detached_log_is_whole_only_in_sequence_with_its_summary_then_its_end() {
        use crate::job_log::{Event, EventBody, LogLine, Summary};
        let event = |seq, body| {
            LogLine::Event(Event {
                ts_ms: 5,
                seq,
                body,
            })
        };
        let start = || started(RUN);
        let failed = |path: &str| EventBody::FileFailed {
            path: path.into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        };
        let copied = |path: &str| EventBody::FileCopied {
            path: path.into(),
            bytes: None,
            raw: None,
        };
        let summary = || {
            EventBody::Summary(Summary {
                files_failed: 1,
                all_events_logged: true,
                ..Summary::default()
            })
        };
        let end = || EventBody::RunEnd {
            outcome: Outcome::Failed,
            detail: None,
        };
        let read = |events: Vec<(u64, EventBody)>| {
            let mut read = LogRead::default();
            read.begin_log(Some(asked()));
            for (seq, body) in events {
                read.read_line(event(seq, body));
            }
            read.end_log();
            read
        };
        let whole = read(vec![
            (0, start()),
            (1, failed("landed")),
            (2, copied("landed")),
            (3, failed("missing")),
            (4, summary()),
            (5, end()),
        ]);
        assert!(whole.complete());
        assert_eq!(whole.failures.len(), 1);
        assert_eq!(whole.failures[0].path, "missing");
        let gapped = read(vec![
            (0, start()),
            (1, failed("landed")),
            (4, summary()),
            (5, end()),
        ]);
        assert!(!gapped.complete(), "two events out of the middle");
        let summary_after_end = read(vec![
            (0, start()),
            (1, failed("missing")),
            (2, end()),
            (3, summary()),
        ]);
        assert!(!summary_after_end.complete(), "the summary after the end");
        let after_end = read(vec![
            (0, start()),
            (1, failed("missing")),
            (2, summary()),
            (3, end()),
            (4, copied("missing")),
        ]);
        assert!(!after_end.complete(), "an event after the end");
        // A second session's log with no summary or end of its own.
        let mut two = whole.clone();
        two.begin_log(Some(asked()));
        two.read_line(event(0, start()));
        two.read_line(event(1, copied("other")));
        two.end_log();
        assert!(
            !two.complete(),
            "a session's log without its own summary and end"
        );
        // cr-ecm42-2: a session whose summary holds no evidence that every
        // event reached it, then a whole one: the aggregate is not whole.
        let mut hidden = read(vec![
            (0, start()),
            (1, failed("missing")),
            (2, EventBody::Summary(Summary::default())),
            (3, end()),
        ]);
        hidden.begin_log(Some(asked()));
        for (seq, body) in [(0, start()), (1, summary()), (2, end())] {
            hidden.read_line(event(seq, body));
        }
        hidden.end_log();
        assert!(!hidden.complete(), "one session without the evidence");

        // cr-ecm43-4: asked while a session is still being read, before its
        // `end_log` — as an incremental reader asks.
        let mut reading = LogRead::default();
        reading.begin_log(Some(asked()));
        for (seq, body) in [
            (0, start()),
            (1, failed("missing")),
            (2, summary()),
            (3, end()),
        ] {
            reading.read_line(event(seq, body));
        }
        assert!(reading.complete(), "whole so far");
        reading.read_line(event(4, copied("missing")));
        assert!(
            !reading.complete(),
            "an event after the end, before the log is ended"
        );
        // A session begun while another is read ends that one.
        let mut unended = LogRead::default();
        unended.begin_log(Some(asked()));
        unended.read_line(event(0, start()));
        unended.read_line(event(1, failed("missing")));
        unended.begin_log(Some(asked()));
        for (seq, body) in [(0, start()), (1, summary()), (2, end())] {
            unended.read_line(event(seq, body));
        }
        unended.end_log();
        assert!(
            !unended.complete(),
            "a session never ended, then a whole one"
        );

        // log-line-outside-a-log: a line given after a whole log was ended,
        // with no log begun, is taken into nothing and leaves the read not
        // whole.
        let mut outside = read(vec![
            (0, start()),
            (1, failed("missing")),
            (2, summary()),
            (3, end()),
        ]);
        assert!(outside.complete());
        outside.read_line(event(4, failed("after the log")));
        assert!(!outside.complete(), "a line with no log begun");
        assert_eq!(outside.failures.len(), 1, "and nothing taken from it");

        // cr-ecm43-2: another run's whole log, given for this one's; and a
        // log read with no key to hold it to.
        let other = "fedcba9876543210fedcba9876543210";
        for (what, expected, opening) in [
            ("another run's log", Some(asked()), started(other)),
            ("a log asked for by no key", None, started(RUN)),
        ] {
            let mut read = LogRead::default();
            read.begin_log(expected);
            for (seq, body) in [
                (0, opening),
                (1, failed("theirs")),
                (2, summary()),
                (3, end()),
            ] {
                read.read_line(event(seq, body));
            }
            read.end_log();
            assert!(!read.complete(), "{what}");
            // log-not-its-own: and nothing is taken from it — it ends no
            // run, where the daemon knows the job no more.
            assert!(
                read.not_its_own
                    && read.failures.is_empty()
                    && read.summary.is_none()
                    && read.ended.is_none(),
                "{what}: nothing taken"
            );
            let mut waiting = RunRecord::starting(RUN, &spec());
            waiting.state = RunState::Waiting {
                daemon: "server:9031".into(),
                job_id: "t1-0".into(),
            };
            let settled = settle(
                &waiting,
                &read,
                Some(&crate::admin::jobs::WatchSnapshot::NotFound),
            );
            assert!(settled.is_err(), "{what}: it settles nothing: {settled:?}");
        }
    }

    /// cr-jlr1-1: a daemon's log whose `run-start` recovery rebuilt from the
    /// log's name settles no detached run. Nothing is taken from it: with the
    /// daemon no longer knowing the job there is nothing to settle by, and
    /// with the job finished its record decides, naming none of the log's
    /// files. Taken for the run's own, another run's log — its first line
    /// lost, put under this run's name — ended this run as that one ended.
    #[test]
    fn a_log_whose_start_was_rebuilt_settles_no_detached_run() {
        use crate::admin::jobs::WatchSnapshot;
        use crate::generated::TransferRecord;
        use crate::job_log::{EventBody, LogKey, LogLines, LogWriter, Role, Summary};
        use std::io::Read as _;
        let made = tempfile::tempdir().unwrap();
        let theirs = LogKey::new(
            "fedcba9876543210fedcba9876543210",
            "m1",
            Role::Destination,
            1,
        )
        .unwrap();
        let writer = LogWriter::start(made.path(), theirs, Default::default(), 50);
        writer.record(EventBody::FileCopied {
            path: "theirs.txt".into(),
            bytes: None,
            raw: None,
        });
        writer.record(EventBody::Summary(Summary {
            files_copied: 1,
            all_events_logged: true,
            ..Summary::default()
        }));
        let genuine = writer.finish(Outcome::Ok, None).path.expect("a log");
        let mut text = String::new();
        crate::job_log::decode(File::open(&genuine).unwrap())
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let kept = tempfile::tempdir().unwrap();
        fs::write(
            kept.path()
                .join(format!("{}.partial.jsonl", asked().file_stem())),
            text.lines()
                .skip(1)
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let recovery = crate::job_log::recover(kept.path());
        assert_eq!(recovery.finished.len(), 1, "{:?}", recovery.problems);

        let mut read = LogRead::default();
        read.begin_log(Some(asked()));
        for line in LogLines::new(
            crate::job_log::decode(File::open(&recovery.finished[0]).unwrap()).unwrap(),
        ) {
            read.read_line(line.unwrap());
        }
        read.end_log();
        assert!(!read.complete());
        assert!(
            read.not_its_own
                && read.ended.is_none()
                && read.summary.is_none()
                && read.failures.is_empty(),
            "nothing taken: {read:?}"
        );
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let settled = settle(&waiting, &read, Some(&WatchSnapshot::NotFound));
        assert!(settled.is_err(), "it settles nothing: {settled:?}");
        let done = TransferRecord {
            transfer_id: "t1-0".into(),
            ok: true,
            files: 3,
            files_failed: 1,
            ..TransferRecord::default()
        };
        match settle(&waiting, &read, Some(&WatchSnapshot::Finished(done))).unwrap() {
            DaemonAnswer::Ended(ended) => {
                assert_eq!(
                    (ended.outcome, ended.files_failed, ended.failures_truncated),
                    (Some(Outcome::Failed), 1, true),
                    "the job's record decides"
                );
                assert!(ended.failures.is_empty(), "{:?}", ended.failures);
            }
            DaemonAnswer::Going => panic!("the job finished"),
        }
    }

    /// TREE_FIDELITY D9 (slice 4, mend 1): a waiting run whose log is not
    /// whole is settled from its daemon's record of the job by the one rule:
    /// a job that ran to its end and left what its source did not carry did
    /// not succeed, as one whose file failed did not.
    #[test]
    fn a_waiting_run_whose_job_left_what_it_did_not_carry_did_not_succeed() {
        use crate::admin::jobs::WatchSnapshot;
        let read = LogRead::default();
        assert!(!read.complete());
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let job = |not_carried: Vec<crate::generated::NotCarriedCount>| {
            crate::generated::TransferRecord {
                transfer_id: "t1-0".into(),
                ok: true,
                files: 3,
                not_carried,
                ..crate::generated::TransferRecord::default()
            }
        };
        let fifo = crate::generated::NotCarriedCount {
            kind: crate::generated::NotCarriedKind::Fifo as i32,
            count: 2,
        };
        for (not_carried, outcome, detail) in [
            (vec![fifo], Outcome::Failed, Some("not carried: 2 (2 FIFO)")),
            (Vec::new(), Outcome::Ok, None),
        ] {
            match settle(
                &waiting,
                &read,
                Some(&WatchSnapshot::Finished(job(not_carried))),
            )
            .unwrap()
            {
                DaemonAnswer::Ended(ended) => {
                    assert_eq!(ended.outcome, Some(outcome), "{ended:?}");
                    assert_eq!(ended.detail.as_deref(), detail, "{ended:?}");
                }
                DaemonAnswer::Going => panic!("the job finished"),
            }
        }
    }

    /// cr-jlr1-2: from the end of the run's own log on — anything after its
    /// `run-end`, a second `run-start` — nothing read changes how the run
    /// ended, its counts or its failed files. The reviewer's: two genuine
    /// gzip logs joined in one file; the read was rightly not complete, and
    /// with the daemon no longer knowing the job, the first run was settled
    /// with the second's success and no failures.
    #[test]
    fn nothing_past_the_end_of_a_runs_own_log_settles_it() {
        use crate::admin::jobs::WatchSnapshot;
        use crate::job_log::{
            Event, EventBody, LogKey, LogLine, LogLines, LogWriter, Role, Summary,
        };
        let log = |key: LogKey, failed: Option<&str>, outcome| {
            let dir = tempfile::tempdir().unwrap();
            let writer = LogWriter::start(dir.path(), key, Default::default(), 50);
            if let Some(path) = failed {
                writer.record(EventBody::FileFailed {
                    path: path.into(),
                    reason: "denied".into(),
                    raw: None,
                    left_in_place: Some(false),
                    directory: false,
                });
            }
            writer.record(EventBody::Summary(Summary {
                files_copied: 4,
                files_failed: u64::from(failed.is_some()),
                all_events_logged: true,
                ..Summary::default()
            }));
            fs::read(writer.finish(outcome, None).path.expect("a log")).unwrap()
        };
        let lines = |bytes: Vec<u8>| -> Vec<LogLine> {
            LogLines::new(crate::job_log::decode(std::io::Cursor::new(bytes)).unwrap())
                .map(Result::unwrap)
                .collect()
        };
        let ours = log(asked(), Some("missing"), Outcome::Failed);
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let other = LogKey::new(
            "fedcba9876543210fedcba9876543210",
            "m1",
            Role::Destination,
            1,
        )
        .unwrap();
        // What follows the run's own end: another run's whole log, a second
        // log under its own key, and events numbered on after its end.
        let mut numbered_on = lines(ours.clone());
        let last = match numbered_on.last() {
            Some(LogLine::Event(event)) => event.clone(),
            other => panic!("{other:?}"),
        };
        for (n, body) in [
            EventBody::FileCopied {
                path: "missing".into(),
                bytes: None,
                raw: None,
            },
            EventBody::Summary(Summary {
                files_copied: 9,
                all_events_logged: true,
                ..Summary::default()
            }),
            EventBody::RunEnd {
                outcome: Outcome::Ok,
                detail: None,
            },
        ]
        .into_iter()
        .enumerate()
        {
            numbered_on.push(LogLine::Event(Event {
                ts_ms: last.ts_ms,
                seq: last.seq + 1 + n as u64,
                body,
            }));
        }
        let joined = |theirs: Vec<u8>| {
            let mut bytes = ours.clone();
            bytes.extend(theirs);
            lines(bytes)
        };
        for (what, read_in) in [
            (
                "another run's log joined on",
                joined(log(other, None, Outcome::Ok)),
            ),
            (
                "a second log of its own key joined on",
                joined(log(asked(), None, Outcome::Ok)),
            ),
            ("events numbered on after its end", numbered_on),
        ] {
            let mut read = LogRead::default();
            read.begin_log(Some(asked()));
            for line in read_in {
                read.read_line(line);
            }
            read.end_log();
            assert!(!read.complete(), "{what}");
            match settle(&waiting, &read, Some(&WatchSnapshot::NotFound)).unwrap() {
                DaemonAnswer::Ended(ended) => {
                    assert_eq!(
                        (ended.outcome, ended.files_copied, ended.files_failed),
                        (Some(Outcome::Failed), 4, 1),
                        "{what}: as its own log ended"
                    );
                    let failed: Vec<&str> =
                        ended.failures.iter().map(|f| f.path.as_str()).collect();
                    assert_eq!(failed, ["missing"], "{what}");
                }
                DaemonAnswer::Going => panic!("{what}: the daemon knows no such job"),
            }
        }
    }

    /// cr-ecm41-1: a daemon's log whose summary holds no evidence that every
    /// event reached it — an older blit's, or one whose relay was cut — is
    /// not complete, and settles no detached run.
    #[test]
    fn a_log_without_evidence_that_it_has_every_event_is_not_complete() {
        use crate::job_log::Summary;
        let whole = LogRead {
            logs: 1,
            ended: Some((7, Outcome::Failed, None)),
            summary: Some(Summary {
                all_events_logged: true,
                ..Summary::default()
            }),
            ..LogRead::default()
        };
        assert!(whole.complete());
        let unmarked = LogRead {
            summary: Some(Summary::default()),
            ..whole.clone()
        };
        assert!(!unmarked.complete());
    }

    /// Review cr-jl3a-1: a detached run is settled from its daemon's log
    /// only when that log is whole; otherwise the daemon's job state
    /// decides, and the log's failures are kept but marked truncated.
    #[test]
    fn a_detached_run_trusts_only_a_complete_log() {
        use crate::admin::jobs::WatchSnapshot;
        use crate::generated::{ActiveTransfer, TransferRecord};
        use crate::job_log::Summary;
        let mut waiting = RunRecord::starting(RUN, &spec());
        waiting.state = RunState::Waiting {
            daemon: "server:9031".into(),
            job_id: "t1-0".into(),
        };
        let failure = Failure {
            path: "a.txt".into(),
            reason: "denied".into(),
            raw: None,
            place: None,
            directory: false,
        };
        let whole = LogRead {
            logs: 1,
            ended: Some((7, Outcome::Failed, Some("1 file(s) failed".into()))),
            summary: Some(Summary {
                files_copied: 2,
                files_failed: 1,
                all_events_logged: true,
                ..Summary::default()
            }),
            failures: vec![failure.clone()],
            ..LogRead::default()
        };
        let ended = |answer: eyre::Result<DaemonAnswer>| match answer.unwrap() {
            DaemonAnswer::Ended(record) => *record,
            DaemonAnswer::Going => panic!("expected an end"),
        };
        let done = TransferRecord {
            transfer_id: "t1-0".into(),
            ok: true,
            files: 5,
            files_failed: 1,
            ..TransferRecord::default()
        };

        // Whole, but naming fewer failures than its summary counts: the
        // list is marked incomplete (review cr-jl4fix1-1).
        let short = LogRead {
            summary: Some(Summary {
                files_copied: 2,
                files_failed: 3,
                all_events_logged: true,
                ..Summary::default()
            }),
            ..whole.clone()
        };
        assert!(ended(settle(&waiting, &short, None)).failures_truncated);

        // Whole: the log decides, its failures exact.
        let from_log = ended(settle(&waiting, &whole, None));
        assert_eq!(
            (
                from_log.state.clone(),
                from_log.outcome,
                from_log.files_copied
            ),
            (RunState::Finished, Some(Outcome::Failed), 2)
        );
        assert_eq!(
            (from_log.failures.clone(), from_log.failures_truncated),
            (vec![failure.clone()], false)
        );
        assert!(
            from_log.left_in_place_exact,
            "settled lists keep identities"
        );

        // Unfinished, or missing its summary, or with a gap: the daemon's
        // job state decides.
        for partial in [
            LogRead {
                unfinished: true,
                ..whole.clone()
            },
            LogRead {
                summary: None,
                ..whole.clone()
            },
            LogRead {
                incomplete: true,
                ..whole.clone()
            },
        ] {
            assert!(!partial.complete());
            assert_eq!(
                settle(
                    &waiting,
                    &partial,
                    Some(&WatchSnapshot::Active(ActiveTransfer::default()))
                )
                .unwrap(),
                DaemonAnswer::Going
            );
            let from_job = ended(settle(
                &waiting,
                &partial,
                Some(&WatchSnapshot::Finished(done.clone())),
            ));
            assert_eq!(
                (
                    from_job.outcome,
                    from_job.files_copied,
                    from_job.files_failed
                ),
                (Some(Outcome::Failed), 5, 1)
            );
            assert_eq!(
                (from_job.failures, from_job.failures_truncated),
                (vec![failure.clone()], true)
            );
        }

        // Unknown to the daemon: a finished log with its end is the best
        // account (truncated); an unfinished one, or none, is an error.
        let recovered = LogRead {
            summary: None,
            ended: Some((9, Outcome::Interrupted, None)),
            ..whole.clone()
        };
        let best = ended(settle(&waiting, &recovered, Some(&WatchSnapshot::NotFound)));
        assert_eq!(
            (best.state, best.failures_truncated),
            (RunState::Interrupted, true)
        );
        for lost in [
            LogRead {
                unfinished: true,
                ..whole.clone()
            },
            LogRead::default(),
        ] {
            assert!(settle(&waiting, &lost, Some(&WatchSnapshot::NotFound)).is_err());
        }
    }

    /// Review cr-jl3a-1: reading a log notes what makes it less than whole.
    #[test]
    fn reading_a_log_notes_what_it_lost() {
        use crate::job_log::{Event, EventBody, LogLine, Summary};
        let event = |seq, body| {
            LogLine::Event(Event {
                ts_ms: 5,
                seq,
                body,
            })
        };
        let failed = || EventBody::FileFailed {
            path: "a.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        };
        let mut read = LogRead::default();
        read.begin_log(Some(asked()));
        read.read_line(event(0, started(RUN)));
        read.read_line(event(1, failed()));
        read.read_line(event(2, failed()));
        // cr-jlr1-2: what each case below reads comes before the log's end —
        // after it, nothing is the log's own.
        let ended = |mut read: LogRead, seq: u64| {
            read.read_line(event(
                seq,
                EventBody::Summary(Summary {
                    all_events_logged: true,
                    ..Summary::default()
                }),
            ));
            read.read_line(event(
                seq + 1,
                EventBody::RunEnd {
                    outcome: Outcome::Ok,
                    detail: None,
                },
            ));
            read
        };
        assert_eq!(read.failures.len(), 1, "each failure once");
        assert!(ended(read.clone(), 3).complete());
        // Review cr-jl4-1, D-2026-11-24-1: the event says when the write
        // left its own incomplete copy — by its field, not its words.
        assert!(read.left_in_place.is_empty());
        let mut words = read.clone();
        words.read_line(event(
            5,
            EventBody::FileFailed {
                path: format!(
                    "{}.txt",
                    crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
                ),
                reason: format!(
                    "source: cannot open: {}",
                    crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
                ),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
        ));
        assert!(words.left_in_place.is_empty(), "words say nothing");
        // cr-ecm34-6: an event that does not say — a log from before the
        // field — leaves the list not whole, and the record built from the
        // log says so; one that says `false` does not.
        let mut said = read.clone();
        said.read_line(event(
            5,
            EventBody::FileFailed {
                path: "c.txt".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
        ));
        assert!(said.left_unknown.is_empty());
        let record = RunRecord::starting(RUN, &spec());
        assert!(!said.ended_record(&record, false).left_in_place_truncated);
        let mut unsaid = read.clone();
        unsaid.read_line(event(
            5,
            EventBody::FileFailed {
                path: "c.txt".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: None,
                directory: false,
            },
        ));
        assert_eq!(unsaid.left_unknown, [("c.txt".to_string(), None)]);
        assert!(unsaid.ended_record(&record, false).left_in_place_truncated);
        // cr-ecm36-7: a record rebuilt from the log's file events names files
        // only — even one from before the marker, whose own list may have held
        // the synthetic count.
        let mut older = RunRecord::starting(RUN, &spec());
        older.failures_are_files = false;
        assert!(said.ended_record(&older, false).failures_are_files);
        // cr-ecm35-5: the unknown is that file's: a later copy of it settles
        // it, and the list is whole again. It kept the whole list incomplete
        // after the file had landed.
        let mut landed = unsaid.clone();
        landed.read_line(event(
            6,
            EventBody::FileCopied {
                path: "c.txt".into(),
                bytes: None,
                raw: None,
            },
        ));
        assert!(landed.left_unknown.is_empty());
        assert!(!landed.ended_record(&record, false).left_in_place_truncated);
        // cr-ecm36-6: a later failure of it saying it left nothing — a source
        // that could not be opened — settles nothing at the destination: the
        // unknown stands. A removal of it does settle it.
        let mut retried = unsaid.clone();
        retried.read_line(event(
            6,
            EventBody::FileFailed {
                path: "c.txt".into(),
                reason: "source: cannot open".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
        ));
        assert_eq!(retried.left_unknown, [("c.txt".to_string(), None)]);
        assert!(retried.ended_record(&record, false).left_in_place_truncated);
        retried.read_line(event(
            7,
            EventBody::FileDeleted {
                path: "c.txt".into(),
                raw: None,
            },
        ));
        assert!(retried.left_unknown.is_empty());
        let mut own = read.clone();
        own.read_line(event(
            5,
            EventBody::FileFailed {
                path: "b.txt".into(),
                reason: format!(
                    "write failed: {}: it could not be removed",
                    crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
                ),
                raw: None,
                left_in_place: Some(true),
                directory: false,
            },
        ));
        assert_eq!(own.left_in_place, [("b.txt".to_string(), None)]);
        // Review cr-jl4fix1-1: a later copy of the same identity lands it —
        // failed no more, and no longer left in place.
        own.read_line(event(
            6,
            EventBody::FileCopied {
                path: "b.txt".into(),
                bytes: None,
                raw: None,
            },
        ));
        assert!(own.failures.iter().all(|failed| failed.path != "b.txt"));
        assert!(own.left_in_place.is_empty());
        // ...but a copy of another identity of that text does not.
        let mut other = read.clone();
        other.read_line(event(
            7,
            EventBody::FileCopied {
                path: "a.txt".into(),
                bytes: None,
                raw: Some("a\\xff.txt".into()),
            },
        ));
        assert_eq!(other.failures.len(), 1);
        // Review cr-jl4fix2-1: the status is the entry's, by its bytes — a
        // copy of another entry of the same text does not clear it, and the
        // record keeps the two kinds apart.
        let mut raw_left = read.clone();
        raw_left.read_line(event(
            8,
            EventBody::FileFailed {
                path: "dup\u{FFFD}".into(),
                reason: format!(
                    "write failed: {}",
                    crate::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
                ),
                raw: Some("dup\\xff".into()),
                left_in_place: Some(true),
                directory: false,
            },
        ));
        raw_left.read_line(event(
            9,
            EventBody::FileCopied {
                path: "dup\u{FFFD}".into(),
                bytes: None,
                raw: Some("dup\\xfe".into()),
            },
        ));
        assert_eq!(
            raw_left.left_in_place,
            [("dup\u{FFFD}".to_string(), Some("dup\\xff".to_string()))]
        );
        assert_eq!(
            raw_left.left_in_place_lists(),
            (Vec::new(), vec!["dup\\xff".to_string()])
        );
        // Review cr-jl4fix5-1: a send of the same identity clears no
        // leftover — only a copy lands a file.
        raw_left.read_line(event(
            10,
            EventBody::FileSent {
                path: "dup\u{FFFD}".into(),
                raw: Some("dup\\xff".into()),
            },
        ));
        assert_eq!(raw_left.left_in_place.len(), 1);
        let mut gap = read.clone();
        gap.read_line(event(
            3,
            EventBody::LogIncomplete {
                reason: "disk full".into(),
            },
        ));
        assert!(!ended(gap, 4).complete());
        let mut torn = read.clone();
        torn.read_line(LogLine::Unreadable {
            line: 6,
            torn: true,
        });
        assert!(!ended(torn, 3).complete());
    }

    #[test]
    fn saved_jobs_keep_a_spec_by_name_until_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedJobs::new(dir.path().join("saved"));
        let job = spec();
        assert!(
            !saved
                .save("nightly", &job, NoteChange::Keep)
                .unwrap()
                .replaced
        );
        assert!(
            saved
                .save("nightly", &job, NoteChange::Keep)
                .unwrap()
                .replaced,
            "replaced"
        );
        let file = saved.load("nightly").unwrap();
        assert_eq!((file.name.as_deref(), &file.spec), (Some("nightly"), &job));
        let listed: Vec<String> = saved.list().unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(listed, ["nightly"]);
        saved.delete("nightly").unwrap();
        let error = saved.load("nightly").unwrap_err();
        assert!(
            error.to_string().contains("no saved job named nightly"),
            "{error}"
        );
        assert!(saved.delete("nightly").is_err());
        // Each refusal names its own reason (review cr-jl3bfix1-1).
        let long = "x".repeat(65);
        for (bad, reason) in [
            ("", "1 to 64 characters"),
            (long.as_str(), "1 to 64 characters"),
            (".hidden", "may not start with `.`"),
            ("a/b", "letters, digits"),
            ("a b", "letters, digits"),
            ("0123456789abcdef0123456789abcdef", "kept for run IDs"),
        ] {
            let error = saved
                .save(bad, &job, NoteChange::Keep)
                .unwrap_err()
                .to_string();
            assert!(error.contains(reason), "{bad:?}: {error}");
        }
        // Upper-case hex, or another length, is a name like any other.
        assert!(valid_job_name("0123456789ABCDEF0123456789ABCDEF"));
        assert!(valid_job_name("0123456789abcdef"));
    }

    /// LIST_JOBS rule 9: a name made for a job is the verb and the local
    /// time, and is RESERVED as the job is saved: three saves at one moment,
    /// from three threads, get three names — the time, then `_2`, `_3` —
    /// and none replaces another.
    #[test]
    fn a_generated_name_is_the_verb_and_the_time_and_three_at_one_moment_get_three() {
        use chrono::TimeZone as _;
        let at = chrono::Local
            .with_ymd_and_hms(2026, 11, 27, 15, 22, 8)
            .single()
            .expect("a local time");
        let stem = generated_name("copy", at);
        assert_eq!(stem, "copy_2026-11-27_15-22-08");
        assert!(valid_job_name(&stem));
        let dir = tempfile::tempdir().unwrap();
        let saved = std::sync::Arc::new(SavedJobs::new(dir.path().join("saved")));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = (0..3)
            .map(|n| {
                let (saved, barrier, stem) = (saved.clone(), barrier.clone(), stem.clone());
                std::thread::spawn(move || {
                    let mut job = spec();
                    job.cwd = format!("/run/{n}");
                    barrier.wait();
                    let (name, done) = saved.save_new(&stem, &job, NoteChange::Keep).unwrap();
                    assert!(!done.replaced);
                    (name, n)
                })
            })
            .collect();
        let mut names: Vec<(String, i32)> =
            threads.into_iter().map(|t| t.join().unwrap()).collect();
        names.sort();
        assert_eq!(
            names
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            [
                "copy_2026-11-27_15-22-08",
                "copy_2026-11-27_15-22-08_2",
                "copy_2026-11-27_15-22-08_3"
            ]
        );
        // Each name holds its own job.
        for (name, n) in &names {
            assert_eq!(saved.load(name).unwrap().spec.cwd, format!("/run/{n}"));
        }
    }

    /// LIST_JOBS "The saved selection": a job's selection is written and
    /// read back exactly, and one whose names are not plain names is refused
    /// as the job is read — from a job file and from a run's spec alike.
    #[test]
    fn a_jobs_selection_is_kept_exactly_and_checked_as_it_is_read() {
        use crate::list_jobs::selection::{SavedEntry, SavedName, SavedWas};
        let mut job = spec();
        job.files_from = None;
        job.selection = Some(crate::list_jobs::Selection {
            format: crate::list_jobs::selection::SELECTION_FORMAT.into(),
            version: crate::list_jobs::selection::SELECTION_VERSION,
            list: "list.txt".into(),
            lines: 2,
            skipped: 1,
            entries: vec![SavedEntry {
                number: 1,
                line: 1,
                was: SavedWas::Folder,
                names: vec![SavedName::Text("photos".into())],
            }],
        });
        let file = JobFile::new(Some("photos".into()), job.clone(), None);
        let bytes = serde_json::to_vec(&file).unwrap();
        assert_eq!(read_job_file(&bytes).unwrap().spec, job);
        assert_eq!(read_spec(&serde_json::to_vec(&job).unwrap()).unwrap(), job);
        let mut bad = job.clone();
        bad.selection.as_mut().unwrap().entries[0].names = vec![SavedName::Text("..".into())];
        let refused = read_job_file(
            &serde_json::to_vec(&JobFile::new(Some("x".into()), bad.clone(), None)).unwrap(),
        )
        .unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(refused.to_string().contains("no plain name"), "{refused}");
        assert!(read_spec(&serde_json::to_vec(&bad).unwrap()).is_err());
        // A job of an earlier blit, which kept a list's lines, is known.
        assert!(spec().holds_an_earlier_list());
        assert!(!job.holds_an_earlier_list());
    }

    /// LIST_JOBS rule 12: a note given with a save is kept; a save without
    /// one keeps the note of the job it replaces; an empty one removes it;
    /// `set_note` sets, replaces and removes it and leaves the rest of the
    /// job as it was — and each says what became of it.
    #[test]
    fn a_saved_jobs_note_is_set_kept_replaced_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedJobs::new(dir.path().join("saved"));
        let job = spec();
        let set = |text: &str| NoteChange::Set(text.to_string());

        let first = saved
            .save("nightly", &job, set("Photos to the NAS"))
            .unwrap();
        assert_eq!(
            (first.replaced, &first.note, &first.unread),
            (false, &NoteChanged::Set("Photos to the NAS".into()), &None)
        );
        assert_eq!(
            saved.load("nightly").unwrap().note.as_deref(),
            Some("Photos to the NAS")
        );
        // Saved again with no note given: the note stays.
        let mut other = spec();
        other.verb = "mirror".into();
        let again = saved.save("nightly", &other, NoteChange::Keep).unwrap();
        assert_eq!(
            (again.replaced, &again.note),
            (true, &NoteChanged::Kept("Photos to the NAS".into()))
        );
        let file = saved.load("nightly").unwrap();
        assert_eq!(
            (file.note.as_deref(), file.spec.verb.as_str()),
            (Some("Photos to the NAS"), "mirror")
        );
        // Given anew, it is replaced; given empty, removed.
        assert_eq!(
            saved
                .save("nightly", &other, set("Every night"))
                .unwrap()
                .note,
            NoteChanged::Replaced {
                before: "Photos to the NAS".into(),
                now: "Every night".into()
            }
        );
        assert_eq!(
            saved.save("nightly", &other, set("")).unwrap().note,
            NoteChanged::Removed("Every night".into())
        );
        assert_eq!(saved.load("nightly").unwrap().note, None);

        // `set_note`: the job's spec is left exactly as it was.
        assert_eq!(
            saved.set_note("nightly", "line one\nline two").unwrap(),
            NoteChanged::Set("line one\nline two".into())
        );
        let noted = saved.load("nightly").unwrap();
        assert_eq!(
            (noted.note.as_deref(), &noted.spec, noted.name.as_deref()),
            (Some("line one\nline two"), &other, Some("nightly"))
        );
        assert_eq!(
            saved.set_note("nightly", "line one\nline two").unwrap(),
            NoteChanged::Kept("line one\nline two".into())
        );
        assert_eq!(
            saved.set_note("nightly", "").unwrap(),
            NoteChanged::Removed("line one\nline two".into())
        );
        assert_eq!(saved.set_note("nightly", "").unwrap(), NoteChanged::None);

        // A job that is not there, and a name that is no job's, are refused
        // in the words `load` and `delete` use.
        let missing = saved.set_note("weekly", "x").unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert_eq!(missing.to_string(), "no saved job named weekly");
        let empty = SavedJobs::new(dir.path().join("none-saved"));
        assert_eq!(
            empty.set_note("weekly", "x").unwrap_err().to_string(),
            "no saved job named weekly"
        );
        assert!(saved
            .set_note("a b", "x")
            .unwrap_err()
            .to_string()
            .contains("cannot name a saved job"));
        // The folder's lock is no saved job.
        assert_eq!(
            saved
                .list()
                .unwrap()
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["nightly"]
        );
    }

    /// LIST_JOBS rule 12: a note is set by reading the job and writing it
    /// back, so every write of a saved job — a save, a note, a delete —
    /// waits for the folder's lock: one set while the job is saved anew
    /// cannot write the job it read back over the new one. Held here, each
    /// waits until it is let go.
    #[test]
    fn every_write_of_a_saved_job_waits_for_the_folders_lock() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedJobs::new(dir.path().join("saved"));
        saved.save("nightly", &spec(), NoteChange::Keep).unwrap();
        type Write = fn(&SavedJobs);
        let writes: [(&str, Write); 3] = [
            ("save", |saved| {
                saved
                    .save("nightly", &spec(), NoteChange::Set("saved".into()))
                    .map(drop)
                    .unwrap()
            }),
            ("set_note", |saved| {
                saved.set_note("nightly", "noted").map(drop).unwrap()
            }),
            ("delete", |saved| saved.delete("nightly").unwrap()),
        ];
        for (what, write) in writes {
            let held = open_lock(&saved.dir().join(SAVED_LOCK)).unwrap();
            held.lock().unwrap();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let writer = {
                let saved = saved.clone();
                std::thread::spawn(move || {
                    write(&saved);
                    done_tx.send(()).unwrap();
                })
            };
            assert!(
                done_rx
                    .recv_timeout(std::time::Duration::from_millis(300))
                    .is_err(),
                "{what} wrote while the lock was held"
            );
            drop(held);
            done_rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .unwrap_or_else(|_| panic!("{what} never wrote"));
            writer.join().unwrap();
        }
        assert!(saved.load("nightly").is_err(), "the delete ran last");
    }

    /// LIST_JOBS rule 12: the longest note is taken, one character more is
    /// refused with its length and what to do — by `save` and `set_note`
    /// alike, the job left as it was. A file holding a longer one still
    /// reads: a note decides nothing.
    #[test]
    fn a_note_past_the_longest_is_refused_and_still_read_from_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let saved = SavedJobs::new(dir.path().join("saved"));
        let job = spec();
        // Counted in characters, not bytes.
        let longest = "é".repeat(NOTE_MAX_CHARS);
        let longer = format!("{longest}x");
        assert_eq!(note_problem(&longest), None);
        let said = note_problem(&longer).expect("refused");
        assert!(
            said.contains(&format!("at most {NOTE_MAX_CHARS} characters"))
                && said.contains(&format!("has {}", NOTE_MAX_CHARS + 1))
                && said.contains("shorten it"),
            "{said}"
        );
        let refused = saved
            .save("nightly", &job, NoteChange::Set(longer.clone()))
            .unwrap_err();
        assert_eq!(refused.to_string(), said);
        assert!(saved.load("nightly").is_err(), "nothing was saved");
        saved
            .save("nightly", &job, NoteChange::Set(longest.clone()))
            .unwrap();
        assert_eq!(
            saved.set_note("nightly", &longer).unwrap_err().to_string(),
            said
        );
        assert_eq!(saved.load("nightly").unwrap().note, Some(longest));

        let mut file = JobFile::new(Some("nightly".into()), job, None);
        file.note = Some(longer.clone());
        let read = read_job_file(&serde_json::to_vec(&file).unwrap()).unwrap();
        assert_eq!(read.note, Some(longer));
    }

    /// LIST_JOBS rule 12: a job without a note is written as a blit from
    /// before notes wrote it — no `note` field at all — so that blit reads
    /// it still; and a job such a blit wrote reads here, as having none. An
    /// empty note written by hand is none.
    #[test]
    fn a_job_without_a_note_is_written_and_read_as_before_notes() {
        // One job, made once: a second `spec()` is stamped with its own
        // millisecond, and the two were compared (notes-guard-two-clocks).
        let job = spec();
        let job_as_written = serde_json::to_value(&job).unwrap();
        let file = JobFile::new(Some("nightly".into()), job, None);
        let written = serde_json::to_value(&file).unwrap();
        let mut keys: Vec<&str> = written
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["format", "name", "spec", "version"], "{written}");

        // The fields a blit from before notes wrote, and nothing else.
        let before_notes = serde_json::json!({
            "format": FILE_FORMAT,
            "version": 1,
            "name": "nightly",
            "spec": job_as_written,
        });
        let read = read_job_file(&serde_json::to_vec(&before_notes).unwrap()).unwrap();
        assert_eq!(read, file);

        let mut empty = before_notes.clone();
        empty["note"] = "".into();
        assert_eq!(
            read_job_file(&serde_json::to_vec(&empty).unwrap())
                .unwrap()
                .note,
            None
        );
        let mut noted = before_notes;
        noted["note"] = "Photos to the NAS".into();
        assert_eq!(
            read_job_file(&serde_json::to_vec(&noted).unwrap())
                .unwrap()
                .note
                .as_deref(),
            Some("Photos to the NAS")
        );
    }

    #[test]
    fn a_job_file_refuses_documents_inside_it_it_cannot_read() {
        let file = JobFile::new(None, spec(), None);
        let bytes = serde_json::to_vec(&file).unwrap();
        assert_eq!(read_job_file(&bytes).unwrap(), file);
        let mut value = serde_json::to_value(&file).unwrap();
        value["spec"]["version"] = 2.into();
        let error = read_job_file(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(error.to_string().contains("version 2"), "{error}");
        let mut value = serde_json::to_value(&file).unwrap();
        value["format"] = "blit-job-spec".into();
        assert!(read_job_file(&serde_json::to_vec(&value).unwrap()).is_err());
    }

    /// Review cr-jl4fix4-2: which records keep leftover identities — by the
    /// marker, by the raw list's presence before the marker existed, and
    /// text-only when it has neither.
    #[test]
    fn a_records_leftover_lists_are_exact_by_marker_or_by_the_raw_list() {
        let mut value = serde_json::to_value(RunRecord::starting(RUN, &spec())).unwrap();
        let keys = value.as_object_mut().unwrap();
        keys.remove("left_in_place_exact");
        keys.remove("left_in_place_raw");
        let text_only = serde_json::to_vec(&value).unwrap();
        assert!(!read_record(&text_only).unwrap().left_in_place_exact);
        value["left_in_place_raw"] = serde_json::json!([]);
        let raw_list_era = serde_json::to_vec(&value).unwrap();
        assert!(read_record(&raw_list_era).unwrap().left_in_place_exact);
        value["left_in_place_exact"] = false.into();
        let marked_not = serde_json::to_vec(&value).unwrap();
        assert!(!read_record(&marked_not).unwrap().left_in_place_exact);
        value["left_in_place_exact"] = true.into();
        let marked = serde_json::to_vec(&value).unwrap();
        assert!(read_record(&marked).unwrap().left_in_place_exact);
    }

    #[test]
    fn local_paths_are_made_absolute_with_their_trailing_separator() {
        let cwd = Path::new(if cfg!(windows) { r"C:\work" } else { "/work" });
        let sep = std::path::MAIN_SEPARATOR;
        // The separator stays as typed: either kind marks "contents of" on
        // every platform (transfers::resolution), so the spec re-runs the
        // same way.
        assert_eq!(
            absolute_local(cwd, "src/").unwrap(),
            format!("{}{sep}src/", cwd.display())
        );
        #[cfg(windows)]
        assert_eq!(absolute_local(cwd, r"src\").unwrap(), r"C:\work\src\");
        assert_eq!(
            absolute_local(cwd, "src").unwrap(),
            format!("{}{sep}src", cwd.display())
        );
        let absolute = if cfg!(windows) { r"D:\data\" } else { "/data/" };
        assert_eq!(absolute_local(cwd, absolute).unwrap(), absolute);
    }

    /// EXCLUDE_CASE_MATCHING: options written before the case mode existed
    /// read as "no mode typed", and a typed mode reads back as written.
    /// cr-ecm1-4: each pair of options no transfer takes together is named,
    /// in the words typed; either option alone, and options of two
    /// different pairs, are no conflict.
    #[test]
    fn a_spec_names_two_options_no_transfer_takes_together() {
        let with = |set: &[&str]| -> SpecOptions {
            let fields: serde_json::Map<String, serde_json::Value> = set
                .iter()
                .map(|name| (name.to_string(), serde_json::Value::Bool(true)))
                .collect();
            serde_json::from_value(serde_json::Value::Object(fields)).unwrap()
        };
        let typed = |field: &str| format!("--{}", field.replace('_', "-"));
        let pairs = [
            ("match_case", "ignore_case"),
            ("checksum", "size_only"),
            ("checksum", "ignore_times"),
            ("size_only", "ignore_times"),
            ("ignore_existing", "force"),
        ];
        assert_eq!(SpecOptions::default().conflict(), None);
        for (one, other) in pairs {
            let (first, second) = with(&[one, other])
                .conflict()
                .unwrap_or_else(|| panic!("{one} with {other} is a conflict"));
            assert_eq!(
                (first.to_string(), second.to_string()),
                (typed(one), typed(other))
            );
            for alone in [one, other] {
                assert_eq!(with(&[alone]).conflict(), None, "{alone} alone");
            }
        }
        assert_eq!(
            with(&["ignore_case", "checksum", "force"]).conflict(),
            None,
            "one option of each of three pairs"
        );
    }

    #[test]
    fn options_without_a_case_mode_read_as_none_typed() {
        let old: SpecOptions = serde_json::from_str(r#"{"exclude":["*cache"]}"#).unwrap();
        assert!(!old.match_case && !old.ignore_case);
        for (match_case, ignore_case) in [(true, false), (false, true)] {
            let written = serde_json::to_string(&SpecOptions {
                match_case,
                ignore_case,
                ..Default::default()
            })
            .unwrap();
            let read: SpecOptions = serde_json::from_str(&written).unwrap();
            assert_eq!(
                (read.match_case, read.ignore_case),
                (match_case, ignore_case)
            );
        }
    }
}
