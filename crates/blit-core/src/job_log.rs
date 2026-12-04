//! Job logs — one participant's forensic record of one run (JOB_LOGS jl-1a).
//!
//! `docs/plan/JOB_LOGS.md` ("Log keys and event schema"; "Crash safety,
//! pruning and backpressure") is the contract this module implements:
//!
//! - **Schema.** One JSON [`Event`] per line, each with a wall-clock
//!   timestamp, a sequence number and a `kind`. The first event is
//!   `run-start`, carrying [`FORMAT`] and [`VERSION`]. Readers skip fields
//!   they do not know and read a kind they do not know as
//!   [`EventBody::Unknown`], so adding a field or a kind is not a break; a
//!   change an older reader would misread bumps [`VERSION`].
//! - **Key.** A log is keyed by run ID + participant + role + attempt
//!   ([`LogKey`]), so one daemon that plays two roles in one run writes two
//!   logs, never one interleaved file.
//! - **Writing.** [`LogWriter::start`] appends whole lines to
//!   `<key>.partial.jsonl` from a thread of its own, fed through a bounded
//!   queue: when the thread falls behind, the producer waits rather than
//!   drop an event, because a log with holes misleads. The partial is synced
//!   at every phase change and every few seconds. [`LogWriter::finish`]
//!   writes `run-end`, compresses the partial to `<key>.jsonl.gz` through a
//!   temp file and one rename, removes the partial, then prunes the folder.
//!   [`LogWriter::start_deferred`] starts a log whose place is learned on
//!   the writer's thread (JOB_LOGS jl-5): what is recorded meanwhile waits
//!   in the same bounded queue, so finding the place costs the run nothing.
//! - **Ownership.** A writer holds an exclusive lock on a sidecar
//!   `<key>.lock` for its whole life. The lock is on a separate file because
//!   a Windows lock on the partial itself would stop a reader from serving
//!   the active log.
//! - **Crash.** [`recover`] (run at startup) finishes every partial whose
//!   lock it can take — its writer is gone — with a `run-end` marked
//!   interrupted. [`open_log`] tolerates the torn last line a crash leaves.
//! - **Retention.** [`prune`] keeps the newest `keep` finished logs, under a
//!   folder lock; it never touches a partial or any file that is not a log.
//! - **Logging never fails a transfer** (R17). Nothing here returns an error
//!   to the transfer: if the log cannot be written, logging stops, a
//!   `log-incomplete` event is attempted, later events are dropped (so a
//!   producer never waits on a dead log), and the [`LogReport`] says the log
//!   is incomplete and why.

use flate2::{bufread::MultiGzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The `format` every log's `run-start` event carries.
pub const FORMAT: &str = "blit-job-log";
/// The schema version this build writes.
pub const VERSION: u32 = 1;
/// How many finished logs a machine keeps when its settings do not say (R7).
pub const DEFAULT_KEEP: usize = 50;

const PARTIAL_SUFFIX: &str = ".partial.jsonl";
const FINISHED_SUFFIX: &str = ".jsonl.gz";
const TEMP_SUFFIX: &str = ".jsonl.gz.tmp";
const LOCK_SUFFIX: &str = ".lock";
/// The folder-wide lock [`prune`] holds. Not a log name: a key has four parts.
const PRUNE_LOCK: &str = "prune.lock";

/// How many events may wait for the writer before a producer waits too.
const QUEUE_DEPTH: usize = 4096;
/// The longest a written event stays unsynced.
const SYNC_INTERVAL: Duration = Duration::from_secs(2);
/// How long the writer sleeps when nothing is waiting to be synced.
const IDLE_WAIT: Duration = Duration::from_secs(3600);
const LONGEST_ID: usize = 64;

/// `run-end`'s detail when every handle to a log went away without `finish`.
const UNCLOSED_NOTE: &str = "the run ended without closing its log";
/// `run-end`'s detail when [`recover`] finishes a log its process left behind.
const RECOVERED_NOTE: &str =
    "the process ended before the log was finished; recovered at the next start";
/// Added to [`RECOVERED_NOTE`] when the log's start was lost too, so the
/// header recovery gives it names only what its file name says.
const LOST_START_NOTE: &str =
    "; its first line was lost, so its run-start was rebuilt from the log's name";

/// The part a participant played in a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// The machine where the command was typed.
    Initiator,
    /// A daemon serving the files being sent.
    Source,
    /// A daemon receiving them.
    Destination,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Initiator => "initiator",
            Role::Source => "source",
            Role::Destination => "destination",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Role::Initiator, Role::Source, Role::Destination]
            .into_iter()
            .find(|role| role.as_str() == text)
    }
}

impl std::str::FromStr for Role {
    type Err = eyre::Report;

    fn from_str(text: &str) -> eyre::Result<Self> {
        Self::parse(text).ok_or_else(|| {
            eyre::eyre!("unknown role {text:?}: expected initiator, source or destination")
        })
    }
}

/// Whether `id` can be a run or participant ID in a [`LogKey`].
pub fn valid_id(id: &str) -> bool {
    check_id("ID", id).is_ok()
}

/// Which log: run ID + participant + role + attempt.
///
/// The parts become the log's file name, so the two IDs are limited to 1–64
/// lowercase ASCII letters, digits, `-` and `_` — nothing that could leave
/// the log folder, and no two keys a case-insensitive file system would take
/// for one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LogKey {
    run_id: String,
    participant: String,
    role: Role,
    attempt: u32,
}

impl LogKey {
    pub fn new(
        run_id: impl Into<String>,
        participant: impl Into<String>,
        role: Role,
        attempt: u32,
    ) -> eyre::Result<Self> {
        let run_id = run_id.into();
        let participant = participant.into();
        check_id("run ID", &run_id)?;
        check_id("participant ID", &participant)?;
        Ok(Self {
            run_id,
            participant,
            role,
            attempt,
        })
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn participant(&self) -> &str {
        &self.participant
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// The name every file of this log starts with:
    /// `<run>.<participant>.<role>.<attempt>`.
    pub fn file_stem(&self) -> String {
        format!(
            "{}.{}.{}.{}",
            self.run_id,
            self.participant,
            self.role.as_str(),
            self.attempt
        )
    }

    /// The key a [`file_stem`](Self::file_stem) was made from; `None` for
    /// any other name.
    pub fn from_file_stem(stem: &str) -> Option<Self> {
        let mut parts = stem.split('.');
        let (run_id, participant, role, attempt) =
            (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let number: u32 = attempt.parse().ok()?;
        // `parse` also takes "+1" and "01", which `file_stem` never writes.
        if number.to_string() != attempt {
            return None;
        }
        Self::new(run_id, participant, Role::parse(role)?, number).ok()
    }
}

fn check_id(what: &str, id: &str) -> eyre::Result<()> {
    let allowed = |byte: u8| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
    };
    if id.is_empty() || id.len() > LONGEST_ID || !id.bytes().all(allowed) {
        eyre::bail!(
            "a job log's {what} must be 1–{LONGEST_ID} lowercase letters, digits, '-' or '_' (got {id:?})"
        );
    }
    Ok(())
}

/// One line of a log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// When the event was recorded, in milliseconds since the Unix epoch.
    pub ts_ms: u64,
    /// The event's place in its log, from 0; a complete log has no gaps.
    pub seq: u64,
    #[serde(flatten)]
    pub body: EventBody,
}

/// What an event says; `kind` on the wire.
///
/// # Raw names
///
/// A file event's `path` is the name as text. When the name is not valid
/// UTF-8 (Blit transfers such names, contract 7 `raw_relative_path`), that
/// text shows it with replacement characters and `raw` carries its exact
/// bytes, escaped by [`crate::raw_name::escape_raw`]: printable ASCII as
/// itself, every other byte — and `\` — as `\xNN`, so the bytes can be
/// recovered and two such names never read the same (review cr-jl1a-1).
/// `raw` is absent for every name that is valid UTF-8.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EventBody {
    /// Always the first event: the log's format, version and identity, and
    /// the run it records. The writer records it.
    RunStart(Box<RunStart>),
    /// A phase (`scan`, `transfer`, `delete`, …) starting or ending. The
    /// log is synced at each one.
    Phase { name: String, state: PhaseState },
    /// A file that landed at the destination, and its size when the
    /// recorder knew it.
    FileCopied {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
        /// The exact bytes of a name that is not valid UTF-8; see
        /// [`EventBody`]'s *Raw names*.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
    },
    /// A file the source finished sending. Whether it landed is the
    /// destination's to say; a file that did not follows as
    /// `file-failed`.
    FileSent {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
    },
    /// A file removed — from the destination by a mirror, from the source by
    /// a move.
    FileDeleted {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
    },
    /// A file that did not land, and why.
    FileFailed {
        path: String,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
        /// D-2026-11-24-1: whether its failure left this run's own
        /// incomplete copy at the destination — never read from `reason`.
        /// Written always, `false` included (cr-ecm34-6): a log written
        /// before the field was has none, and that is `None` — not known,
        /// never taken for `false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left_in_place: Option<bool>,
        /// TREE_FIDELITY D7 (slice 3): the entry that failed is a
        /// directory's — one the destination could not make — which a later
        /// retry asks for as the directory it is. Written only when it is.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        directory: bool,
    },
    /// TRANSFER_RULINGS T2 (a later retry): what stood at a failed file's
    /// place at the destination as the run ended — written as the log
    /// closes, after the file's `file-failed`, for every failed file whose
    /// place was looked at. A later retry obeys it.
    FilePlace {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
        place: PlaceAtEnd,
    },
    /// TREE_FIDELITY D9 (slice 4): an entry the source's walk met and did
    /// not carry — a link, a FIFO, a socket, a device — and what it is
    /// (`entry`, never read from words). Written by the end that received.
    NotCarried {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
        entry: crate::not_carried::NotCarriedKind,
    },
    /// Work outstanding but nothing moving for `idle_ms`.
    Stall { idle_ms: u64, detail: String },
    /// A line of what `-v` shows — scan time, rate, workers, the plan, how
    /// files were batched — recorded whether or not `-v` was given.
    Diagnostic { message: String },
    /// The run's closing counts.
    Summary(Summary),
    /// The last event of a log that was closed: how the run ended. The
    /// writer records it.
    RunEnd {
        outcome: Outcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Events were lost, for `reason`: logging stopped here (nothing after
    /// it was kept), or what the transfer had not handed over by the close
    /// is missing (log-relay-cut).
    LogIncomplete { reason: String },
    /// A kind this build does not know, from a newer writer.
    #[serde(other)]
    Unknown,
}

/// TRANSFER_RULINGS T2 (a later retry): what stood at a failed file's place
/// at the destination as its run ended (`claims::Place`), as a log
/// (`file-place`) and a run's record keep it. Its absence is "not known".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PlaceAtEnd {
    /// Nothing stood at the name.
    Empty,
    /// A file the run vouched for under no other name — by its device and
    /// number there, where the destination's system gives them.
    Own {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<u64>,
    },
    /// The file there is one the run vouched for under this other name —
    /// its text, and its bytes escaped where it is not text (as `raw`).
    OtherName {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
    },
}

impl PlaceAtEnd {
    /// The place as a log and a record keep it.
    pub fn of(place: &crate::claims::Place) -> Self {
        use crate::claims::Place;
        match place {
            Place::Empty => PlaceAtEnd::Empty,
            Place::Own(identity) => PlaceAtEnd::Own {
                device: identity.map(|(device, _)| device),
                file: identity.map(|(_, file)| file),
            },
            Place::OtherName(other) => PlaceAtEnd::OtherName {
                path: other.text.clone(),
                raw: other.raw.as_deref().map(crate::raw_name::escape_raw),
            },
        }
    }

    /// The place itself — `None` where what is kept cannot be read back as
    /// one (an identity half kept, a name's bytes that do not unescape):
    /// nothing is then known of it.
    pub fn place(&self) -> Option<crate::claims::Place> {
        use crate::claims::{EntryName, Place};
        Some(match self {
            PlaceAtEnd::Empty => Place::Empty,
            PlaceAtEnd::Own { device, file } => match (device, file) {
                (Some(device), Some(file)) => Place::Own(Some((*device, *file))),
                (None, None) => Place::Own(None),
                _ => return None,
            },
            PlaceAtEnd::OtherName { path, raw } => Place::OtherName(EntryName {
                text: path.clone(),
                raw: match raw {
                    Some(raw) => Some(crate::raw_name::unescape_raw(raw)?),
                    None => None,
                },
            }),
        })
    }

    /// In words, for a person reading a log.
    pub fn said(&self) -> String {
        match self {
            PlaceAtEnd::Empty => "nothing stood at the destination".into(),
            PlaceAtEnd::Own { .. } => {
                "a file of its own stood at the destination, no other name's".into()
            }
            PlaceAtEnd::OtherName { path, raw } => format!(
                "the file at the destination is the one this run copied as {}",
                shown(path, raw)
            ),
        }
    }
}

/// `run-start`'s fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunStart {
    pub format: String,
    pub version: u32,
    pub run_id: String,
    pub participant: String,
    pub role: Role,
    pub attempt: u32,
    /// The machine's host name at the time — for people; the participant
    /// ID is the identity (hostnames change).
    #[serde(default)]
    pub host: String,
    /// The blit build that wrote the log.
    #[serde(default)]
    pub build: String,
    pub run: RunInfo,
    /// cr-jlr1-1: whether this header was rebuilt by [`recover`] from the
    /// log's file name, the log's own first line having been lost — `false`
    /// when the log's writer wrote it. Written always, `false` included: a
    /// header from a blit before the field has none, and that is `None` —
    /// not known, never taken for `false`. A rebuilt header says what the
    /// file is called, not whose its events are, so no reader takes it for
    /// the run's own ([`LogShape`]): taken so, another run's partial put
    /// under a run's name gave a retry that run's failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt_from_name: Option<bool>,
}

/// What was run, as this participant saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunInfo {
    pub verb: String,
    pub source: String,
    pub destination: String,
    pub options: Vec<String>,
    /// A daemon's own ID for its part of the run (`t…`, what
    /// `blit jobs list` shows), when a daemon writes the log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

/// The run a session belongs to and its number within it (JOB_LOGS jl-2),
/// carried from the command to every machine involved. The default — no
/// run ID — means the initiator made none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunTag {
    pub run_id: String,
    /// The session's number within the run, from 1; 0 with no run ID.
    pub attempt: u32,
}

impl RunTag {
    /// The tag a session's open carries, when it names a usable run.
    pub fn from_wire(run_id: &str, attempt: u32) -> Option<Self> {
        valid_id(run_id).then(|| Self {
            run_id: run_id.to_string(),
            attempt: attempt.max(1),
        })
    }
}

/// Whether a count is none — not written then, so a log of a run with none
/// reads as it did before the count was kept.
pub(crate) fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// `summary`'s fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Summary {
    pub files_copied: u64,
    /// TREE_FIDELITY D9 (slice 3): the directories the destination made. A
    /// log from a blit before the field reads as zero.
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the destination made. A log
    /// from a blit before the field reads as zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub links_made: u64,
    pub files_deleted: u64,
    pub files_failed: u64,
    pub bytes_copied: u64,
    pub elapsed_ms: u64,
    /// TREE_FIDELITY D9 (slice 4): what the source did not carry, by kind.
    /// A log from a blit before the field reads as none.
    pub not_carried: crate::not_carried::NotCarriedCounts,
    /// cr-ecm41-1: every event the run's transfer reported reached the log
    /// before this summary — its relay drained at the close. False where the
    /// relay was cut, and in a log from a blit before the field: nothing
    /// there says the log holds every event, and no record is completed from
    /// it.
    pub all_events_logged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PhaseState {
    Start,
    End,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// Everything landed, and the source held nothing that was not carried.
    Ok,
    /// The run finished with failures — a file that did not land, or what
    /// its source held and it did not carry — or stopped on an error.
    Failed,
    /// Cancelled on request.
    Cancelled,
    /// The run ended without saying how: its process stopped, or it never
    /// closed its log.
    Interrupted,
    /// The run went on, on a daemon, after the command that started it
    /// returned (`--detach`); that daemon's log holds how it ended.
    Detached,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Cancelled => "cancelled",
            Outcome::Interrupted => "interrupted",
            Outcome::Detached => "detached",
        }
    }

    /// How a run that reached its end ended, by its account — the one rule
    /// every record of a run is told by, as its exit status is (TREE_FIDELITY
    /// D9): [`Outcome::Ok`] only when every file landed and its source held
    /// nothing it did not carry; else [`Outcome::Failed`], with what happened
    /// as its detail — the files that failed, what was not carried, both
    /// where both happened.
    pub fn of_an_ended_run(
        files_failed: u64,
        not_carried: &crate::not_carried::NotCarriedCounts,
    ) -> (Outcome, Option<String>) {
        let failed = (files_failed > 0).then(|| format!("{files_failed} file(s) failed"));
        let left =
            (!not_carried.is_empty()).then(|| format!("not carried: {}", not_carried.said()));
        match (failed, left) {
            (None, None) => (Outcome::Ok, None),
            (Some(failed), Some(left)) => (Outcome::Failed, Some(format!("{failed}; {left}"))),
            (failed, left) => (Outcome::Failed, failed.or(left)),
        }
    }
}

/// What became of a log, for the run's report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogReport {
    /// The log on disk: the finished `.jsonl.gz`, or — when finishing it
    /// failed — the partial [`recover`] finishes later. `None` when no log
    /// file could be made.
    pub path: Option<PathBuf>,
    /// Every event the run recorded is in the log, through its `run-end`.
    pub complete: bool,
    /// The first thing that went wrong, in words.
    pub problem: Option<String>,
    /// The log had no place to be kept — a deferred writer's resolver found
    /// none ([`LogWriter::start_deferred`]) — so none was meant to be: no
    /// file, and nothing missing.
    pub no_place: bool,
}

/// Where a log is kept, once known: its folder, its key, and how many
/// finished logs the folder keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogHome {
    pub dir: PathBuf,
    pub key: LogKey,
    pub keep: usize,
}

enum Msg {
    Event {
        ts_ms: u64,
        body: EventBody,
    },
    Finish {
        outcome: Outcome,
        detail: Option<String>,
    },
}

/// Records events into one log; clone it for each part of a run that
/// reports.
///
/// Recording never fails. It waits while the writer's queue is full, and
/// drops the event once the log has stopped or been finished.
#[derive(Clone)]
pub struct LogSender {
    tx: flume::Sender<Msg>,
}

impl LogSender {
    /// Record `body` from blocking code.
    pub fn record(&self, body: EventBody) {
        let _ = self.tx.send(Msg::Event {
            ts_ms: now_ms(),
            body,
        });
    }

    /// Record `body` from async code.
    pub async fn record_async(&self, body: EventBody) {
        let _ = self
            .tx
            .send_async(Msg::Event {
                ts_ms: now_ms(),
                body,
            })
            .await;
    }
}

/// One log being written (see the module docs). Dropping it without
/// [`finish`](Self::finish) closes the log as interrupted once every
/// [`LogSender`] is gone too.
pub struct LogWriter {
    sender: LogSender,
    thread: Option<JoinHandle<LogReport>>,
    /// Why the writer thread could not be started.
    spawn_error: Option<String>,
}

impl LogWriter {
    /// Start the log `key` in `dir`, recording `run-start` with `run`.
    /// Finishing it later prunes `dir` to the newest `keep` finished logs.
    ///
    /// Returns at once: the folder and files are made on the writer's
    /// thread, and a failure there leaves an incomplete log, never an error.
    pub fn start(dir: &Path, key: LogKey, run: RunInfo, keep: usize) -> Self {
        let home = LogHome {
            dir: dir.to_path_buf(),
            key,
            keep,
        };
        Self::start_deferred(run, move || Some(home))
    }

    /// Start a log whose place is not known yet (JOB_LOGS jl-5): the queue
    /// and its senders exist at once, and what is recorded now waits there,
    /// as behind any slow writer. The writer's thread first calls `resolve`
    /// — which may read files, take its time — then opens the log where it
    /// says and writes `run-start` (stamped now) and everything waiting, in
    /// order. When `resolve` finds no place, no file is kept and every
    /// event is dropped at once, as after the log is finished, so no
    /// producer waits; the report says so ([`LogReport::no_place`]).
    pub fn start_deferred(
        run: RunInfo,
        resolve: impl FnOnce() -> Option<LogHome> + Send + 'static,
    ) -> Self {
        Self::start_tuned(run, resolve, Tuning::new())
    }

    fn start_tuned(
        run: RunInfo,
        resolve: impl FnOnce() -> Option<LogHome> + Send + 'static,
        tuning: Tuning,
    ) -> Self {
        let (tx, rx) = flume::bounded(tuning.queue_depth);
        let started_ms = now_ms();
        let spawned = std::thread::Builder::new()
            .name("blit-job-log".into())
            .spawn(move || write_log(run, started_ms, resolve, rx, tuning));
        let (thread, spawn_error) = match spawned {
            Ok(thread) => (Some(thread), None),
            Err(error) => (
                None,
                Some(format!("could not start the log writer: {error}")),
            ),
        };
        Self {
            sender: LogSender { tx },
            thread,
            spawn_error,
        }
    }

    pub fn sender(&self) -> LogSender {
        self.sender.clone()
    }

    pub fn record(&self, body: EventBody) {
        self.sender.record(body);
    }

    pub async fn record_async(&self, body: EventBody) {
        self.sender.record_async(body).await;
    }

    /// Close the log: record `run-end`, compress the log into place and
    /// prune the folder. Blocks until done — compressing a large log takes
    /// a moment — so async code calls it through `spawn_blocking`.
    pub fn finish(mut self, outcome: Outcome, detail: Option<String>) -> LogReport {
        let Some(thread) = self.thread.take() else {
            return LogReport {
                problem: self.spawn_error.take(),
                ..LogReport::default()
            };
        };
        let _ = self.sender.tx.send(Msg::Finish { outcome, detail });
        thread.join().unwrap_or_else(|_| LogReport {
            problem: Some("the log writer stopped unexpectedly".into()),
            ..LogReport::default()
        })
    }
}

struct Tuning {
    queue_depth: usize,
    sync_interval: Duration,
    /// The append that would write this `seq` fails once.
    #[cfg(test)]
    fail_at_seq: Option<u64>,
    /// The writer waits for this before it starts.
    #[cfg(test)]
    start_gate: Option<flume::Receiver<()>>,
}

impl Tuning {
    fn new() -> Self {
        Self {
            queue_depth: QUEUE_DEPTH,
            sync_interval: SYNC_INTERVAL,
            #[cfg(test)]
            fail_at_seq: None,
            #[cfg(test)]
            start_gate: None,
        }
    }
}

/// The writer thread.
fn write_log(
    run: RunInfo,
    started_ms: u64,
    resolve: impl FnOnce() -> Option<LogHome>,
    rx: flume::Receiver<Msg>,
    tuning: Tuning,
) -> LogReport {
    #[cfg(test)]
    if let Some(gate) = &tuning.start_gate {
        let _ = gate.recv();
    }
    let Some(LogHome { dir, key, keep }) = resolve() else {
        // No place for the log. The queue goes with this thread, so every
        // event, waiting or still to come, is dropped at once and no
        // producer waits on it.
        return LogReport {
            no_place: true,
            ..LogReport::default()
        };
    };
    let mut writer = Writer::open(dir, key.file_stem(), &tuning);
    writer.append(
        started_ms,
        EventBody::RunStart(Box::new(RunStart {
            format: FORMAT.into(),
            version: VERSION,
            run_id: key.run_id,
            participant: key.participant,
            role: key.role,
            attempt: key.attempt,
            host: hostname::get()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            build: crate::transfer_session::session_build_id().into(),
            run,
            rebuilt_from_name: Some(false),
        })),
    );
    let (outcome, detail) = loop {
        match rx.recv_timeout(writer.until_sync(tuning.sync_interval)) {
            Ok(Msg::Event { ts_ms, body }) => {
                let phase = matches!(body, EventBody::Phase { .. });
                writer.append(ts_ms, body);
                if phase || writer.until_sync(tuning.sync_interval).is_zero() {
                    writer.sync();
                }
            }
            Ok(Msg::Finish { outcome, detail }) => break (outcome, detail),
            Err(flume::RecvTimeoutError::Timeout) => writer.sync(),
            Err(flume::RecvTimeoutError::Disconnected) => {
                break (Outcome::Interrupted, Some(UNCLOSED_NOTE.into()))
            }
        }
    };
    // A handle still recording now fails at once instead of waiting on a
    // queue no one drains.
    drop(rx);
    writer.append(now_ms(), EventBody::RunEnd { outcome, detail });
    writer.sync();
    writer.finish(keep)
}

/// The writer thread's state for one log.
struct Writer {
    dir: PathBuf,
    stem: String,
    /// The sidecar lock, held from opening the log until it is finished.
    lock: Option<File>,
    /// The partial being appended to; `None` once logging has stopped.
    file: Option<PartialFile>,
    report: LogReport,
}

impl Writer {
    fn open(dir: PathBuf, stem: String, tuning: &Tuning) -> Self {
        let mut writer = Writer {
            dir,
            stem,
            lock: None,
            file: None,
            report: LogReport::default(),
        };
        match open_partial(&writer.dir, &writer.stem) {
            Ok((lock, file)) => {
                writer.report.path = Some(path_of(&writer.dir, &writer.stem, PARTIAL_SUFFIX));
                writer.lock = Some(lock);
                writer.file = Some(PartialFile {
                    out: BufWriter::with_capacity(64 * 1024, file),
                    line: Vec::new(),
                    next_seq: 0,
                    unsynced: false,
                    last_sync: Instant::now(),
                    #[cfg(test)]
                    fail_at_seq: tuning.fail_at_seq,
                });
            }
            Err(error) => {
                writer.report.problem = Some(format!(
                    "could not start the log in {}: {error}",
                    writer.dir.display()
                ))
            }
        }
        #[cfg(not(test))]
        let _ = tuning;
        writer
    }

    fn append(&mut self, ts_ms: u64, body: EventBody) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if let Err(error) = file.append(ts_ms, body) {
            self.stop(error);
        }
    }

    fn sync(&mut self) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if !file.unsynced {
            return;
        }
        if let Err(error) = file.sync() {
            self.stop(error);
        }
    }

    /// How long until what was written is due to be synced.
    fn until_sync(&self, interval: Duration) -> Duration {
        match &self.file {
            Some(file) if file.unsynced => interval.saturating_sub(file.last_sync.elapsed()),
            _ => IDLE_WAIT,
        }
    }

    /// Logging stops at the first write that fails; the transfer goes on.
    fn stop(&mut self, error: io::Error) {
        let reason = format!("could not write the log: {error}");
        if let Some(mut file) = self.file.take() {
            // Best effort. The failed write may have left part of a line, so
            // end it first and the marker stands as a line of its own.
            let _ = file.out.write_all(b"\n").and_then(|()| {
                file.append(
                    now_ms(),
                    EventBody::LogIncomplete {
                        reason: reason.clone(),
                    },
                )?;
                file.sync()
            });
        }
        self.report.problem.get_or_insert(reason);
    }

    fn finish(mut self, keep: usize) -> LogReport {
        self.report.complete = self.file.is_some();
        // Close the partial before compressing it; it was synced already.
        drop(self.file.take());
        let Some(lock) = self.lock.take() else {
            return self.report;
        };
        match compress_into_place(&self.dir, &self.stem, None) {
            Ok(finished) => self.report.path = Some(finished),
            Err(error) => {
                self.report.problem.get_or_insert_with(|| {
                    format!("could not finish the log (the next start finishes it): {error}")
                });
                return self.report;
            }
        }
        drop(lock);
        let _ = fs::remove_file(path_of(&self.dir, &self.stem, LOCK_SUFFIX));
        if let Err(error) = prune(&self.dir, keep) {
            log::warn!("job logs: pruning {} failed: {error}", self.dir.display());
        }
        self.report
    }
}

struct PartialFile {
    out: BufWriter<File>,
    /// Each event is serialized here first, so the file only ever receives
    /// whole lines.
    line: Vec<u8>,
    next_seq: u64,
    unsynced: bool,
    last_sync: Instant,
    #[cfg(test)]
    fail_at_seq: Option<u64>,
}

impl PartialFile {
    fn append(&mut self, ts_ms: u64, body: EventBody) -> io::Result<()> {
        self.line.clear();
        serde_json::to_writer(
            &mut self.line,
            &Event {
                ts_ms,
                seq: self.next_seq,
                body,
            },
        )?;
        self.line.push(b'\n');
        #[cfg(test)]
        if self.fail_at_seq == Some(self.next_seq) {
            // Half the line reaches the file, as a write cut short by a full
            // disk leaves it.
            self.fail_at_seq = None;
            self.out.write_all(&self.line[..self.line.len() / 2])?;
            return Err(io::Error::other("injected write failure"));
        }
        self.out.write_all(&self.line)?;
        self.next_seq += 1;
        self.unsynced = true;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.out.flush()?;
        sync_data(self.out.get_ref())?;
        self.unsynced = false;
        self.last_sync = Instant::now();
        Ok(())
    }
}

/// Take the key's lock and create its partial. Fails rather than touch a
/// log another writer owns or one this key already has.
fn open_partial(dir: &Path, stem: &str) -> io::Result<(File, File)> {
    fs::create_dir_all(dir)?;
    let lock_path = path_of(dir, stem, LOCK_SUFFIX);
    let lock = open_lock_file(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::other("another writer has this log open"))
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let created = if path_of(dir, stem, FINISHED_SUFFIX).exists() {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "this run already has a finished log",
        ))
    } else {
        // A partial already here is an earlier writer's record of this key;
        // never append to it or truncate it.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path_of(dir, stem, PARTIAL_SUFFIX))
    };
    match created {
        Ok(file) => Ok((lock, file)),
        Err(error) => {
            drop(lock);
            let _ = fs::remove_file(&lock_path);
            Err(error)
        }
    }
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn path_of(dir: &Path, stem: &str, suffix: &str) -> PathBuf {
    dir.join(format!("{stem}{suffix}"))
}

/// Compress the partial into `<stem>.jsonl.gz` — through a temp file and one
/// rename, so a reader or a crash sees either no finished log or a whole
/// one — then remove the partial. The finished log keeps the partial's
/// modified time, so pruning orders a recovered log by when its run wrote.
fn compress_into_place(dir: &Path, stem: &str, header: Option<&[u8]>) -> io::Result<PathBuf> {
    let partial = path_of(dir, stem, PARTIAL_SUFFIX);
    let temp = path_of(dir, stem, TEMP_SUFFIX);
    let finished = path_of(dir, stem, FINISHED_SUFFIX);
    if let Err(error) = write_compressed(&partial, &temp, &finished, header) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    sync_dir(dir);
    // The finished log is whole now; a partial left by a failure here is
    // removed by `recover`.
    if let Err(error) = fs::remove_file(&partial) {
        log::warn!(
            "job logs: could not remove {} after finishing it: {error}",
            partial.display()
        );
    }
    Ok(finished)
}

/// `header`, when given, goes first: a rebuilt `run-start` for a log whose
/// own was lost.
fn write_compressed(
    partial: &Path,
    temp: &Path,
    finished: &Path,
    header: Option<&[u8]>,
) -> io::Result<()> {
    let mut input = File::open(partial)?;
    let modified = input.metadata()?.modified()?;
    let mut encoder = GzEncoder::new(BufWriter::new(File::create(temp)?), Compression::fast());
    if let Some(header) = header {
        encoder.write_all(header)?;
    }
    io::copy(&mut input, &mut encoder)?;
    let output = encoder
        .finish()?
        .into_inner()
        .map_err(|error| error.into_error())?;
    output.set_modified(modified)?;
    sync_all(&output)?;
    drop(output);
    fs::rename(temp, finished)
}

/// Make a rename in `dir` durable (POSIX); Windows has no directory handle
/// to sync and needs none.
pub(crate) fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = File::open(dir) {
        let _ = sync_all(&handle);
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Flush what was written to `file` to the device — a job log's or job
/// record's flush (JOB_LOGS, FAST acceptance). On Apple platforms the
/// standard library's `sync_all`/`sync_data` issue `F_FULLFSYNC`, which
/// also empties the drive's own write cache and costs milliseconds each:
/// about ten of them made every command ~50 ms slower (measured
/// 2026-10-08, `docs/bench/job-logs-fast-2026-10-08/`), while blit flushes
/// no ordinary copied file at all. Logs and records are flushed with
/// POSIX `fsync(2)` there, as durable as on every other platform.
pub(crate) fn sync_all(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        posix_fsync(file)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_all()
    }
}

/// [`sync_all`] for a file whose data alone must reach the device.
pub(crate) fn sync_data(file: &File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        posix_fsync(file)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_data()
    }
}

#[cfg(target_vendor = "apple")]
fn posix_fsync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `fsync` reads only the descriptor, which `file` keeps open
    // for the call.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// What [`recover`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Logs this call finished, closed as interrupted unless they already
    /// held their `run-end`.
    pub finished: Vec<PathBuf>,
    /// Partials left alone because a running writer still owns them.
    pub live: usize,
    /// Logs that could not be recovered, and why; they stay as they are for
    /// the next attempt.
    pub problems: Vec<String>,
}

/// Finish every log in `dir` that a stopped process left behind (run at
/// startup). A partial whose lock is free has no writer: it gets a `run-end`
/// marked interrupted — unless it already ends with one, the crash having
/// come while it was being compressed — and is compressed into place.
/// Partials a running writer holds are left alone.
pub fn recover(dir: &Path) -> Recovery {
    let mut recovery = Recovery::default();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return recovery,
        Err(error) => {
            recovery
                .problems
                .push(format!("could not read {}: {error}", dir.display()));
            return recovery;
        }
    };
    let mut stems: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name
            .strip_suffix(PARTIAL_SUFFIX)
            .or_else(|| name.strip_suffix(TEMP_SUFFIX))
        else {
            continue;
        };
        if LogKey::from_file_stem(stem).is_some() && !stems.iter().any(|seen| seen == stem) {
            stems.push(stem.to_string());
        }
    }
    stems.sort();
    for stem in stems {
        match recover_one(dir, &stem) {
            Ok(Recovered::Finished(path)) => recovery.finished.push(path),
            Ok(Recovered::Live) => recovery.live += 1,
            Ok(Recovered::Tidied) => {}
            Err(error) => recovery.problems.push(format!("{stem}: {error}")),
        }
    }
    recovery
}

enum Recovered {
    Finished(PathBuf),
    Live,
    /// Only leftovers of a log already finished were removed.
    Tidied,
}

fn recover_one(dir: &Path, stem: &str) -> io::Result<Recovered> {
    let lock_path = path_of(dir, stem, LOCK_SUFFIX);
    let lock = open_lock_file(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Recovered::Live),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let partial = path_of(dir, stem, PARTIAL_SUFFIX);
    let recovered = if !partial.exists() {
        // A temp file whose partial is gone.
        remove_if_present(&path_of(dir, stem, TEMP_SUFFIX))?;
        Recovered::Tidied
    } else if path_of(dir, stem, FINISHED_SUFFIX).exists() {
        // Finished before the crash; only removing the partial was lost.
        fs::remove_file(&partial)?;
        remove_if_present(&path_of(dir, stem, TEMP_SUFFIX))?;
        Recovered::Tidied
    } else {
        let lost_start = close_interrupted(&partial)?;
        // Review cr-jlfix1-1: typed reading needs the header, so a log whose
        // start was lost (a crash before its first sync) gets one rebuilt
        // from its name, at the front of the finished file.
        let header = match (lost_start, LogKey::from_file_stem(stem)) {
            (true, Some(key)) => Some(rebuilt_header(&key, &partial)?),
            _ => None,
        };
        Recovered::Finished(compress_into_place(dir, stem, header.as_deref())?)
    };
    drop(lock);
    let _ = fs::remove_file(&lock_path);
    Ok(recovered)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Append `run-end` (interrupted) to a partial that lacks one, keeping the
/// partial's modified time. Returns whether the partial's start — its
/// `run-start` header — was lost. Reads the partial line by line without
/// the header check, since recovering a damaged log is the point.
fn close_interrupted(partial: &Path) -> io::Result<bool> {
    let mut last = None;
    let mut lost_start = true;
    let mut first = true;
    let mut lines = decode(File::open(partial)?)?;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if lines.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let text = buf.trim_ascii();
        if text.is_empty() {
            continue;
        }
        if first {
            first = false;
            lost_start = check_header(text).is_err();
        }
        if let Ok(event) = serde_json::from_slice::<Event>(text) {
            last = Some(event);
        }
    }
    if let Some(Event {
        body: EventBody::RunEnd { .. },
        ..
    }) = last
    {
        return Ok(lost_start);
    }
    let mut file = OpenOptions::new().read(true).append(true).open(partial)?;
    let modified = file.metadata()?.modified()?;
    let mut line = Vec::new();
    // A torn last line gets its end, so the new event is a line of its own.
    if file.metadata()?.len() > 0 {
        let mut byte = [0u8; 1];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut byte)?;
        if byte[0] != b'\n' {
            line.push(b'\n');
        }
    }
    serde_json::to_writer(
        &mut line,
        &Event {
            ts_ms: now_ms(),
            // Review cr-jlfix2-2: with nothing surviving, the start was
            // lost too, and the header rebuilt for it holds 0.
            seq: last.map_or(1, |event| event.seq + 1),
            body: EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: Some(if lost_start {
                    format!("{RECOVERED_NOTE}{LOST_START_NOTE}")
                } else {
                    RECOVERED_NOTE.into()
                }),
            },
        },
    )?;
    line.push(b'\n');
    file.write_all(&line)?;
    sync_data(&file)?;
    drop(file);
    fs::set_times(partial, fs::FileTimes::new().set_modified(modified))?;
    Ok(lost_start)
}

/// A `run-start` line for a log whose own was lost, from what its file name
/// says, stamped with the partial's modified time — and saying so
/// (cr-jlr1-1: [`RunStart::rebuilt_from_name`]).
fn rebuilt_header(key: &LogKey, partial: &Path) -> io::Result<Vec<u8>> {
    let ts_ms = fs::metadata(partial)?
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    let mut line = serde_json::to_vec(&Event {
        ts_ms,
        seq: 0,
        body: EventBody::RunStart(Box::new(RunStart {
            format: FORMAT.into(),
            version: VERSION,
            run_id: key.run_id.clone(),
            participant: key.participant.clone(),
            role: key.role,
            attempt: key.attempt,
            host: String::new(),
            build: String::new(),
            run: RunInfo {
                verb: "unknown".into(),
                ..RunInfo::default()
            },
            rebuilt_from_name: Some(true),
        })),
    })?;
    line.push(b'\n');
    Ok(line)
}

/// Remove finished logs in `dir` beyond the newest `keep`, newest by when
/// each run last wrote to its log; returns the logs removed.
///
/// Holds `dir`'s prune lock throughout, so two runs finishing at once do not
/// race, and touches only finished logs: never a partial (a running log, or
/// one not yet recovered) and never a file that is not a log. Waits for the
/// lock, so call it from blocking code.
pub fn prune(dir: &Path, keep: usize) -> io::Result<Vec<PathBuf>> {
    let lock = open_lock_file(&dir.join(PRUNE_LOCK))?;
    lock.lock()?;
    let mut finished = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(FINISHED_SUFFIX)) else {
            continue;
        };
        if LogKey::from_file_stem(stem).is_none() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if meta.is_file() {
            finished.push((modified, entry.path()));
        }
    }
    // Newest first; names break ties so the order is the same every time.
    finished.sort_by(|a, b| b.cmp(a));
    let mut removed = Vec::new();
    for (_, path) in finished.into_iter().skip(keep) {
        match fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(error) => log::warn!("job logs: could not prune {}: {error}", path.display()),
        }
    }
    Ok(removed)
}

/// The log for `key` in `dir`: its finished file, or the partial of a run
/// still going (or not yet recovered); `None` if there is neither.
pub fn find_log(dir: &Path, key: &LogKey) -> Option<FoundLog> {
    let stem = key.file_stem();
    let finished = path_of(dir, &stem, FINISHED_SUFFIX);
    let partial = path_of(dir, &stem, PARTIAL_SUFFIX);
    let found = |path: PathBuf, finished: bool| FoundLog {
        key: key.clone(),
        path,
        finished,
    };
    // Finished, partial, then finished again: a run that finishes between the
    // first two looks is still found.
    if finished.is_file() {
        return Some(found(finished, true));
    }
    if partial.is_file() {
        return Some(found(partial, false));
    }
    finished.is_file().then(|| found(finished, true))
}

/// A log found in a folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundLog {
    pub key: LogKey,
    pub path: PathBuf,
    /// `false` for a partial: the run is going, or its log waits for
    /// [`recover`].
    pub finished: bool,
}

/// Every log in `dir` for the run `run_id` — in `role` only, when given —
/// ordered by role, participant and attempt. Errors only when `run_id`
/// cannot name a log or `dir` cannot be read; a missing `dir` holds no logs.
pub fn logs_for_run(dir: &Path, run_id: &str, role: Option<Role>) -> eyre::Result<Vec<FoundLog>> {
    check_id("run ID", run_id)?;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(eyre::Report::new(error)),
    };
    let mut found: Vec<FoundLog> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (stem, finished) = if let Some(stem) = name.strip_suffix(FINISHED_SUFFIX) {
            (stem, true)
        } else if let Some(stem) = name.strip_suffix(PARTIAL_SUFFIX) {
            (stem, false)
        } else {
            continue;
        };
        let Some(key) = LogKey::from_file_stem(stem) else {
            continue;
        };
        if key.run_id != run_id || role.is_some_and(|role| role != key.role) {
            continue;
        }
        // A run caught between finishing and removing its partial shows
        // once, as finished.
        if let Some(seen) = found.iter_mut().find(|seen| seen.key == key) {
            if finished {
                *seen = FoundLog {
                    key,
                    path: entry.path(),
                    finished,
                };
            }
            continue;
        }
        found.push(FoundLog {
            key,
            path: entry.path(),
            finished,
        });
    }
    found.sort_by(|a, b| {
        (a.key.role.as_str(), &a.key.participant, a.key.attempt).cmp(&(
            b.key.role.as_str(),
            &b.key.participant,
            b.key.attempt,
        ))
    });
    Ok(found)
}

/// Every log in `dir`, newest first (by when its run last wrote); a
/// missing `dir` holds none.
pub fn logs_in(dir: &Path) -> io::Result<Vec<FoundLog>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found: Vec<(SystemTime, FoundLog)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (stem, finished) = if let Some(stem) = name.strip_suffix(FINISHED_SUFFIX) {
            (stem, true)
        } else if let Some(stem) = name.strip_suffix(PARTIAL_SUFFIX) {
            (stem, false)
        } else {
            continue;
        };
        let Some(key) = LogKey::from_file_stem(stem) else {
            continue;
        };
        // A run caught between finishing and removing its partial shows
        // once, as finished.
        if let Some(seen) = found.iter_mut().find(|(_, seen)| seen.key == key) {
            if finished {
                seen.1.path = entry.path();
                seen.1.finished = true;
            }
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(UNIX_EPOCH);
        found.push((
            modified,
            FoundLog {
                key,
                path: entry.path(),
                finished,
            },
        ));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.path.cmp(&a.1.path)));
    Ok(found.into_iter().map(|(_, log)| log).collect())
}

/// What a log says about its run, for a listing (`blit jobs list`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LogOverview {
    pub run_id: String,
    pub role: Option<Role>,
    pub attempt: u32,
    pub started_ms: Option<u64>,
    pub run: RunInfo,
    /// How the run ended; `None` while it runs (or its log was cut short).
    pub outcome: Option<Outcome>,
    pub detail: Option<String>,
    pub summary: Option<Summary>,
}

/// Read a log through for its [`LogOverview`].
pub fn overview(path: &Path) -> io::Result<LogOverview> {
    let mut found = LogOverview::default();
    for line in open_log(path)? {
        let LogLine::Event(event) = line? else {
            continue;
        };
        match event.body {
            EventBody::RunStart(start) => {
                found.run_id = start.run_id;
                found.role = Some(start.role);
                found.attempt = start.attempt;
                found.started_ms = Some(event.ts_ms);
                found.run = start.run;
            }
            EventBody::Summary(summary) => found.summary = Some(summary),
            EventBody::RunEnd { outcome, detail } => {
                found.outcome = Some(outcome);
                found.detail = detail;
            }
            _ => {}
        }
    }
    Ok(found)
}

/// A log's `run-start` header, checked as [`open_log`] checks it.
pub fn read_start(path: &Path) -> io::Result<RunStart> {
    match open_log(path)?.next() {
        Some(Ok(LogLine::Event(Event {
            body: EventBody::RunStart(start),
            ..
        }))) => Ok(*start),
        Some(Err(error)) => Err(error),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a blit job log: it does not start with its header",
        )),
    }
}

/// Whether `path` names a log still being written — or waiting for
/// [`recover`] — by the name the log folder gives it.
pub fn is_partial(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(PARTIAL_SUFFIX))
}

/// The run whose log in `dir` was written by a daemon for its job
/// `job_id` (`RunInfo::job_id` in `run-start`), so a job is found by the
/// daemon's own ID as well as by its run's (JOB_LOGS jl-2). Reads only
/// each log's first line.
pub fn run_for_job(dir: &Path, job_id: &str) -> Option<String> {
    logs_for_job(dir, job_id, None).map(|(run, _)| run)
}

/// The logs in `dir` a daemon wrote for its job `job_id` — each whose
/// `run-start` names it (`RunInfo::job_id`), in `role` only when given —
/// and the run they belong to; `None` when no log names the job. Only the
/// job's own (jobs-watch-other-pass): a run's other passes are other jobs
/// of that daemon, and their logs are its run's ([`logs_for_run`]) — a
/// retry pass's ID gave the main pass's log and failures. Ordered as
/// [`logs_for_run`] orders. Reads only each log's first line.
pub fn logs_for_job(
    dir: &Path,
    job_id: &str,
    role: Option<Role>,
) -> Option<(String, Vec<FoundLog>)> {
    let entries = fs::read_dir(dir).ok()?;
    let mut run: Option<String> = None;
    let mut found: Vec<FoundLog> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let (stem, finished) = if let Some(stem) = name.strip_suffix(FINISHED_SUFFIX) {
            (stem, true)
        } else if let Some(stem) = name.strip_suffix(PARTIAL_SUFFIX) {
            (stem, false)
        } else {
            continue;
        };
        let Some(key) = LogKey::from_file_stem(stem) else {
            continue;
        };
        if role.is_some_and(|role| role != key.role) {
            continue;
        }
        let Ok(mut lines) = open_log(&entry.path()) else {
            continue;
        };
        let Some(Ok(LogLine::Event(Event {
            body: EventBody::RunStart(start),
            ..
        }))) = lines.next()
        else {
            continue;
        };
        // The log's own first line, of the run its name says.
        if start.run.job_id.as_deref() != Some(job_id) || start.run_id != key.run_id {
            continue;
        }
        run.get_or_insert_with(|| start.run_id.clone());
        // A run caught between finishing and removing its partial shows
        // once, as finished.
        if let Some(seen) = found.iter_mut().find(|seen| seen.key == key) {
            if finished {
                *seen = FoundLog {
                    key,
                    path: entry.path(),
                    finished,
                };
            }
            continue;
        }
        found.push(FoundLog {
            key,
            path: entry.path(),
            finished,
        });
    }
    found.sort_by(|a, b| {
        (a.key.role.as_str(), &a.key.participant, a.key.attempt).cmp(&(
            b.key.role.as_str(),
            &b.key.participant,
            b.key.attempt,
        ))
    });
    run.map(|run| (run, found))
}

/// One event as a line of text, for `blit jobs log` without `--json`
/// (R1's "json to txt converter"). Times are shown in the reader's local
/// time zone.
pub fn text_line(event: &Event) -> String {
    let when = i64::try_from(event.ts_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_else(|| event.ts_ms.to_string());
    format!("{when}  {}", describe(&event.body))
}

/// A file event's name as a person reads it (names-raw-on-terminal): as
/// every message for people shows a name ([`crate::shown::name`]) — from its
/// exact bytes when it is not valid UTF-8, each byte that is not text as
/// `\x..`, so that no two files ever read the same (reviews cr-jlfix1-2,
/// cr-jlfix2-3); `raw` is those bytes as the log stores them
/// ([`crate::raw_name::escape_raw`]).
pub fn shown_name(path: &str, raw: Option<&str>) -> String {
    let bytes = raw.and_then(crate::raw_name::unescape_raw);
    crate::shown::name(path, bytes.as_deref())
}

fn shown(path: &str, raw: &Option<String>) -> String {
    shown_name(path, raw.as_deref())
}

fn describe(body: &EventBody) -> String {
    let seconds = |ms: u64| format!("{:.1}s", ms as f64 / 1000.0);
    match body {
        EventBody::RunStart(start) => {
            let host = if start.host.is_empty() {
                &start.participant
            } else {
                &start.host
            };
            let mut text = format!(
                "start    {} {} -> {} (job {}, {} on {host}, attempt {}, blit {})",
                start.run.verb,
                start.run.source,
                start.run.destination,
                start.run_id,
                start.role.as_str(),
                start.attempt,
                start.build,
            );
            if !start.run.options.is_empty() {
                text.push_str(&format!(" options: {}", start.run.options.join(" ")));
            }
            if start.rebuilt_from_name == Some(true) {
                text.push_str(" [rebuilt from the log's name: its own first line was lost]");
            }
            text
        }
        EventBody::Phase { name, state } => {
            let state = match state {
                PhaseState::Start => "started",
                PhaseState::End => "ended",
            };
            format!("phase    {name} {state}")
        }
        EventBody::FileCopied { path, bytes, raw } => {
            let path = shown(path, raw);
            match bytes {
                Some(bytes) => {
                    format!("copied   {path} ({})", crate::display::format_bytes(*bytes))
                }
                None => format!("copied   {path}"),
            }
        }
        EventBody::FileSent { path, raw } => format!("sent     {}", shown(path, raw)),
        EventBody::FileDeleted { path, raw } => format!("deleted  {}", shown(path, raw)),
        EventBody::FileFailed {
            path, reason, raw, ..
        } => {
            format!("FAILED   {}: {reason}", shown(path, raw))
        }
        EventBody::FilePlace { path, raw, place } => {
            format!("place    {}: {}", shown(path, raw), place.said())
        }
        EventBody::NotCarried { path, raw, entry } => {
            format!("not carried  {} ({})", shown(path, raw), entry.said())
        }
        EventBody::Stall { idle_ms, detail } => {
            format!("stall    nothing moved for {}: {detail}", seconds(*idle_ms))
        }
        EventBody::Diagnostic { message } => format!("info     {message}"),
        EventBody::Summary(summary) => {
            // TREE_FIDELITY D9 (slice 4): and what was not carried.
            let not_carried = if summary.not_carried.is_empty() {
                String::new()
            } else {
                format!(", not carried: {}", summary.not_carried.said())
            };
            format!(
                "summary  {} copied ({}), {} deleted, {} failed{not_carried}, in {}",
                summary.files_copied,
                crate::display::format_bytes(summary.bytes_copied),
                summary.files_deleted,
                summary.files_failed,
                seconds(summary.elapsed_ms),
            )
        }
        EventBody::RunEnd { outcome, detail } => {
            let outcome = outcome.as_str();
            match detail {
                Some(detail) => format!("end      {outcome}: {detail}"),
                None => format!("end      {outcome}"),
            }
        }
        EventBody::LogIncomplete { reason } => {
            format!("LOG INCOMPLETE  {reason}")
        }
        EventBody::Unknown => "unknown  an event from a newer blit".into(),
    }
}

const MACHINE_ID_FILE: &str = "machine-id";

/// A new run ID (JOB_LOGS "Identity"): 128 random bits as lowercase hex,
/// made where the command is typed and sent with the transfer, so every
/// machine involved logs the run under it.
pub fn new_run_id() -> io::Result<String> {
    random_id()
}

fn random_id() -> io::Result<String> {
    use rand::{rngs::SysRng, TryRng};
    let mut bits = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut bits)
        .map_err(|error| io::Error::other(format!("system RNG unavailable: {error}")))?;
    Ok(bits.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// This machine's participant ID, kept in `dir`: made on first use (128
/// random bits as lowercase hex) and read back after. Host names change; this
/// does not.
pub fn machine_id(dir: &Path) -> io::Result<String> {
    let path = dir.join(MACHINE_ID_FILE);
    if !path.exists() {
        let id = random_id()?;
        fs::create_dir_all(dir)?;
        publish_machine_id(dir, &path, &id)?;
    }
    // cr-ecm3-6: another process may have made the file a moment ago and
    // not written it yet. Two commands first using one settings folder at
    // the same time did just that: one created the file, the other read
    // it empty, took it for a file that "does not hold a machine ID" and
    // ran unlogged, its job unsaved. A file that is empty, or whose one
    // line is not finished, is that moment — read again shortly. The line
    // is finished when it ends, or holds the 32 characters this function
    // writes; what a finished line holds is judged at once.
    //
    // cr-ecm4-5: this function no longer leaves such a moment itself
    // ([`publish_machine_id`]); the wait is for a file written in place —
    // by a build before that, or where the folder's filesystem has no
    // hard links. And a line STILL unfinished when the wait runs out is
    // never taken for the ID: 16 of the 32 digits passed [`check_id`], a
    // job was saved under them, and once the writer finished, the same
    // machine refused that job as another machine's.
    let mut waited = 0;
    loop {
        let text = fs::read_to_string(&path)?;
        let id = text.trim();
        let finished = text.ends_with('\n') || id.len() == MACHINE_ID_LEN;
        if finished {
            return match check_id("machine ID", id) {
                Ok(()) => Ok(id.to_string()),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} does not hold a machine ID", path.display()),
                )),
            };
        }
        if waited >= MACHINE_ID_READS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} holds a machine ID that was never finished being written; delete the \
                     file and blit makes a new one",
                    path.display()
                ),
            ));
        }
        waited += 1;
        std::thread::sleep(MACHINE_ID_WAIT);
    }
}

/// cr-ecm4-5: make `path` hold `id`, WHOLE from the first moment the name
/// exists, unless another process has made it already (then theirs
/// stands). The ID is written to a draft beside it, and the draft is
/// given the name with a hard link — one operation, which fails if the
/// name is taken and never replaces it. The file used to be created under
/// its own name and written after, so a reader could find it empty or
/// half written.
///
/// Where the draft cannot be made or linked (a filesystem with no hard
/// links), the ID is written in place as before; a reader waits for it,
/// and takes nothing unfinished for an ID.
fn publish_machine_id(dir: &Path, path: &Path, id: &str) -> io::Result<()> {
    let line = format!("{id}\n");
    let draft = dir.join(format!("{MACHINE_ID_FILE}.{}.{id}.tmp", std::process::id()));
    let published = write_new(&draft, &line).and_then(|()| match fs::hard_link(&draft, path) {
        // Another process made it first; read theirs.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        linked => linked,
    });
    let _ = fs::remove_file(&draft);
    if published.is_ok() {
        return Ok(());
    }
    match write_new(path, &line) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        written => written,
    }
}

/// `line` as the whole content of a new file at `path`, on disk before
/// this returns. `AlreadyExists` when the name is taken.
fn write_new(path: &Path, line: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    #[cfg(test)]
    tests::a_new_file_exists_and_is_empty();
    file.write_all(line.as_bytes())?;
    sync_all(&file)
}

/// The length of the ID [`machine_id`] writes: 128 bits as hex.
const MACHINE_ID_LEN: usize = 32;

/// How long [`machine_id`] gives another process to finish writing the
/// file it has just created: 100 reads, 10 ms apart.
const MACHINE_ID_READS: u32 = 100;
const MACHINE_ID_WAIT: std::time::Duration = std::time::Duration::from_millis(10);

/// One line of a log, as read back.
#[derive(Clone, Debug, PartialEq)]
pub enum LogLine {
    Event(Event),
    /// A line that is not an event. `torn` marks a last line with no end —
    /// the damage a crash mid-write leaves.
    Unreadable {
        line: u64,
        torn: bool,
    },
}

/// cr-ecm42-1: whether one log is whole, as every reader of a run's logs — a
/// retry's, a detached run's — takes it: every event its writer numbered, in
/// order, from 0; exactly one summary, holding the evidence that every event
/// reached the log (cr-ecm41-1), and then its `run-end`, with nothing after.
/// Read each its own way, the retry's reader took events after the end, and
/// neither held a log to one summary and then the end.
///
/// cr-ecm43-2: and the log is the one the reader asked for. It opens with
/// its `run-start`, which names the key the reader expects — the run, the
/// participant that kept the log, its role and its attempt; a shape made
/// without a key ([`Default`]) is never whole. Not asked, one run's whole
/// log under another's name gave a retry its files: it recopied one that
/// had landed and left out the one that had failed.
///
/// cr-jlr1-1: and its `run-start` is its writer's, as the header says
/// ([`RunStart::rebuilt_from_name`]): one recovery rebuilt from the file's
/// name names whatever the file is called, and one that does not say — a
/// blit's from before the field — is not known to be the writer's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogShape {
    expected: Option<LogKey>,
    /// log-not-its-own: an event was taken; and the event last taken is the
    /// log's own (see [`its_own`](Self::its_own)).
    seen: bool,
    own: bool,
    started: bool,
    next_seq: u64,
    summaries: u32,
    evidence: bool,
    ended: bool,
    broken: bool,
}

impl LogShape {
    /// cr-ecm43-2: the shape of the log `key` names.
    pub fn of(key: LogKey) -> Self {
        Self {
            expected: Some(key),
            ..Self::default()
        }
    }

    /// Take in the log's next event.
    pub fn take(&mut self, event: &Event) {
        let first = !self.seen;
        self.seen = true;
        // cr-jlr1-2: the log's own stream ends at its `run-end`; and an event
        // numbered at or before one already taken is no part of it — its
        // writer numbers on, never back: another stream, joined on with its
        // header lost. From either on, nothing in the log is its own.
        if self.ended || (!first && event.seq < self.next_seq) {
            self.own = false;
        }
        if self.ended || event.seq != self.next_seq {
            self.broken = true;
        }
        self.next_seq = event.seq.saturating_add(1);
        match &event.body {
            // cr-ecm43-2: first, once, and naming the log expected.
            // cr-jlr1-1: named by the log's writer, as the header says.
            EventBody::RunStart(start) => {
                let named = start.rebuilt_from_name == Some(false)
                    && self.expected.as_ref().is_some_and(|key| {
                        key.run_id == start.run_id
                            && key.participant == start.participant
                            && key.role == start.role
                            && key.attempt == start.attempt
                    });
                if self.started || !named {
                    self.broken = true;
                }
                // cr-jlr1-2: a second run-start, its own key or another's,
                // opens another stream: from it on, nothing is the log's own.
                self.own = first && named;
                self.started = true;
            }
            _ if !self.started => self.broken = true,
            EventBody::Summary(summary) => {
                self.summaries += 1;
                self.evidence = summary.all_events_logged;
            }
            EventBody::RunEnd { .. } => self.ended = true,
            EventBody::LogIncomplete { .. } => self.broken = true,
            // Between the summary and the end, nothing.
            _ if self.summaries > 0 => self.broken = true,
            _ => {}
        }
    }

    /// A line that is not an event: something was lost.
    pub fn lost(&mut self) {
        self.broken = true;
    }

    /// log-not-its-own: the event last taken is the log's own — the log's
    /// first event is its `run-start`, naming the key expected, its writer's
    /// (cr-jlr1-1) — and (cr-jlr1-2) it belongs to the stream that run-start
    /// opened, which ends at the log's `run-end`: nothing after the end, from
    /// a second `run-start` on, or from an event numbered back on is the
    /// log's own. A reader takes a log's events only while this holds: one
    /// that is another run's, or that does not say whose it is, gives it
    /// nothing, and nor does what follows a log's own end. Held only not to
    /// be whole, another run's log still gave a detached run its outcome, and
    /// a retry the files that run had failed; and a second log joined to a
    /// run's whole one ended the run as the second had ended.
    pub fn its_own(&self) -> bool {
        self.own
    }

    /// The log, read to its end, is whole.
    pub fn whole(&self) -> bool {
        self.started && !self.broken && self.summaries == 1 && self.evidence && self.ended
    }
}

/// Read a log line by line: a finished `.jsonl.gz`, a partial (running or
/// left by a crash) or an exported plain copy. Compression is detected from
/// the content, not the name. Blank lines are skipped.
pub fn open_log(path: &Path) -> io::Result<LogLines> {
    Ok(LogLines::new(decode(File::open(path)?)?))
}

/// A log's JSON lines from its bytes as stored — gzip-compressed or plain,
/// told apart by the content — for a caller that wants the lines as written
/// (`blit jobs log --json`) rather than parsed.
pub fn decode(reader: impl Read + Send + 'static) -> io::Result<Box<dyn BufRead + Send>> {
    let mut reader = BufReader::new(reader);
    let gzip = reader.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    Ok(if gzip {
        Box::new(BufReader::new(MultiGzDecoder::new(reader)))
    } else {
        Box::new(reader)
    })
}

/// The lines of a log; see [`open_log`].
///
/// The first line is the log's `run-start` header; a log that is not a blit
/// job log, or is a newer version than this build reads, yields an
/// `InvalidData` error instead of being misread (review cr-jl1a-2).
/// [`decode`] stays the way to see any log's lines as stored.
pub struct LogLines {
    reader: Box<dyn BufRead + Send>,
    buf: Vec<u8>,
    line: u64,
    done: bool,
    /// Whether the first line has been checked as the header.
    checked: bool,
}

impl LogLines {
    /// The lines of a log already [`decode`]d.
    pub fn new(reader: Box<dyn BufRead + Send>) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            line: 0,
            done: false,
            checked: false,
        }
    }
}

/// Check a log's first line: it must be the `run-start` header, of this
/// format and a version this build reads (reviews cr-jl1a-2, cr-jlfix1-1).
/// Read as untyped JSON, so a newer header's fields are never forced into
/// this version's shape. Anything else — another kind, a damaged or missing
/// first line, a file that is not a job log — is refused rather than read
/// as the current version; [`decode`] shows such a file's lines as stored.
/// (Recovery gives a log whose start was lost a header of its own.)
fn check_header(line: &[u8]) -> io::Result<()> {
    use serde_json::Value;
    let invalid = |message: String| Err(io::Error::new(io::ErrorKind::InvalidData, message));
    let not_a_log = || {
        invalid(
            "not a blit job log, or its first line is damaged \
             (`blit jobs log --json` shows its lines as stored)"
                .into(),
        )
    };
    let Ok(Value::Object(header)) = serde_json::from_slice::<Value>(line) else {
        return not_a_log();
    };
    if header.get("kind").and_then(Value::as_str) != Some("run-start") {
        return not_a_log();
    }
    let format = header.get("format").and_then(Value::as_str).unwrap_or("");
    if format != FORMAT {
        return invalid(format!("not a blit job log (format {format:?})"));
    }
    // Review cr-jlfix2-1: only versions this build knows, each parsed whole
    // as that version's `run-start`. Version 1 is the only one so far; when
    // VERSION moves past it, each older version gets its own arm (and its
    // migration).
    match header.get("version").and_then(Value::as_u64) {
        Some(1) => match serde_json::from_slice::<Event>(line) {
            Ok(Event {
                body: EventBody::RunStart(_),
                ..
            }) => Ok(()),
            _ => invalid(
                "the job log's run-start is incomplete or damaged \
                 (`blit jobs log --json` shows its lines as stored)"
                    .into(),
            ),
        },
        Some(version) if version > u64::from(VERSION) => invalid(format!(
            "this job log is version {version}; this blit reads versions up to {VERSION} \
             (`blit jobs log --json` shows it as stored)"
        )),
        Some(version) => invalid(format!(
            "this job log names version {version}, which no blit writes"
        )),
        None => invalid("the job log's run-start names no version".into()),
    }
}

impl Iterator for LogLines {
    type Item = io::Result<LogLine>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            self.buf.clear();
            match self.reader.read_until(b'\n', &mut self.buf) {
                Ok(0) => self.done = true,
                Ok(_) => {
                    self.line += 1;
                    let ended = self.buf.ends_with(b"\n");
                    let text = self.buf.trim_ascii();
                    if text.is_empty() {
                        continue;
                    }
                    if !self.checked {
                        self.checked = true;
                        if let Err(error) = check_header(text) {
                            self.done = true;
                            return Some(Err(error));
                        }
                    }
                    return Some(Ok(match serde_json::from_slice::<Event>(text) {
                        Ok(event) => LogLine::Event(event),
                        Err(_) => LogLine::Unreadable {
                            line: self.line,
                            torn: !ended,
                        },
                    }));
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            }
        }
        None
    }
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
    /// cr-ecm42-1: a log is whole only in its shape — every event in
    /// sequence, one summary holding the evidence, then the end, then
    /// nothing.
    #[test]
    fn a_log_is_whole_only_in_its_shape() {
        let event = |seq, body| Event {
            ts_ms: 1,
            seq,
            body,
        };
        let summary = |evidence| {
            EventBody::Summary(Summary {
                all_events_logged: evidence,
                ..Summary::default()
            })
        };
        let end = || EventBody::RunEnd {
            outcome: Outcome::Ok,
            detail: None,
        };
        let run = "7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a";
        let key = || LogKey::new(run, "m1", Role::Destination, 1).unwrap();
        let start_of = |run_id: &str, participant: &str, role, attempt| {
            EventBody::RunStart(Box::new(RunStart {
                format: FORMAT.into(),
                version: VERSION,
                run_id: run_id.into(),
                participant: participant.into(),
                role,
                attempt,
                host: String::new(),
                build: String::new(),
                run: RunInfo::default(),
                rebuilt_from_name: Some(false),
            }))
        };
        // The log's own start, as its writer writes it first.
        let note = || start_of(run, "m1", Role::Destination, 1);
        let line = || EventBody::Diagnostic {
            message: "a line".into(),
        };
        let read_as = |expected: LogShape, bodies: Vec<EventBody>| {
            let mut shape = expected;
            for (seq, body) in bodies.into_iter().enumerate() {
                shape.take(&event(seq as u64, body));
            }
            shape.whole()
        };
        let shape = |bodies: Vec<EventBody>| read_as(LogShape::of(key()), bodies);
        assert!(shape(vec![note(), summary(true), end()]));
        assert!(shape(vec![note(), line(), summary(true), end()]));
        // log-not-its-own: whose log it is, told by its first event alone.
        let owned = |bodies: Vec<EventBody>| {
            let mut shape = LogShape::of(key());
            for (seq, body) in bodies.into_iter().enumerate() {
                shape.take(&event(seq as u64, body));
            }
            shape.its_own()
        };
        assert!(owned(vec![note()]));
        assert!(owned(vec![note(), line(), summary(true), end()]));
        // cr-jlr1-2: the log's own stream ends where it ends: nothing after
        // its end is its own, nor anything from a second run-start on — its
        // own or another's — nor an event numbered back, nor anything after
        // one of those. Taken, a second log joined to a run's whole log ended
        // that run as the second had ended.
        assert!(
            !owned(vec![note(), line(), summary(true), end(), line()]),
            "after its end"
        );
        assert!(
            !owned(vec![note(), line(), summary(true), end(), note()]),
            "its own run-start again, after its end"
        );
        assert!(!owned(vec![note(), line(), note()]), "a second run-start");
        assert!(
            !owned(vec![note(), line(), note(), line()]),
            "nor after a second run-start"
        );
        let numbered = |seqs: &[u64]| {
            let mut shape = LogShape::of(key());
            for (n, seq) in seqs.iter().enumerate() {
                shape.take(&event(*seq, if n == 0 { note() } else { line() }));
            }
            shape.its_own()
        };
        assert!(numbered(&[0, 1, 2, 5, 6]), "a gap: its own events lost");
        assert!(!numbered(&[0, 1, 2, 2]), "an event numbered again");
        assert!(!numbered(&[0, 1, 2, 1, 2, 3, 4]), "numbered back, and on");
        assert!(!owned(vec![]), "nothing read yet");
        assert!(
            !owned(vec![start_of(
                "7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b",
                "m1",
                Role::Destination,
                1
            )]),
            "another run's"
        );
        assert!(
            !owned(vec![line(), note()]),
            "its run-start not its first event"
        );
        // cr-ecm43-2: the log the reader asked for, and no other.
        let other_run = "7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b";
        for (what, start) in [
            (
                "another run's",
                start_of(other_run, "m1", Role::Destination, 1),
            ),
            (
                "another participant's",
                start_of(run, "m2", Role::Destination, 1),
            ),
            ("another role's", start_of(run, "m1", Role::Source, 1)),
            (
                "another attempt's",
                start_of(run, "m1", Role::Destination, 2),
            ),
        ] {
            assert!(!shape(vec![start, summary(true), end()]), "{what} log");
        }
        assert!(
            !shape(vec![line(), summary(true), end()]),
            "no run-start first"
        );
        assert!(
            !shape(vec![line(), note(), summary(true), end()]),
            "the run-start after another event"
        );
        assert!(
            !shape(vec![note(), note(), summary(true), end()]),
            "a second run-start"
        );
        assert!(
            !read_as(LogShape::default(), vec![note(), summary(true), end()]),
            "a shape without the key it expects"
        );
        assert!(
            !shape(vec![note(), summary(true), end(), note()]),
            "after the end"
        );
        assert!(
            !shape(vec![note(), summary(true), summary(true), end()]),
            "two summaries"
        );
        assert!(
            !shape(vec![note(), summary(true), note(), end()]),
            "between the summary and the end"
        );
        assert!(
            !shape(vec![note(), summary(true), end(), end()]),
            "a second end"
        );
        assert!(
            !shape(vec![note(), end(), summary(true)]),
            "the summary after the end"
        );
        assert!(!shape(vec![note(), summary(false), end()]), "no evidence");
        assert!(!shape(vec![note(), end()]), "no summary");
        assert!(!shape(vec![note(), summary(true)]), "no end");
        let mut gap = LogShape::of(key());
        gap.take(&event(0, note()));
        gap.take(&event(2, summary(true)));
        gap.take(&event(3, end()));
        assert!(!gap.whole(), "a gap");
        let mut lost = LogShape::of(key());
        lost.take(&event(0, note()));
        lost.lost();
        lost.take(&event(1, summary(true)));
        lost.take(&event(2, end()));
        assert!(!lost.whole(), "a line lost");
    }

    use super::*;

    /// TREE_FIDELITY D9 (slice 4, mend 1): the one rule a run that reached
    /// its end is told by, as its exit status is: `ok` only when nothing
    /// failed and nothing was left not carried; else `failed`, with what
    /// happened — both, where both did.
    #[test]
    fn a_run_is_ok_only_when_everything_landed_and_was_carried() {
        let none = crate::not_carried::NotCarriedCounts::default();
        let mut left = crate::not_carried::NotCarriedCounts::default();
        left.add(crate::not_carried::NotCarriedKind::Link);
        left.add(crate::not_carried::NotCarriedKind::Fifo);
        assert_eq!(Outcome::of_an_ended_run(0, &none), (Outcome::Ok, None));
        assert_eq!(
            Outcome::of_an_ended_run(2, &none),
            (Outcome::Failed, Some("2 file(s) failed".to_string()))
        );
        assert_eq!(
            Outcome::of_an_ended_run(0, &left),
            (
                Outcome::Failed,
                Some("not carried: 2 (1 link, 1 FIFO)".to_string())
            )
        );
        assert_eq!(
            Outcome::of_an_ended_run(1, &left),
            (
                Outcome::Failed,
                Some("1 file(s) failed; not carried: 2 (1 link, 1 FIFO)".to_string())
            )
        );
    }
    use tempfile::TempDir;

    /// cr-jlr1-1: a `run-start` recovery rebuilt from a log's file name says
    /// so, and no reader takes the log for the run's own — nor one whose
    /// header does not say who wrote it. The reviewer's: another run's
    /// partial, its first line gone and every other line whole, put under a
    /// run's name; recovered, its rebuilt header named that run, the log
    /// read as the run's own and whole, and a retry was given its failures.
    #[test]
    fn a_start_rebuilt_from_the_logs_name_is_not_the_runs_own() {
        let dir = TempDir::new().unwrap();
        let ours =
            LogKey::new("5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a", "m1", Role::Initiator, 1).unwrap();
        let read = |path: &Path, key: &LogKey| {
            let mut shape = LogShape::of(key.clone());
            let mut owned = Vec::new();
            for line in open_log(path).unwrap() {
                match line.unwrap() {
                    LogLine::Event(event) => shape.take(&event),
                    LogLine::Unreadable { .. } => shape.lost(),
                }
                owned.push(shape.its_own());
            }
            (owned, shape.whole())
        };
        // Another run's log, whole: everything but its first line.
        let theirs =
            LogKey::new("5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b", "m1", Role::Initiator, 1).unwrap();
        let writer = LogWriter::start(dir.path(), theirs.clone(), info(), DEFAULT_KEEP);
        writer.record(EventBody::FileFailed {
            path: "landed.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(Summary {
            files_failed: 1,
            all_events_logged: true,
            ..Summary::default()
        }));
        let report = writer.finish(Outcome::Failed, None);
        let genuine = report.path.expect("a log");
        let (owned, whole) = read(&genuine, &theirs);
        assert!(
            owned.iter().all(|own| *own) && whole,
            "its own log is its own"
        );
        let mut text = String::new();
        decode(File::open(&genuine).unwrap())
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let headless: String = text
            .lines()
            .skip(1)
            .map(|line| format!("{line}\n"))
            .collect();
        let partial = dir
            .path()
            .join(format!("{}{PARTIAL_SUFFIX}", ours.file_stem()));
        fs::write(&partial, headless).unwrap();

        let recovery = recover(dir.path());
        assert_eq!(recovery.finished.len(), 1, "{:?}", recovery.problems);
        let recovered = &recovery.finished[0];
        let start = read_start(recovered).unwrap();
        assert_eq!(
            (start.run_id.as_str(), start.participant.as_str()),
            (ours.run_id(), ours.participant()),
            "named for the log's name"
        );
        assert_eq!(start.rebuilt_from_name, Some(true), "and saying so");
        let (owned, whole) = read(recovered, &ours);
        assert!(owned.iter().all(|own| !own), "not the run's own: {owned:?}");
        assert!(!whole, "nor whole");

        // A header that does not say who wrote it — a blit's from before the
        // field — is not known to be its writer's.
        let mut unsaid = serde_json::to_value(start_event()).unwrap();
        assert_eq!(unsaid["rebuilt_from_name"], serde_json::Value::Bool(false));
        unsaid.as_object_mut().unwrap().remove("rebuilt_from_name");
        let unsaid: Event = serde_json::from_value(unsaid).unwrap();
        let mut shape = LogShape::of(LogKey::new("r1", "m1", Role::Destination, 1).unwrap());
        shape.take(&unsaid);
        assert!(!shape.its_own(), "a header that does not say");
        let mut shape = LogShape::of(LogKey::new("r1", "m1", Role::Destination, 1).unwrap());
        shape.take(&start_event());
        assert!(shape.its_own(), "one its writer wrote");
    }

    /// cr-ecm34-6: whether a failure left its copy is written always —
    /// `false` too — so a log says it or says nothing; an event without
    /// the field (a log from before it) reads as unknown, never `false`.
    #[test]
    fn a_failures_left_in_place_is_written_always_and_absent_is_unknown() {
        let said = |left| EventBody::FileFailed {
            path: "a".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: left,
            directory: false,
        };
        let mut value = serde_json::to_value(said(Some(false))).unwrap();
        assert_eq!(value["left_in_place"], serde_json::Value::Bool(false));
        value.as_object_mut().unwrap().remove("left_in_place");
        match serde_json::from_value::<EventBody>(value).unwrap() {
            EventBody::FileFailed { left_in_place, .. } => assert_eq!(left_in_place, None),
            other => panic!("{other:?}"),
        }
    }

    fn key(run: &str) -> LogKey {
        LogKey::new(run, "m1", Role::Destination, 1).unwrap()
    }

    fn info() -> RunInfo {
        RunInfo {
            verb: "copy".into(),
            source: "/src".into(),
            destination: "host:/dst".into(),
            options: vec!["--retry".into()],
            job_id: None,
        }
    }

    fn copied(path: &str) -> EventBody {
        EventBody::FileCopied {
            path: path.into(),
            bytes: Some(3),
            raw: None,
        }
    }

    fn lines(path: &Path) -> Vec<LogLine> {
        open_log(path).unwrap().map(Result::unwrap).collect()
    }

    fn events(path: &Path) -> Vec<Event> {
        lines(path)
            .into_iter()
            .map(|line| match line {
                LogLine::Event(event) => event,
                other => panic!("unreadable line in {}: {other:?}", path.display()),
            })
            .collect()
    }

    fn bodies(events: &[Event]) -> Vec<EventBody> {
        events.iter().map(|event| event.body.clone()).collect()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn write_lines(path: &Path, events: &[Event], tail: &str) {
        let mut text = String::new();
        for event in events {
            text.push_str(&serde_json::to_string(event).unwrap());
            text.push('\n');
        }
        text.push_str(tail);
        fs::write(path, text).unwrap();
    }

    fn start_event() -> Event {
        event(
            0,
            EventBody::RunStart(Box::new(RunStart {
                format: FORMAT.into(),
                version: VERSION,
                run_id: "r1".into(),
                participant: "m1".into(),
                role: Role::Destination,
                attempt: 1,
                host: String::new(),
                build: String::new(),
                run: info(),
                rebuilt_from_name: Some(false),
            })),
        )
    }

    fn event(seq: u64, body: EventBody) -> Event {
        Event {
            ts_ms: 1_000 + seq,
            seq,
            body,
        }
    }

    fn set_mtime(path: &Path, secs: i64) {
        std::fs::set_times(
            path,
            std::fs::FileTimes::new().set_modified(crate::wire_metadata::system_time_of(secs)),
        )
        .unwrap();
    }

    fn start_tuned(dir: &Path, key: LogKey, tuning: Tuning) -> LogWriter {
        let home = LogHome {
            dir: dir.to_path_buf(),
            key,
            keep: DEFAULT_KEEP,
        };
        LogWriter::start_tuned(info(), move || Some(home), tuning)
    }

    /// JOB_LOGS jl-5: a log started before its place is known keeps, after
    /// its `run-start` and in order, everything recorded while the writer
    /// was still finding the place.
    #[test]
    fn a_deferred_log_keeps_what_was_recorded_before_its_place_was_known() {
        let dir = TempDir::new().unwrap();
        let (asked_tx, asked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let home = LogHome {
            dir: dir.path().to_path_buf(),
            key: key("r1"),
            keep: DEFAULT_KEEP,
        };
        let writer = LogWriter::start_deferred(info(), move || {
            asked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Some(home)
        });
        // The writer is inside its resolver: the place is not known yet.
        asked_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut recorded = vec![EventBody::Phase {
            name: "transfer".into(),
            state: PhaseState::Start,
        }];
        recorded.extend((0..20).map(|n| copied(&n.to_string())));
        for body in &recorded {
            writer.record(body.clone());
        }
        assert!(
            names(dir.path()).is_empty(),
            "nothing is written before the place is known"
        );
        release_tx.send(()).unwrap();
        // Finished on a thread of its own: a writer that lost what waited —
        // its finish among it — fails here instead of hanging.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || done_tx.send(writer.finish(Outcome::Ok, None)));
        let report = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the log finishes");

        assert!(report.complete, "{report:?}");
        let events = events(&report.path.unwrap());
        let EventBody::RunStart(start) = &events[0].body else {
            panic!("first event is {:?}", events[0].body);
        };
        assert_eq!((start.run_id.as_str(), &start.run), ("r1", &info()));
        assert_eq!(bodies(&events[1..events.len() - 1]), recorded);
        let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
        // `run-start` is stamped when the log started, not when its place
        // was found.
        assert!(events[0].ts_ms <= events[1].ts_ms);
    }

    /// JOB_LOGS jl-5: a log whose place cannot be found keeps nothing, says
    /// so — not as a failure — and never holds up the run.
    #[test]
    fn a_deferred_log_with_no_place_keeps_nothing_and_holds_up_nothing() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let tuning = Tuning {
                queue_depth: 4,
                ..Tuning::new()
            };
            let writer = LogWriter::start_tuned(info(), || None, tuning);
            // More events than the queue holds.
            for n in 0..100 {
                writer.record(copied(&n.to_string()));
            }
            done_tx.send(writer.finish(Outcome::Ok, None)).unwrap();
        });

        let report = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("recording into a log with no place must not block");
        assert_eq!(
            report,
            LogReport {
                no_place: true,
                ..LogReport::default()
            }
        );
    }

    #[test]
    fn a_finished_log_holds_every_event_in_order_compressed() {
        let dir = TempDir::new().unwrap();
        let writer = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        let recorded = vec![
            EventBody::Phase {
                name: "transfer".into(),
                state: PhaseState::Start,
            },
            copied("a"),
            EventBody::FileFailed {
                path: "b".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
            EventBody::FileDeleted {
                path: "c".into(),
                raw: None,
            },
            EventBody::Stall {
                idle_ms: 5_000,
                detail: "no bytes moved".into(),
            },
            EventBody::Diagnostic {
                message: "workers: 4".into(),
            },
            EventBody::Summary(Summary {
                files_copied: 1,
                files_deleted: 1,
                files_failed: 1,
                bytes_copied: 3,
                elapsed_ms: 10,
                all_events_logged: true,
                directories_made: 0,
                links_made: 0,
                not_carried: Default::default(),
            }),
            EventBody::Phase {
                name: "transfer".into(),
                state: PhaseState::End,
            },
        ];
        for body in &recorded {
            writer.record(body.clone());
        }
        let report = writer.finish(Outcome::Failed, Some("1 file failed".into()));

        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        assert_eq!(
            report,
            LogReport {
                path: Some(finished.clone()),
                complete: true,
                problem: None,
                no_place: false,
            }
        );
        assert_eq!(
            names(dir.path()),
            ["prune.lock", "r1.m1.destination.1.jsonl.gz"]
        );
        assert!(fs::read(&finished).unwrap().starts_with(&[0x1f, 0x8b]));

        let events = events(&finished);
        let seqs: Vec<u64> = events.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
        let EventBody::RunStart(start) = &events[0].body else {
            panic!("first event is {:?}", events[0].body);
        };
        assert_eq!(
            (
                start.format.as_str(),
                start.version,
                start.run_id.as_str(),
                start.participant.as_str(),
                start.role,
                start.attempt,
                &start.run
            ),
            (
                "blit-job-log",
                VERSION,
                "r1",
                "m1",
                Role::Destination,
                1,
                &info()
            )
        );
        assert_eq!(bodies(&events[1..events.len() - 1]), recorded);
        assert_eq!(
            events.last().unwrap().body,
            EventBody::RunEnd {
                outcome: Outcome::Failed,
                detail: Some("1 file failed".into()),
            }
        );
    }

    #[test]
    fn events_use_the_documented_wire_names() {
        let line = serde_json::to_string(&event(
            2,
            EventBody::FileFailed {
                path: "a".into(),
                reason: "r".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
        ))
        .unwrap();
        assert_eq!(
            line,
            r#"{"ts_ms":1002,"seq":2,"kind":"file-failed","path":"a","reason":"r","left_in_place":false}"#
        );
        let end = serde_json::to_string(&event(
            3,
            EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: None,
            },
        ))
        .unwrap();
        assert_eq!(
            end,
            r#"{"ts_ms":1003,"seq":3,"kind":"run-end","outcome":"interrupted"}"#
        );

        // A newer writer's kind, and a field this build does not know.
        let future: Event =
            serde_json::from_str(r#"{"ts_ms":1,"seq":0,"kind":"from-the-future","x":1}"#).unwrap();
        assert_eq!(future.body, EventBody::Unknown);
        let extra: Event = serde_json::from_str(
            r#"{"ts_ms":1,"seq":0,"kind":"file-deleted","path":"p","why":"x"}"#,
        )
        .unwrap();
        assert_eq!(
            extra.body,
            EventBody::FileDeleted {
                path: "p".into(),
                raw: None
            }
        );
    }

    /// TRANSFER_RULINGS T2 (a later retry): a failed file's place, as a log
    /// keeps it, reads back as the place it was — a name that is not text by
    /// its bytes; half an identity, or bytes that do not unescape, is no
    /// place (nothing known). An older reader takes the event for one of a
    /// newer writer.
    #[test]
    fn a_failed_files_place_reads_back_as_it_was() {
        use crate::claims::{EntryName, Place};
        for place in [
            Place::Empty,
            Place::Own(None),
            Place::Own(Some((3, u64::MAX))),
            Place::OtherName(EntryName::of("x.txt", None)),
            Place::OtherName(EntryName::of("caf\u{fffd}", Some(b"caf\xe9"))),
        ] {
            let kept = PlaceAtEnd::of(&place);
            let line = serde_json::to_string(&EventBody::FilePlace {
                path: "y.txt".into(),
                raw: None,
                place: kept.clone(),
            })
            .unwrap();
            let EventBody::FilePlace { place: read, .. } = serde_json::from_str(&line).unwrap()
            else {
                panic!("a file-place: {line}");
            };
            assert_eq!(read.place(), Some(place), "{line}");
        }
        assert_eq!(
            PlaceAtEnd::Own {
                device: Some(1),
                file: None
            }
            .place(),
            None
        );
        assert_eq!(
            PlaceAtEnd::OtherName {
                path: "x".into(),
                raw: Some("\\xZZ".into())
            }
            .place(),
            None
        );
    }

    #[test]
    fn a_newer_or_foreign_log_is_refused_not_misread() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("log.jsonl");
        let read_all = |header: &str| {
            fs::write(
                &path,
                format!(
                    "{header}\n{}\n",
                    serde_json::to_string(&event(1, copied("a"))).unwrap()
                ),
            )
            .unwrap();
            open_log(&path)
                .unwrap()
                .collect::<io::Result<Vec<LogLine>>>()
        };
        let newer = read_all(r#"{"ts_ms":1,"seq":0,"kind":"run-start","format":"blit-job-log","version":2,"shape":"new"}"#)
            .unwrap_err();
        assert_eq!(newer.kind(), io::ErrorKind::InvalidData);
        assert!(newer.to_string().contains("version 2"), "{newer}");
        let foreign =
            read_all(r#"{"ts_ms":1,"seq":0,"kind":"run-start","format":"other","version":1}"#)
                .unwrap_err();
        assert!(
            foreign.to_string().contains("not a blit job log"),
            "{foreign}"
        );
        // The current version reads; a log with no header — damaged, or
        // not a job log at all — is refused too (review cr-jlfix1-1).
        let current = serde_json::to_string(&start_event()).unwrap();
        assert_eq!(read_all(&current).unwrap().len(), 2);
        for headless in [
            r#"{"ts_ms":1,"seq":0,"ki"#,
            r#"{"ts_ms":1,"seq":0,"kind":"file-deleted","path":"p"}"#,
            "plain text",
        ] {
            let error = read_all(headless).unwrap_err();
            assert!(
                error.to_string().contains("not a blit job log"),
                "{headless}: {error}"
            );
        }
        // Review cr-jlfix2-1: a current-version header must be whole, and
        // version 0 never existed.
        let incomplete = read_all(
            r#"{"ts_ms":1,"seq":0,"kind":"run-start","format":"blit-job-log","version":1}"#,
        )
        .unwrap_err();
        assert!(
            incomplete.to_string().contains("incomplete or damaged"),
            "{incomplete}"
        );
        let zero = read_all(&current.replace(r#""version":1"#, r#""version":0"#)).unwrap_err();
        assert!(zero.to_string().contains("version 0"), "{zero}");
    }

    #[test]
    fn a_torn_last_line_is_tolerated() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("r1.m1.destination.1.partial.jsonl");
        write_lines(
            &path,
            &[start_event(), event(1, copied("a")), event(2, copied("b"))],
            r#"{"ts_ms":1003,"seq":3,"ki"#,
        );
        assert_eq!(
            lines(&path),
            [
                LogLine::Event(start_event()),
                LogLine::Event(event(1, copied("a"))),
                LogLine::Event(event(2, copied("b"))),
                LogLine::Unreadable {
                    line: 4,
                    torn: true
                },
            ]
        );
    }

    #[test]
    fn startup_finishes_an_orphaned_log_as_interrupted() {
        let dir = TempDir::new().unwrap();
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        write_lines(
            &partial,
            &[start_event(), event(1, copied("a")), event(2, copied("b"))],
            r#"{"ts_ms":1003,"se"#,
        );
        set_mtime(&partial, 1_000_000);

        let recovery = recover(dir.path());

        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        assert_eq!(
            recovery,
            Recovery {
                finished: vec![finished.clone()],
                live: 0,
                problems: vec![],
            }
        );
        assert_eq!(names(dir.path()), ["r1.m1.destination.1.jsonl.gz"]);
        let read = lines(&finished);
        assert_eq!(
            read[..3],
            [
                LogLine::Event(start_event()),
                LogLine::Event(event(1, copied("a"))),
                LogLine::Event(event(2, copied("b"))),
            ]
        );
        // The torn fragment was ended, so it is now an unreadable line in
        // the middle rather than glued to the closing event.
        assert_eq!(
            read[3],
            LogLine::Unreadable {
                line: 4,
                torn: false
            }
        );
        let LogLine::Event(end) = &read[4] else {
            panic!("expected run-end, got {:?}", read[4]);
        };
        assert_eq!(end.seq, 3);
        assert_eq!(
            end.body,
            EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: Some(RECOVERED_NOTE.into()),
            }
        );
        assert_eq!(read.len(), 5);
        // Ordered for pruning by when the run wrote, not by the recovery.
        assert_eq!(
            fs::metadata(&finished).unwrap().modified().unwrap(),
            crate::wire_metadata::system_time_of(1_000_000)
        );
    }

    #[test]
    fn startup_keeps_a_run_end_already_written() {
        // The crash came while the log was being compressed.
        let dir = TempDir::new().unwrap();
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        let written = [
            start_event(),
            event(1, copied("a")),
            event(
                2,
                EventBody::RunEnd {
                    outcome: Outcome::Ok,
                    detail: None,
                },
            ),
        ];
        write_lines(&partial, &written, "");
        fs::write(dir.path().join("r1.m1.destination.1.jsonl.gz.tmp"), b"half").unwrap();

        let recovery = recover(dir.path());

        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        assert_eq!(recovery.finished, std::slice::from_ref(&finished));
        assert_eq!(names(dir.path()), ["r1.m1.destination.1.jsonl.gz"]);
        assert_eq!(events(&finished), written);
    }

    /// Review cr-jlfix1-1: a log whose start was lost (a crash before its
    /// first sync) is still finished, with a `run-start` rebuilt from its
    /// name at the front, so it reads like any other — and says so.
    #[test]
    fn startup_rebuilds_a_lost_start() {
        let dir = TempDir::new().unwrap();
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        // The header itself was torn; two events made it to disk.
        write_lines(
            &partial,
            &[event(1, copied("a")), event(2, copied("b"))],
            "",
        );
        set_mtime(&partial, 2_000_000);

        let recovery = recover(dir.path());

        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        assert_eq!(recovery.finished, std::slice::from_ref(&finished));
        let read = events(&finished);
        let EventBody::RunStart(start) = &read[0].body else {
            panic!("first event: {:?}", read[0]);
        };
        assert_eq!(
            (
                start.run_id.as_str(),
                start.participant.as_str(),
                start.role,
                start.attempt,
                start.run.verb.as_str()
            ),
            ("r1", "m1", Role::Destination, 1, "unknown")
        );
        assert_eq!(read[0].ts_ms, 2_000_000_000);
        assert_eq!(bodies(&read[1..3]), [copied("a"), copied("b")]);
        assert_eq!(
            read[3].body,
            EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: Some(format!("{RECOVERED_NOTE}{LOST_START_NOTE}")),
            }
        );
        assert_eq!(read.len(), 4);
    }

    /// Review cr-jlfix2-2: an empty partial (killed before its first line
    /// reached disk) recovers as a rebuilt header and a run-end, numbered 0
    /// and 1.
    #[test]
    fn startup_numbers_an_empty_logs_lines_in_order() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("r1.m1.destination.1.partial.jsonl"), b"").unwrap();

        recover(dir.path());

        let read = events(&dir.path().join("r1.m1.destination.1.jsonl.gz"));
        assert!(matches!(read[0].body, EventBody::RunStart(_)));
        assert!(matches!(read[1].body, EventBody::RunEnd { .. }));
        assert_eq!(
            read.iter().map(|event| event.seq).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn startup_leaves_a_finished_log_whose_partial_was_not_removed() {
        let dir = TempDir::new().unwrap();
        let writer = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        writer.record(copied("a"));
        let finished = writer.finish(Outcome::Ok, None).path.unwrap();
        let before = fs::read(&finished).unwrap();
        // The crash came after the rename, before the partial was removed.
        fs::write(
            dir.path().join("r1.m1.destination.1.partial.jsonl"),
            b"stale\n",
        )
        .unwrap();

        let recovery = recover(dir.path());

        assert_eq!(recovery, Recovery::default());
        assert_eq!(
            names(dir.path()),
            ["prune.lock", "r1.m1.destination.1.jsonl.gz"]
        );
        assert_eq!(fs::read(&finished).unwrap(), before);
    }

    #[test]
    fn startup_leaves_a_running_log_alone() {
        let dir = TempDir::new().unwrap();
        let writer = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        wait_for("the partial", || partial.exists());

        let recovery = recover(dir.path());

        assert_eq!(
            recovery,
            Recovery {
                finished: vec![],
                live: 1,
                problems: vec![],
            }
        );
        assert!(partial.exists());
        writer.record(copied("a"));
        let report = writer.finish(Outcome::Ok, None);
        assert!(report.complete, "{report:?}");
        let events = events(&report.path.unwrap());
        assert_eq!(bodies(&events[1..2]), [copied("a")]);
        assert_eq!(
            events.last().unwrap().body,
            EventBody::RunEnd {
                outcome: Outcome::Ok,
                detail: None,
            }
        );
    }

    #[test]
    fn pruning_keeps_the_newest_finished_logs_and_nothing_else_is_touched() {
        let dir = TempDir::new().unwrap();
        for (run, secs) in [
            ("r0", 100),
            ("r1", 200),
            ("r2", 300),
            ("r3", 400),
            ("r4", 500),
        ] {
            let path = dir.path().join(format!("{run}.m1.source.1.jsonl.gz"));
            fs::write(&path, b"x").unwrap();
            set_mtime(&path, secs);
        }
        for other in [
            "old.m1.source.1.partial.jsonl",
            "old.m1.source.1.jsonl.gz.tmp",
            "old.m1.source.1.lock",
            "not-a-log.jsonl.gz",
            "notes.txt",
        ] {
            let path = dir.path().join(other);
            fs::write(&path, b"x").unwrap();
            set_mtime(&path, 1);
        }

        let mut removed = prune(dir.path(), 3).unwrap();
        removed.sort();

        assert_eq!(
            removed,
            [
                dir.path().join("r0.m1.source.1.jsonl.gz"),
                dir.path().join("r1.m1.source.1.jsonl.gz"),
            ]
        );
        assert_eq!(
            names(dir.path()),
            [
                "not-a-log.jsonl.gz",
                "notes.txt",
                "old.m1.source.1.jsonl.gz.tmp",
                "old.m1.source.1.lock",
                "old.m1.source.1.partial.jsonl",
                "prune.lock",
                "r2.m1.source.1.jsonl.gz",
                "r3.m1.source.1.jsonl.gz",
                "r4.m1.source.1.jsonl.gz",
            ]
        );
    }

    #[test]
    fn finishing_a_run_prunes_the_folder() {
        let dir = TempDir::new().unwrap();
        for (run, secs) in [("old0", 100), ("old1", 200), ("old2", 300)] {
            let path = dir.path().join(format!("{run}.m1.source.1.jsonl.gz"));
            fs::write(&path, b"x").unwrap();
            set_mtime(&path, secs);
        }

        let report = LogWriter::start(dir.path(), key("new"), info(), 2).finish(Outcome::Ok, None);

        assert!(report.complete, "{report:?}");
        assert_eq!(
            names(dir.path()),
            [
                "new.m1.destination.1.jsonl.gz",
                "old2.m1.source.1.jsonl.gz",
                "prune.lock",
            ]
        );
    }

    #[test]
    fn an_unusable_log_folder_does_not_hold_up_the_run() {
        let dir = TempDir::new().unwrap();
        let blocker = dir.path().join("a-file");
        fs::write(&blocker, b"x").unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let writer = LogWriter::start(&blocker.join("logs"), key("r1"), info(), DEFAULT_KEEP);
            // More events than the queue holds: a dead log must not make the
            // run wait.
            for n in 0..(QUEUE_DEPTH * 3) {
                writer.record(copied(&n.to_string()));
            }
            done_tx.send(writer.finish(Outcome::Ok, None)).unwrap();
        });

        let report = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("recording into an unusable folder must not block");

        assert_eq!(report.path, None);
        assert!(!report.complete);
        let problem = report.problem.unwrap();
        assert!(
            problem.starts_with("could not start the log in "),
            "{problem}"
        );
    }

    #[test]
    fn a_failed_write_stops_the_log_and_marks_it() {
        let dir = TempDir::new().unwrap();
        let tuning = Tuning {
            fail_at_seq: Some(3),
            ..Tuning::new()
        };
        let writer = start_tuned(dir.path(), key("r1"), tuning);
        for n in 0..10 {
            writer.record(copied(&n.to_string()));
        }
        let report = writer.finish(Outcome::Ok, None);

        assert!(!report.complete);
        assert_eq!(
            report.problem.as_deref(),
            Some("could not write the log: injected write failure")
        );
        let read = lines(&report.path.unwrap());
        let event_at = |index: usize| match &read[index] {
            LogLine::Event(event) => event.clone(),
            other => panic!("line {index} is {other:?}"),
        };
        assert_eq!(read.len(), 5, "{read:?}");
        assert_eq!(
            [event_at(1).body, event_at(2).body],
            [copied("0"), copied("1")]
        );
        // The half-written line was ended, so it is one damaged line rather
        // than glued to the marker.
        assert_eq!(
            read[3],
            LogLine::Unreadable {
                line: 4,
                torn: false
            }
        );
        // The marker takes the failed write's place, and nothing follows it —
        // not even run-end, which would make the log look whole.
        let marker = event_at(4);
        assert_eq!(marker.seq, 3);
        assert_eq!(
            marker.body,
            EventBody::LogIncomplete {
                reason: "could not write the log: injected write failure".into(),
            }
        );
    }

    #[test]
    fn a_leftover_partial_is_never_appended_to_or_replaced() {
        let dir = TempDir::new().unwrap();
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        fs::write(&partial, b"an earlier writer's record\n").unwrap();

        let report =
            LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP).finish(Outcome::Ok, None);

        assert!(!report.complete);
        assert_eq!(report.path, None);
        assert_eq!(fs::read(&partial).unwrap(), b"an earlier writer's record\n");
    }

    #[test]
    fn a_full_queue_makes_the_producer_wait_instead_of_dropping() {
        let dir = TempDir::new().unwrap();
        let (gate_tx, gate_rx) = flume::bounded(1);
        let tuning = Tuning {
            queue_depth: 4,
            start_gate: Some(gate_rx),
            ..Tuning::new()
        };
        let writer = start_tuned(dir.path(), key("r1"), tuning);
        let sender = writer.sender();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for n in 0..20 {
                sender.record(copied(&n.to_string()));
            }
            done_tx.send(()).unwrap();
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the producer finished while the writer was held: events were dropped"
        );
        gate_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let report = writer.finish(Outcome::Ok, None);

        let events = events(&report.path.unwrap());
        let recorded: Vec<EventBody> = (0..20).map(|n| copied(&n.to_string())).collect();
        assert_eq!(bodies(&events[1..21]), recorded);
        assert_eq!(events.len(), 22);
    }

    #[test]
    fn a_phase_change_reaches_the_partial_at_once() {
        let dir = TempDir::new().unwrap();
        let tuning = Tuning {
            sync_interval: IDLE_WAIT,
            ..Tuning::new()
        };
        let writer = start_tuned(dir.path(), key("r1"), tuning);
        writer.record(EventBody::Phase {
            name: "scan".into(),
            state: PhaseState::Start,
        });
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        wait_for("the phase line", || {
            fs::read_to_string(&partial).is_ok_and(|text| text.contains(r#""kind":"phase""#))
        });
        assert!(writer.finish(Outcome::Ok, None).complete);
    }

    #[test]
    fn a_quiet_event_reaches_the_partial_within_the_sync_interval() {
        let dir = TempDir::new().unwrap();
        let tuning = Tuning {
            sync_interval: Duration::from_millis(50),
            ..Tuning::new()
        };
        let writer = start_tuned(dir.path(), key("r1"), tuning);
        writer.record(copied("quiet"));
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        wait_for("the copied line", || {
            fs::read_to_string(&partial).is_ok_and(|text| text.contains("quiet"))
        });
        assert!(writer.finish(Outcome::Ok, None).complete);
    }

    #[test]
    fn a_log_dropped_without_finishing_closes_as_interrupted() {
        let dir = TempDir::new().unwrap();
        let writer = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        writer.record(copied("a"));
        drop(writer);

        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        wait_for("the finished log", || finished.exists());
        let events = events(&finished);
        assert_eq!(bodies(&events[1..2]), [copied("a")]);
        assert_eq!(
            events.last().unwrap().body,
            EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: Some(UNCLOSED_NOTE.into()),
            }
        );
    }

    #[tokio::test]
    async fn async_producers_record_in_order() {
        let dir = TempDir::new().unwrap();
        let tuning = Tuning {
            queue_depth: 8,
            ..Tuning::new()
        };
        let writer = start_tuned(dir.path(), key("r1"), tuning);
        for n in 0..100 {
            writer.record_async(copied(&n.to_string())).await;
        }
        let report = tokio::task::spawn_blocking(move || writer.finish(Outcome::Ok, None))
            .await
            .unwrap();

        let events = events(&report.path.unwrap());
        let recorded: Vec<EventBody> = (0..100).map(|n| copied(&n.to_string())).collect();
        assert_eq!(bodies(&events[1..101]), recorded);
    }

    #[test]
    fn a_second_writer_for_the_same_log_does_not_touch_the_first() {
        let dir = TempDir::new().unwrap();
        let first = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        wait_for("the first partial", || partial.exists());
        first.record(copied("first"));

        let second = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        second.record(copied("second"));
        let second = second.finish(Outcome::Ok, None);
        assert!(!second.complete);
        assert_eq!(second.path, None);
        assert!(
            second
                .problem
                .as_deref()
                .unwrap()
                .contains("another writer has this log open"),
            "{second:?}"
        );

        let first = first.finish(Outcome::Ok, None);
        assert!(first.complete, "{first:?}");
        let events = events(&first.path.unwrap());
        assert_eq!(bodies(&events[1..events.len() - 1]), [copied("first")]);
    }

    #[test]
    fn a_finished_log_is_never_overwritten() {
        let dir = TempDir::new().unwrap();
        let first = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP)
            .finish(Outcome::Ok, None)
            .path
            .unwrap();
        let before = fs::read(&first).unwrap();

        let again =
            LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP).finish(Outcome::Ok, None);

        assert!(!again.complete);
        assert_eq!(fs::read(&first).unwrap(), before);
        assert_eq!(
            names(dir.path()),
            ["prune.lock", "r1.m1.destination.1.jsonl.gz"]
        );
    }

    #[test]
    fn log_keys_name_files_safely() {
        for bad in ["", "a/b", "..", "a.b", "A", "a b", &"x".repeat(65)] {
            assert!(LogKey::new(bad, "m1", Role::Source, 1).is_err(), "{bad:?}");
            assert!(LogKey::new("r1", bad, Role::Source, 1).is_err(), "{bad:?}");
        }
        let key = LogKey::new("0f3a-9c", "m_1", Role::Initiator, 12).unwrap();
        assert_eq!(key.file_stem(), "0f3a-9c.m_1.initiator.12");
        assert_eq!(LogKey::from_file_stem(&key.file_stem()), Some(key));
        for bad in [
            "r1.m1.source",
            "r1.m1.source.1.x",
            "r1.m1.source.01",
            "r1.m1.source.+1",
            "r1.m1.owner.1",
            "R1.m1.source.1",
        ] {
            assert_eq!(LogKey::from_file_stem(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_runs_logs_are_found_by_role_and_shown_once() {
        let dir = TempDir::new().unwrap();
        for name in [
            "r1.m1.source.1.jsonl.gz",
            "r1.m1.destination.1.partial.jsonl",
            // Finished, but its partial was not yet removed.
            "r1.m1.destination.2.jsonl.gz",
            "r1.m1.destination.2.partial.jsonl",
            "r2.m1.source.1.jsonl.gz",
            "r1.m1.source.1.lock",
            "notes.txt",
        ] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        let found = |role| {
            logs_for_run(dir.path(), "r1", role)
                .unwrap()
                .into_iter()
                .map(|log| {
                    (
                        log.path.file_name().unwrap().to_string_lossy().into_owned(),
                        log.finished,
                    )
                })
                .collect::<Vec<_>>()
        };
        let owned = |list: &[(&str, bool)]| {
            list.iter()
                .map(|(name, finished)| (name.to_string(), *finished))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            found(None),
            owned(&[
                ("r1.m1.destination.1.partial.jsonl", false),
                ("r1.m1.destination.2.jsonl.gz", true),
                ("r1.m1.source.1.jsonl.gz", true),
            ])
        );
        assert_eq!(
            found(Some(Role::Source)),
            owned(&[("r1.m1.source.1.jsonl.gz", true)])
        );
        assert_eq!(found(Some(Role::Initiator)), owned(&[]));
        assert!(logs_for_run(dir.path(), "../r1", None).is_err());
        assert_eq!(
            logs_for_run(&dir.path().join("missing"), "r1", None).unwrap(),
            []
        );
    }

    #[test]
    fn a_log_reads_the_same_compressed_or_plain() {
        let dir = TempDir::new().unwrap();
        let writer = LogWriter::start(dir.path(), key("r1"), info(), DEFAULT_KEEP);
        writer.record(copied("a"));
        let finished = writer.finish(Outcome::Ok, None).path.unwrap();
        let mut plain = String::new();
        decode(File::open(&finished).unwrap())
            .unwrap()
            .read_to_string(&mut plain)
            .unwrap();
        let exported = dir.path().join("exported.jsonl");
        fs::write(&exported, &plain).unwrap();

        assert!(plain
            .lines()
            .nth(1)
            .unwrap()
            .contains(r#""kind":"file-copied""#));
        assert_eq!(events(&exported), events(&finished));
    }

    #[test]
    fn events_read_as_text() {
        let text = |body| {
            let line = text_line(&event(0, body));
            // The time zone is the reader's; only the part after the time
            // is fixed.
            line.split_once("  ").unwrap().1.to_string()
        };
        assert_eq!(text(copied("a/b")), "copied   a/b (3 B)");
        assert_eq!(
            text(EventBody::FileCopied {
                path: "a/b".into(),
                bytes: None,
                raw: None,
            }),
            "copied   a/b"
        );
        assert_eq!(
            text(EventBody::FileSent {
                path: "s".into(),
                raw: None
            }),
            "sent     s"
        );
        // A name that is not valid UTF-8 shows its exact bytes, escaped.
        assert_eq!(
            text(EventBody::FileFailed {
                path: "caf\u{fffd}".into(),
                reason: "denied".into(),
                raw: Some("caf\\xe9".into()),
                left_in_place: Some(false),
                directory: false,
            }),
            "FAILED   caf\\xe9: denied"
        );
        assert_eq!(
            text(EventBody::FileFailed {
                path: "c".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            }),
            "FAILED   c: denied"
        );
        assert_eq!(
            text(EventBody::Summary(Summary {
                files_copied: 2,
                files_deleted: 1,
                files_failed: 0,
                bytes_copied: 2048,
                elapsed_ms: 1500,
                all_events_logged: true,
                directories_made: 0,
                links_made: 0,
                not_carried: Default::default(),
            })),
            "summary  2 copied (2.00 KiB), 1 deleted, 0 failed, in 1.5s"
        );
        assert_eq!(
            text(EventBody::RunEnd {
                outcome: Outcome::Interrupted,
                detail: Some("why".into())
            }),
            "end      interrupted: why"
        );
        assert!(text_line(&event(0, EventBody::Unknown)).contains("newer blit"));
        // Review cr-jlfix2-3, names-raw-on-terminal: a UTF-8 name that reads
        // like the escape of a name that is not text is told apart from it.
        assert_eq!(shown_name("caf\\xe9", None), "caf\\\\xe9");
        assert_eq!(shown_name("caf\u{fffd}", Some("caf\\xe9")), "caf\\xe9");
        assert_eq!(shown_name("raw:x", None), "raw:x");
        assert_eq!(shown_name("plain", None), "plain");
    }

    #[test]
    fn run_ids_are_fresh_and_name_logs() {
        let first = new_run_id().unwrap();
        let second = new_run_id().unwrap();
        assert_ne!(first, second);
        assert_eq!(first.len(), 32);
        assert!(valid_id(&first));
    }

    #[test]
    fn the_machine_id_is_made_once_and_kept() {
        let dir = TempDir::new().unwrap();
        let first = machine_id(&dir.path().join("cfg")).unwrap();
        assert_eq!(first.len(), 32);
        assert!(LogKey::new("r1", first.clone(), Role::Source, 1).is_ok());
        assert_eq!(machine_id(&dir.path().join("cfg")).unwrap(), first);
        assert_ne!(machine_id(&dir.path().join("other")).unwrap(), first);

        fs::write(dir.path().join("cfg").join("machine-id"), "../evil\n").unwrap();
        let error = machine_id(&dir.path().join("cfg")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    /// cr-ecm3-6: the machine ID read while another process is still
    /// writing it. Two commands first using one settings folder at the
    /// same moment: one creates the file, the other reads it before the
    /// ID is in it. An empty file, or one whose line is not finished, is
    /// read again until the ID is there; it used to be refused as a file
    /// that "does not hold a machine ID", and that command ran unlogged.
    #[test]
    fn a_machine_id_still_being_written_is_waited_for() {
        let id = "0123456789abcdef0123456789abcdef";
        for first_write in ["", "0123456789abcdef"] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("machine-id");
            fs::write(&path, first_write).unwrap();
            let writer = {
                let path = path.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(MACHINE_ID_WAIT * 5);
                    fs::write(&path, format!("{id}\n")).unwrap();
                })
            };
            assert_eq!(
                machine_id(dir.path()).unwrap(),
                id,
                "read while it held {first_write:?}"
            );
            writer.join().unwrap();
        }
        // A finished line that is no ID is refused at once, not waited on.
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("machine-id"), "not an id\n").unwrap();
        let asked = std::time::Instant::now();
        assert_eq!(
            machine_id(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(asked.elapsed() < MACHINE_ID_WAIT * MACHINE_ID_READS / 2);
        // A whole ID with no line ending is read at once.
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("machine-id"), id).unwrap();
        let asked = std::time::Instant::now();
        assert_eq!(machine_id(dir.path()).unwrap(), id);
        assert!(asked.elapsed() < MACHINE_ID_WAIT * MACHINE_ID_READS / 2);
        // A file left empty for good is refused, after the wait.
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("machine-id"), "").unwrap();
        assert_eq!(
            machine_id(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // cr-ecm4-5: and so is one left UNFINISHED for good. Half an ID
        // passes for an ID by its characters; it was returned when the
        // wait ran out, a job was saved under it, and when the writer
        // finished, the same machine refused that job as another's.
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("machine-id"), "0123456789abcdef").unwrap();
        let asked = std::time::Instant::now();
        let error = machine_id(dir.path()).unwrap_err();
        assert!(asked.elapsed() >= MACHINE_ID_WAIT * MACHINE_ID_READS);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("never finished being written"),
            "{error}"
        );
    }

    thread_local! {
        /// What [`a_new_file_exists_and_is_empty`] does on this thread.
        static AT_THAT_MOMENT: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The moment a file `write_new` has created holds nothing yet.
    pub(super) fn a_new_file_exists_and_is_empty() {
        AT_THAT_MOMENT.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook();
            }
        });
    }

    /// cr-ecm4-5: the machine ID is published WHOLE. At the moment the
    /// file being written exists and is still empty, the name `machine-id`
    /// does not exist — only a draft beside it — so no reader, however it
    /// is timed, finds the ID missing or half there. Afterwards the name
    /// holds the whole line and the draft is gone. A name another process
    /// took first is left as it is.
    #[test]
    fn the_machine_id_file_never_exists_without_the_whole_id() {
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("cfg");
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        {
            let (folder, seen) = (folder.clone(), seen.clone());
            AT_THAT_MOMENT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let mut names: Vec<String> = fs::read_dir(&folder)
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect();
                    names.sort();
                    seen.borrow_mut().push(names);
                }));
            });
        }
        let id = machine_id(&folder);
        AT_THAT_MOMENT.with(|hook| *hook.borrow_mut() = None);
        let id = id.unwrap();

        let seen = seen.borrow();
        assert_eq!(seen.len(), 1, "one file is written: {seen:?}");
        assert_eq!(seen[0].len(), 1, "{seen:?}");
        assert!(
            seen[0][0].starts_with("machine-id.") && seen[0][0].ends_with(".tmp"),
            "while the ID is not yet written, only a draft exists: {seen:?}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("machine-id")).unwrap(),
            format!("{id}\n")
        );
        let left: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["machine-id"], "the draft is gone");

        // Published by another process first: theirs stands, untouched.
        let theirs = "ffffffffffffffffffffffffffffffff";
        let taken = dir.path().join("taken");
        fs::create_dir_all(&taken).unwrap();
        fs::write(taken.join("machine-id"), format!("{theirs}\n")).unwrap();
        publish_machine_id(&taken, &taken.join("machine-id"), &id).unwrap();
        assert_eq!(
            fs::read_to_string(taken.join("machine-id")).unwrap(),
            format!("{theirs}\n")
        );
        assert_eq!(fs::read_dir(&taken).unwrap().count(), 1, "no draft left");
    }

    /// cr-ecm3-6: many first users of one settings folder at once all get
    /// the one ID the first of them made.
    #[test]
    fn first_users_of_one_folder_at_once_all_read_the_same_machine_id() {
        for _ in 0..20 {
            let dir = TempDir::new().unwrap();
            let folder = dir.path().join("cfg");
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    let (folder, start) = (folder.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        machine_id(&folder)
                    })
                })
                .collect();
            let ids: Vec<String> = readers
                .into_iter()
                .map(|reader| reader.join().unwrap().expect("a machine ID"))
                .collect();
            assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
        }
    }

    #[test]
    fn find_log_prefers_the_finished_log() {
        let dir = TempDir::new().unwrap();
        let key = key("r1");
        let found = |dir: &Path| find_log(dir, &key).map(|log| (log.path, log.finished));
        assert_eq!(found(dir.path()), None);
        let partial = dir.path().join("r1.m1.destination.1.partial.jsonl");
        fs::write(&partial, b"").unwrap();
        assert_eq!(found(dir.path()), Some((partial, false)));
        let finished = dir.path().join("r1.m1.destination.1.jsonl.gz");
        fs::write(&finished, b"").unwrap();
        assert_eq!(found(dir.path()), Some((finished, true)));
    }
}
