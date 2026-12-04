//! One run's log as the parts of a run see it (JOB_LOGS jl-1b, jl-2).
//!
//! The adapter between a transfer and its [`crate::job_log`] file, shared by
//! the daemon (one log per job and role) and the CLI (the initiator's log of
//! a whole command). It is made when the run begins and owned by whatever
//! outlives the transfer itself; started once the run's role is known; fed
//! by the transfer's bounded audit lane (review cr-jl1b-2) and by direct
//! notes; and closed with the run's summary. Closing names the failed files
//! the summary lists that were never seen live, ends the open phase, records
//! the diagnostics and the summary, then `run-end`, and finishes the file.
//!
//! JOB_LOGS jl-5 (FAST): a log can start before its place is known
//! ([`RunLog::start_with`]) — the place is found on the log's own thread
//! while the run goes — and closing comes in two halves
//! ([`RunLog::prepare_close`], then [`ClosingLog::finish`]), so a caller can
//! finish the file alongside other closing work.

use crate::display::format_bytes;
use crate::generated::TransferSummary;
use crate::job_log::{
    EventBody, LogHome, LogKey, LogReport, LogSender, LogWriter, Outcome, PhaseState, Role,
    RunInfo, RunTag, Summary,
};
use crate::remote::transfer::progress::{audit_lane, AuditSender, PlannedTotals, AUDIT_LANE_DEPTH};
use crate::remote::transfer::sink::FileFailure;
use crate::remote::transfer::ProgressEvent;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The reason a failed file the summary names gets when the summary's capped
/// list kept none for it and it was never seen live.
pub const NO_REASON_REPORTED: &str = "failed (the transfer's report kept no reason)";

/// How long closing a log waits for its audit lane to drain.
const RELAY_DRAIN_LIMIT: Duration = Duration::from_secs(30);
/// Why a log whose relay was cut at the close is incomplete (log-relay-cut).
const RELAY_CUT: &str = "the transfer still held its log lane open when the run ended; events it \
                         had not handed over are missing";

/// Why a log is incomplete when it was handed events before it was started
/// (log-events-before-start; cr-jlr1-4: by a lane or recorded directly).
const EVENTS_BEFORE_START: &str = "the run reported events before its log was started; they are \
                                   missing";

/// Where a machine keeps its logs, and whose they are.
#[derive(Clone, Debug)]
pub struct LogPlace {
    pub dir: PathBuf,
    /// This machine's ID ([`crate::job_log::machine_id`]).
    pub participant: String,
    /// Prune to the newest this many finished logs.
    pub keep: usize,
    /// Woken whenever a log here finishes (the daemon's `GetJobLog`
    /// `wait_finished`).
    pub finished: Option<Arc<tokio::sync::Notify>>,
}

impl LogPlace {
    /// Start the log of run `run_id`'s session `attempt` in `role`. `None`,
    /// with a warning, only when the ID cannot name a log; a log never stops
    /// a run.
    pub fn start(&self, run_id: &str, attempt: u32, role: Role, run: RunInfo) -> Option<LogWriter> {
        match LogKey::new(run_id, self.participant.clone(), role, attempt) {
            Ok(key) => Some(LogWriter::start(&self.dir, key, run, self.keep)),
            Err(error) => {
                log::warn!("run {run_id}: not logged: {error:#}");
                None
            }
        }
    }
}

/// A run's closing account, whatever route it took.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunTotals {
    pub files_copied: u64,
    /// TREE_FIDELITY D9 (slice 3): the directories the destination made.
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the destination made.
    pub links_made: u64,
    pub files_deleted: u64,
    pub files_failed: u64,
    pub bytes_copied: u64,
    pub files_resumed: u64,
    /// Whether the payload rode the in-stream carrier; `None` where the
    /// question does not arise (a local run).
    pub in_stream_carrier: Option<bool>,
    /// The failed files by name; exact unless `failed_paths_truncated`.
    pub failed_paths: Vec<String>,
    /// cr-ecm34-5: the exact bytes of each of `failed_paths` whose name is
    /// not text, at its place in that list, and nothing at the place of one
    /// that is — one entry for every path, so a failure past the summary's
    /// reason cap is still named by its own bytes.
    pub failed_paths_raw: Vec<Vec<u8>>,
    pub failed_paths_truncated: bool,
    /// As many failed files as the report kept, each with its reason and
    /// — when its name is not its text — its own bytes (review
    /// cr-jl3afix1-1).
    pub failures: Vec<FileFailure>,
    /// The failed files whose write left this run's own incomplete copy at
    /// the destination, and whether that list is whole (review cr-jl4-1:
    /// an `--ignore-existing` retry must not skip them as existing).
    pub left_in_place: Vec<String>,
    pub left_in_place_truncated: bool,
    /// The same for names that are not UTF-8, by their exact bytes (review
    /// cr-jl4fix2-1).
    pub left_in_place_raw: Vec<Vec<u8>>,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at each failed file's
    /// place at the destination as the run ended, at the place of each of
    /// `failed_paths` (`TransferSummary.failed_paths_place`); a shorter list
    /// leaves the rest not known.
    pub failed_paths_place: Vec<crate::generated::FailedPlace>,
    /// TREE_FIDELITY D7 (slice 3): what each of `failed_paths` is the entry
    /// of — slice 5: a file's, a directory's or a link's — at its place
    /// (`TransferSummary.failed_paths_kind`, `ManifestEntryKind` values); a
    /// shorter list says each of the rest is a file's.
    pub failed_paths_kind: Vec<i32>,
    /// TREE_FIDELITY D9 (slice 4): what the source did not carry, by kind.
    pub not_carried: crate::not_carried::NotCarriedCounts,
    /// LIST_JOBS "Running": how many of a list's entries the run did not
    /// take as what they were — gone, or no longer that. Such a run did not
    /// succeed.
    pub entries_skipped: u64,
}

impl RunTotals {
    /// Add `other`'s account to this one: the parts of one run.
    pub fn merge(&mut self, other: RunTotals) {
        self.files_copied += other.files_copied;
        self.directories_made += other.directories_made;
        self.links_made += other.links_made;
        self.files_deleted += other.files_deleted;
        self.files_failed += other.files_failed;
        self.bytes_copied += other.bytes_copied;
        self.files_resumed += other.files_resumed;
        self.not_carried.add_all(&other.not_carried);
        self.entries_skipped += other.entries_skipped;
        self.in_stream_carrier = match (self.in_stream_carrier, other.in_stream_carrier) {
            (Some(a), Some(b)) => Some(a || b),
            (a, b) => a.or(b),
        };
        let mut other_raw = other.failed_paths_raw;
        other_raw.resize(other.failed_paths.len(), Vec::new());
        self.failed_paths_raw
            .resize(self.failed_paths.len(), Vec::new());
        // TRANSFER_RULINGS T2 (a later retry): the places stay at their
        // paths' places — those a list did not reach, not known.
        let mut other_place = other.failed_paths_place;
        other_place.resize(other.failed_paths.len(), Default::default());
        self.failed_paths_place
            .resize(self.failed_paths.len(), Default::default());
        self.failed_paths_place.extend(other_place);
        // TREE_FIDELITY D7 (slice 3): and the kinds' marks at theirs.
        let file = crate::generated::ManifestEntryKind::File as i32;
        let mut other_kind = other.failed_paths_kind;
        other_kind.resize(other.failed_paths.len(), file);
        self.failed_paths_kind.resize(self.failed_paths.len(), file);
        self.failed_paths_kind.extend(other_kind);
        self.failed_paths.extend(other.failed_paths);
        self.failed_paths_raw.extend(other_raw);
        self.failed_paths_truncated |= other.failed_paths_truncated;
        self.failures.extend(other.failures);
        self.left_in_place.extend(other.left_in_place);
        self.left_in_place_truncated |= other.left_in_place_truncated;
        self.left_in_place_raw.extend(other.left_in_place_raw);
    }
}

/// One failed file of a run's account, by its identity — its text, and its
/// bytes when its name is not text — with the reason the report kept for it,
/// when it kept one, and whether its failure left this run's copy
/// (cr-ecm35-3). One list, from [`RunTotals::failed_files`], for the log and
/// the saved record alike: each joined its failures to its paths by the
/// text alone, and two files of one text, the reason cap falling between
/// them, were named once — or the second without its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedFile {
    pub path: String,
    pub raw: Option<Vec<u8>>,
    pub reason: Option<String>,
    /// Whether its failure left this run's copy — `None` where the account
    /// does not say (cr-ecm35-5): a file past the reason cap missing from a
    /// left-in-place list that was cut short.
    pub left_in_place: Option<bool>,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at its place at the
    /// destination as the run ended — `None` where that is not known.
    pub place: Option<crate::claims::Place>,
    /// TREE_FIDELITY D7 (slice 3): it is a directory's entry — one the
    /// destination could not make — which a later retry asks for as the
    /// directory it is.
    pub directory: bool,
}

impl RunTotals {
    /// Every failed file the account names, each once: the failures the
    /// report kept, then each failed path none of them is. A path is one of
    /// them by its identity when the account carries the paths' bytes, and
    /// by its text when it carries none (a peer that sent none).
    pub fn failed_files(&self) -> Vec<FailedFile> {
        let carried = self.failed_paths_raw.iter().any(|bytes| !bytes.is_empty());
        // cr-ecm37-7: the leftover lists by hash too, built once — searched
        // for each failed file, 24,000 files that all left a copy took
        // seconds.
        let left_text: std::collections::HashSet<&str> =
            self.left_in_place.iter().map(String::as_str).collect();
        let left_raw: std::collections::HashSet<&[u8]> =
            self.left_in_place_raw.iter().map(Vec::as_slice).collect();
        let left = |path: &str, raw: Option<&[u8]>| match raw {
            Some(bytes) => left_raw.contains(bytes),
            None => left_text.contains(path),
        };
        // TRANSFER_RULINGS T2 (a later retry): each failed path's place, by
        // its identity — the report's entries name their files by it too.
        let places: std::collections::HashMap<(&str, &[u8]), &crate::generated::FailedPlace> = self
            .failed_paths
            .iter()
            .enumerate()
            .filter_map(|(at, path)| {
                let place = self.failed_paths_place.get(at)?;
                let bytes = self.failed_paths_raw.get(at).map_or(&[][..], Vec::as_slice);
                Some(((path.as_str(), bytes), place))
            })
            .collect();
        let place_of = |path: &str, raw: Option<&[u8]>| {
            places
                .get(&(path, raw.unwrap_or_default()))
                .and_then(|place| crate::claims::place_from_wire(place))
        };
        // TREE_FIDELITY D7 (slice 3): the directories' entries, by identity,
        // from the exact list — the report's sample says it of its own too.
        let directories: std::collections::HashSet<(&str, &[u8])> = self
            .failed_paths
            .iter()
            .enumerate()
            .filter(|(at, _)| {
                self.failed_paths_kind.get(*at).copied()
                    == Some(crate::generated::ManifestEntryKind::Directory as i32)
            })
            .map(|(at, path)| {
                let bytes = self.failed_paths_raw.get(at).map_or(&[][..], Vec::as_slice);
                (path.as_str(), bytes)
            })
            .collect();
        let directory_at =
            |path: &str, raw: Option<&[u8]>| directories.contains(&(path, raw.unwrap_or_default()));
        let mut files: Vec<FailedFile> = Vec::new();
        // cr-ecm36-4: by hash, not by searching the list for each — a run of
        // tens of thousands of failures took seconds.
        let mut named: std::collections::HashSet<(String, Option<Vec<u8>>)> =
            std::collections::HashSet::new();
        let mut named_texts: std::collections::HashSet<String> = std::collections::HashSet::new();
        for failure in &self.failures {
            // cr-ecm36-3: a path the report shortened is a rendering, not a
            // name: the exact name is among the failed paths.
            if failure.path_shortened {
                continue;
            }
            let raw = failure.raw_relative_path.clone();
            if !named.insert((failure.relative_path.clone(), raw.clone())) {
                continue;
            }
            named_texts.insert(failure.relative_path.clone());
            // A failure the report kept says it itself (contract 30) — and
            // cr-ecm37-3: one whose disposition the destination could not
            // tell is not known.
            let left_here = failure.left_in_place || left(&failure.relative_path, raw.as_deref());
            files.push(FailedFile {
                left_in_place: (left_here || !failure.left_unknown).then_some(left_here),
                place: place_of(&failure.relative_path, raw.as_deref()),
                directory: failure.entry_kind == crate::generated::ManifestEntryKind::Directory
                    || directory_at(&failure.relative_path, raw.as_deref()),
                path: failure.relative_path.clone(),
                raw,
                reason: Some(failure.reason.clone()),
            });
        }
        for (index, path) in self.failed_paths.iter().enumerate() {
            let raw = self
                .failed_paths_raw
                .get(index)
                .filter(|bytes| !bytes.is_empty())
                .cloned();
            let is_named = if carried {
                !named.insert((path.clone(), raw.clone()))
            } else {
                named_texts.contains(path) || !named.insert((path.clone(), raw.clone()))
            };
            if is_named {
                continue;
            }
            // cr-ecm35-5: one past the cap is told by the lists alone — and
            // missing from a list cut short, it is not known.
            let left_in_place = if left(path, raw.as_deref()) {
                Some(true)
            } else if self.left_in_place_truncated {
                None
            } else {
                Some(false)
            };
            files.push(FailedFile {
                left_in_place,
                place: self
                    .failed_paths_place
                    .get(index)
                    .and_then(crate::claims::place_from_wire),
                directory: directory_at(path, raw.as_deref()),
                path: path.clone(),
                raw,
                reason: None,
            });
        }
        files
    }
}

/// A summary's `failed_paths_raw` at their places: one entry for every
/// path (the wire sends either that, or none when no name needs bytes).
pub fn raw_at_their_places(paths: &[String], raw: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if raw.len() == paths.len() {
        raw.to_vec()
    } else {
        vec![Vec::new(); paths.len()]
    }
}

impl From<&TransferSummary> for RunTotals {
    fn from(summary: &TransferSummary) -> Self {
        Self {
            files_copied: summary.files_transferred,
            directories_made: summary.directories_made,
            links_made: summary.links_made,
            files_deleted: summary.entries_deleted,
            files_failed: summary.files_failed,
            bytes_copied: summary.bytes_transferred,
            files_resumed: summary.files_resumed,
            in_stream_carrier: Some(summary.in_stream_carrier_used),
            failed_paths: summary.failed_paths.clone(),
            failed_paths_raw: raw_at_their_places(&summary.failed_paths, &summary.failed_paths_raw),
            failed_paths_truncated: summary.failed_paths_truncated,
            failures: crate::transfers::failures::failures_of(summary),
            left_in_place: summary.left_in_place.clone(),
            left_in_place_truncated: summary.left_in_place_truncated,
            left_in_place_raw: summary.left_in_place_raw.clone(),
            failed_paths_place: summary.failed_paths_place.clone(),
            failed_paths_kind: summary.failed_paths_kind.clone(),
            not_carried: crate::not_carried::NotCarriedCounts::from_wire(&summary.not_carried),
            // LIST_JOBS: a list's job runs between two local paths only.
            entries_skipped: 0,
        }
    }
}

/// One run's log; see the module docs. Cheap to clone.
#[derive(Clone)]
pub struct RunLog {
    inner: Arc<Mutex<State>>,
}

struct State {
    place: Option<LogPlace>,
    /// The ID the log is kept under when no run was given: the daemon's own
    /// job ID, or the CLI's run ID.
    own_id: String,
    /// The run the log is kept under, once started.
    run_id: String,
    /// cr-jlr1-3: the run whose log is open — or, before the first start and
    /// from a close to the next start, the run to start next: everything
    /// handed to the log belongs to it. Replaced whole when its log closes,
    /// so nothing of one run reaches the next. One state for the writer's
    /// whole life, an older run's lane wrote into the next run's log, a
    /// close of one run cut the next run's relay, and a run started again
    /// inherited the run before's failed files.
    run: RunState,
    /// cr-jlr1-3: which run `run` is, counted up at each close. A lane
    /// delivers only to the run it was opened for, and a close waits on,
    /// cuts and ends only the run it was asked to close
    /// (log-close-of-another-run counted starts for the close alone).
    number: u64,
    /// cr-ecm43-3: the writer is taken: no lane is accepted after it, whose
    /// events no close would wait for. Cleared when the log starts again.
    closed: bool,
}

/// cr-jlr1-3: one run's part of a [`RunLog`]: its open log, and everything
/// handed over for it.
#[derive(Default)]
struct RunState {
    active: Option<ActiveLog>,
    /// Diagnostics to record at close.
    notes: Vec<String>,
    totals: Option<RunTotals>,
    /// The run's own failure message, kept over a caller's marker.
    error: Option<String>,
    /// The task draining the run's newest audit lane into its log, and the
    /// lane's planned totals.
    /// cr-ecm42-3: whether it, and every relay before it, drained.
    /// cr-ecm43-3: watched, never taken — every close waits on its own
    /// watch of it — and counted (`lanes`), so a close knows whether a lane
    /// was accepted while it waited. Taken by the close that waited for it,
    /// a second close at once found none and said every event had reached
    /// the log; and a close cancelled put its relay back over a newer one.
    /// log-restart-after-cut: the run's own, so the next run's first lane
    /// starts a chain of its own.
    relay: Option<Relay>,
    lanes: u64,
    /// log-events-before-start: an event was handed over for this run before
    /// its log was open to take it: its log, when it closes, lacks it.
    unlogged: bool,
    planned: Option<Arc<PlannedTotals>>,
    disposition: Disposition,
    /// cancelled-record-zero-counts: what the run's events said it did.
    tally: EventTally,
    /// cancelled-record-zero-counts: each lane's shared totals with the end
    /// it watches, for the bytes they moved.
    lanes_moved: Vec<(Option<End>, Arc<PlannedTotals>)>,
}

/// cancelled-record-zero-counts: what one run did, as its log recorded it at
/// the end that wrote (`End::Receiving`) — each file landed, failed or
/// deleted — and the bytes its lanes reported moved there: the account of a
/// run that ended before its summary. The end that only sent knows whether
/// it sent anything, never what landed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventTally {
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub files_deleted: u64,
    /// Each file that failed and was not written since, by its exact name
    /// (manifest-key-display-text: two names of one text are two files).
    failed: HashSet<crate::entry_name::EntryName>,
    /// Anything was sent from the end that sends: a byte or a file.
    pub sent_any: bool,
}

impl EventTally {
    /// The files that failed and stay failed.
    pub fn files_failed(&self) -> u64 {
        self.failed.len() as u64
    }

    fn observe(&mut self, event: &ProgressEvent, end: End) {
        use crate::entry_name::EntryName;
        match (end, event) {
            (End::Sending, ProgressEvent::FileComplete { .. }) => self.sent_any = true,
            (End::Sending, _) => {}
            (End::Receiving, ProgressEvent::FileComplete { path, raw }) => {
                self.files_copied += 1;
                self.failed.remove(&EntryName::of(path, raw.as_deref()));
            }
            (End::Receiving, ProgressEvent::FileFailed { path, raw, .. }) => {
                self.failed.insert(EntryName::of(path, raw.as_deref()));
            }
            (End::Receiving, ProgressEvent::Deleted { .. }) => self.files_deleted += 1,
            (End::Receiving, _) => {}
        }
    }
}

impl State {
    /// cr-jlr1-3: the open log an event handed over now goes to — for a
    /// lane's, that of the run the lane was opened for (`of`); for one
    /// handed over directly, the run's whose log is open. `None` where there
    /// is none to take it: an event for a run whose log has closed is that
    /// log's, as it always was (its close waited for it, or said it was
    /// cut); and one for a run whose log has not started yet is lost to it,
    /// which its close says (log-events-before-start).
    fn open_log(&mut self, of: Option<u64>) -> Option<&mut ActiveLog> {
        if of.is_some_and(|run| run != self.number) {
            return None;
        }
        if self.run.active.is_none() && !self.closed {
            self.run.unlogged = true;
        }
        self.run.active.as_mut()
    }
}

/// What became of what a run moved (review cr-jl2-1): written, or —
/// a dry run, a null-sink run — nothing. A run that wrote nothing names no
/// file copied and counts none; its log says so, and what it would have
/// copied (a dry run) or read and discarded (`--null`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Disposition {
    #[default]
    Written,
    /// `--dry-run`: planned, nothing changed.
    DryRun,
    /// `--null`: read, then discarded.
    Discarded,
}

impl Disposition {
    /// What a log says of a run that wrote nothing; `None` for one that
    /// wrote.
    pub fn nothing_written(self) -> Option<&'static str> {
        match self {
            Disposition::Written => None,
            Disposition::DryRun => Some("dry run: nothing was written"),
            Disposition::Discarded => {
                Some("--null: what was read was discarded; nothing was written")
            }
        }
    }
}

/// Which end of a transfer an audit lane watches. A file finished on the
/// sending end was sent — whether it was written is the receiving end's to
/// say — so its log says `sent`; on the receiving end, `copied`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Sending,
    Receiving,
}

struct ActiveLog {
    writer: LogWriter,
    sender: LogSender,
    /// Its place's `finished`, once the place is known.
    finished: Arc<OnceLock<Arc<tokio::sync::Notify>>>,
    role: Role,
    started: Instant,
    deleting: bool,
    /// Failures already named, by text and escaped bytes (review
    /// cr-jl3afix2-1: two entries of one text are two files), so the
    /// summary's list adds only the rest.
    failed: HashSet<(String, Option<String>)>,
}

impl RunLog {
    /// A log not yet started, to be kept in `place` (nowhere when `None`)
    /// under `own_id` unless a run is given at [`start`](Self::start).
    pub fn new(place: Option<LogPlace>, own_id: &str) -> Self {
        Self {
            inner: Arc::new(Mutex::new(State {
                place,
                own_id: own_id.to_string(),
                run_id: own_id.to_string(),
                run: RunState::default(),
                number: 0,
                closed: false,
            })),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start the log in `role`; once only, and only when it has a place.
    /// Safe from sync code inside a runtime: the only event it records goes
    /// into a fresh, empty queue, so it never waits.
    ///
    /// JOB_LOGS jl-2: with a run `tag`, the log is kept under that run's ID
    /// and session number, so every machine involved logs the run under one
    /// ID; otherwise under the own ID, as session 1.
    pub fn start(&self, role: Role, run: RunInfo, tag: Option<RunTag>) {
        let place = self.state().place.clone();
        self.begin(role, run, tag, place.map(|place| move || Some(place)));
    }

    /// [`start`](Self::start) a log whose place is not known yet (JOB_LOGS
    /// jl-5): `resolve` finds it on the log's own thread — it may read
    /// files — while what the run records waits in the log's queue. A
    /// `None` from it means no log is kept: the log takes in and drops what
    /// it is given, and closes as `None`, as a log with no place does.
    pub fn start_with(
        &self,
        role: Role,
        run: RunInfo,
        tag: Option<RunTag>,
        resolve: impl FnOnce() -> Option<LogPlace> + Send + 'static,
    ) {
        self.begin(role, run, tag, Some(resolve));
    }

    fn begin(
        &self,
        role: Role,
        run: RunInfo,
        tag: Option<RunTag>,
        resolve: Option<impl FnOnce() -> Option<LogPlace> + Send + 'static>,
    ) {
        let mut state = self.state();
        if state.run.active.is_some() {
            return;
        }
        let (run_id, attempt) = match tag {
            Some(tag) => (tag.run_id, tag.attempt),
            None => (state.own_id.clone(), 1),
        };
        // A record naming the run gets it whether or not a log is kept.
        state.run_id = run_id.clone();
        let Some(resolve) = resolve else {
            return;
        };
        let finished = Arc::new(OnceLock::new());
        let found = Arc::clone(&finished);
        let writer = LogWriter::start_deferred(run, move || {
            let place = resolve()?;
            let key = match LogKey::new(run_id.as_str(), place.participant, role, attempt) {
                Ok(key) => key,
                Err(error) => {
                    log::warn!("run {run_id}: not logged: {error:#}");
                    return None;
                }
            };
            if let Some(notify) = place.finished {
                let _ = found.set(notify);
            }
            Some(LogHome {
                dir: place.dir,
                key,
                keep: place.keep,
            })
        });
        let sender = writer.sender();
        sender.record(EventBody::Phase {
            name: "transfer".into(),
            state: PhaseState::Start,
        });
        state.closed = false;
        state.run.active = Some(ActiveLog {
            writer,
            sender,
            finished,
            role,
            started: Instant::now(),
            deleting: false,
            failed: HashSet::new(),
        });
    }

    /// What became of what the run moves: a dry run or a null-sink run
    /// writes nothing, and its log says so (review cr-jl2-1).
    pub fn set_disposition(&self, disposition: Disposition) {
        self.state().run.disposition = disposition;
    }

    /// The run ID the log is kept under (the own ID until a run is adopted
    /// at start).
    pub fn run_id(&self) -> String {
        self.state().run_id.clone()
    }

    /// The bounded lane the run's transfer reports its log's facts on, and
    /// the task that drains it into the log (review cr-jl1b-2): while the
    /// log falls behind, the transfer waits. `None` when the log has no
    /// place and was not started with one to find. Each call makes a lane
    /// of its own (a command runs one transfer per pass);
    /// [`close`](Self::close) waits for every one to drain, which each does
    /// once its transfer has dropped every sender.
    ///
    /// The lane watches the end the log's role names: a source sends, a
    /// destination receives. An initiator, which is either, says which with
    /// [`audit_lane_at`](Self::audit_lane_at).
    pub fn audit_lane(&self) -> Option<AuditSender> {
        self.lane(None)
    }

    /// [`audit_lane`](Self::audit_lane) for a lane watching `end` of the
    /// transfer, whatever the log's role.
    pub fn audit_lane_at(&self, end: End) -> Option<AuditSender> {
        self.lane(Some(end))
    }

    fn lane(&self, end: Option<End>) -> Option<AuditSender> {
        let mut state = self.state();
        if state.closed || (state.place.is_none() && state.run.active.is_none()) {
            return None;
        }
        let (sender, receiver) = audit_lane(AUDIT_LANE_DEPTH);
        let planned = receiver.planned();
        let log = self.clone();
        // cr-jlr1-3: the lane is this run's, and delivers to no other.
        let run = state.number;
        let earlier = state.run.relay.as_ref().map(|relay| relay.drained.clone());
        let (drained, watched) = tokio::sync::watch::channel(None);
        state.run.lanes_moved.push((end, Arc::clone(&planned)));
        state.run.planned = Some(planned);
        let task = tokio::spawn(async move {
            // One lane at a time, in order: an earlier pass's events land
            // before this one's. cr-ecm42-3: and whether that one drained
            // is carried on — one that was cut, failed or stopped with its
            // runtime lost its events, and the chain was taken as drained.
            let earlier_drained = match earlier {
                Some(earlier) => Relay::settled(earlier).await == Some(true),
                None => true,
            };
            while let Some(event) = receiver.recv().await {
                log.observe_from(&event, end, Some(run)).await;
            }
            // Cut or stopped before here, it says nothing: not drained.
            let _ = drained.send(Some(earlier_drained));
        });
        state.run.relay = Some(Relay {
            drained: watched,
            task: task.abort_handle(),
        });
        state.run.lanes += 1;
        Some(sender)
    }

    /// Record what a progress event names: each file copied — or, on the
    /// sending end, sent — failed or deleted, and the phase changes. The
    /// event is from the end the log's role names.
    pub async fn observe(&self, event: &ProgressEvent) {
        self.observe_from(event, None, None).await;
    }

    /// [`observe`](Self::observe) for an event from `end` of the transfer
    /// (`None`: the end the log's role names).
    ///
    /// cr-ecm39-4, manifest-key-display-text: each event names its file
    /// exactly — its text, and its bytes where its name is not text — and
    /// the log takes the name from it. (Named by a map of the text to the
    /// bytes heard, a text-named file was logged as its byte-named twin.)
    ///
    /// cr-jlr1-3: `run`, the run the lane `event` came by was opened for; the
    /// event goes to that run's log, or to none.
    async fn observe_from(&self, event: &ProgressEvent, end: Option<End>, run: Option<u64>) {
        let (sender, bodies) = {
            let mut state = self.state();
            let (planned_files, planned_bytes) = state
                .run
                .planned
                .as_ref()
                .map_or((0, 0), |planned| planned.get());
            let disposition = state.run.disposition;
            // log-events-before-start: an event for a log not yet started is
            // lost to it, and the log says so at its close. Dropped in
            // silence, a lane opened before the start took 1,025 failures,
            // the log recorded none, and its summary said every event had
            // reached it. (After a close, an event is the closed log's, as it
            // always was.) cr-jlr1-3: and a lane's event goes to its own
            // run's log, or none.
            let Some(active) = state.open_log(run) else {
                return;
            };
            let escaped = |raw: &Option<Vec<u8>>| raw.as_deref().map(crate::raw_name::escape_raw);
            let bodies = match event {
                // A run that writes nothing copies nothing.
                ProgressEvent::FileComplete { .. } if disposition != Disposition::Written => {
                    vec![]
                }
                ProgressEvent::FileComplete { path, raw } => {
                    vec![match end.unwrap_or(match active.role {
                        Role::Source => End::Sending,
                        _ => End::Receiving,
                    }) {
                        End::Sending => EventBody::FileSent {
                            path: path.clone(),
                            raw: escaped(raw),
                        },
                        End::Receiving => EventBody::FileCopied {
                            path: path.clone(),
                            bytes: None,
                            raw: escaped(raw),
                        },
                    }]
                }
                ProgressEvent::FileFailed {
                    path,
                    reason,
                    left_in_place,
                    raw,
                } => {
                    // TREE_FIDELITY D7 (slice 3): a directory's failure is
                    // never said live — it is the session's, written as the
                    // log closes, from the summary's account.
                    let body = EventBody::FileFailed {
                        path: path.clone(),
                        reason: reason.clone(),
                        raw: escaped(raw),
                        left_in_place: *left_in_place,
                        directory: false,
                    };
                    active.failed.insert((path.clone(), escaped(raw)));
                    vec![body]
                }
                ProgressEvent::Deleted { path, raw } => vec![EventBody::FileDeleted {
                    path: path.clone(),
                    raw: raw.as_deref().map(crate::raw_name::escape_raw),
                }],
                // TREE_FIDELITY D9 (slice 4): every entry the source did not
                // carry, by its exact name and its kind.
                ProgressEvent::NotCarried { path, raw, kind } => vec![EventBody::NotCarried {
                    path: path.clone(),
                    raw: escaped(raw),
                    entry: *kind,
                }],
                ProgressEvent::DiffComplete => vec![EventBody::Diagnostic {
                    message: format!(
                        "compared the whole source list: {planned_files} file(s), {} to send",
                        format_bytes(planned_bytes)
                    ),
                }],
                ProgressEvent::DeleteBegin => {
                    active.deleting = true;
                    vec![
                        EventBody::Phase {
                            name: "transfer".into(),
                            state: PhaseState::End,
                        },
                        EventBody::Phase {
                            name: "delete".into(),
                            state: PhaseState::Start,
                        },
                    ]
                }
                _ => vec![],
            };
            // cancelled-record-zero-counts: and counted, at the end it is
            // from — a run that writes nothing copies nothing.
            let at = end.unwrap_or(match active.role {
                Role::Source => End::Sending,
                _ => End::Receiving,
            });
            let sender = active.sender.clone();
            if disposition == Disposition::Written {
                state.run.tally.observe(event, at);
            }
            (sender, bodies)
        };
        for body in bodies {
            sender.record_async(body).await;
        }
    }

    /// Record `body` now, in order with what the transfer reports (the
    /// CLI's own notes: a retry pass starting, a move's source removal).
    ///
    /// cr-jlr1-4: as a lane's event is — recorded before the log starts, it
    /// is lost to the log, and the log's close says so (log-events-before-
    /// start); after a close, it is the closed log's. Dropped in silence, a
    /// failure recorded before the start was missing from a log whose close
    /// and summary both said every event had reached it.
    pub async fn record(&self, body: EventBody) {
        let sender = {
            let mut state = self.state();
            let Some(active) = state.open_log(None) else {
                return;
            };
            active.sender.clone()
        };
        sender.record_async(body).await;
    }

    /// A diagnostic line for the log, recorded at close.
    pub fn note(&self, line: String) {
        self.state().run.notes.push(line);
    }

    /// The run's summary, when the part that has it is not the closer.
    pub fn note_totals(&self, totals: RunTotals) {
        self.state().run.totals = Some(totals);
    }

    /// How many files failed on their own, by the noted summary.
    pub fn noted_files_failed(&self) -> u64 {
        self.state()
            .run
            .totals
            .as_ref()
            .map_or(0, |totals| totals.files_failed)
    }

    /// TREE_FIDELITY D9 (slice 4): what the source did not carry, by the
    /// noted summary — none where no summary was noted.
    pub fn noted_not_carried(&self) -> crate::not_carried::NotCarriedCounts {
        self.state()
            .run
            .totals
            .as_ref()
            .map(|totals| totals.not_carried)
            .unwrap_or_default()
    }

    /// LIST_JOBS "Running": how many of a list's entries the run skipped, by
    /// the noted summary.
    pub fn noted_entries_skipped(&self) -> u64 {
        self.state()
            .run
            .totals
            .as_ref()
            .map_or(0, |totals| totals.entries_skipped)
    }

    /// The run's own failure message, kept over the closer's.
    pub fn note_error(&self, message: String) {
        self.state().run.error = Some(message);
    }

    /// Close the log (see the module docs):
    /// [`prepare_close`](Self::prepare_close), then [`ClosingLog::finish`].
    /// `None` when it was never started, or had no place.
    pub async fn close(
        &self,
        outcome: Outcome,
        detail: Option<String>,
        totals: Option<RunTotals>,
    ) -> Option<LogReport> {
        self.prepare_close(outcome, detail, totals)
            .await?
            .finish()
            .await
    }

    /// The first half of [`close`](Self::close): wait for the audit lanes
    /// to drain; record the end of the open phase, the failures only the
    /// summary names, the diagnostics and the summary; keep the log's
    /// non-UTF-8 names for [`raw_name`](Self::raw_name); and hand back the
    /// log, to be finished with how the run ended. `None` when it was never
    /// started.
    pub async fn prepare_close(
        &self,
        outcome: Outcome,
        detail: Option<String>,
        totals: Option<RunTotals>,
    ) -> Option<ClosingLog> {
        // Every fact the transfer reported reaches the log before it closes:
        // the relay ends once the transfer has dropped its senders.
        // cr-ecm42-3: drained only where the relay, and every relay before
        // it, ended draining — not cut, failed, or stopped with its runtime.
        // cr-ecm43-3: each close waits on its own watch of the newest relay,
        // which stays where every other close finds it, and then, before it
        // takes the writer, waits too for a lane accepted while it waited;
        // once it has the writer, no lane is accepted.
        let deadline = tokio::time::Instant::now() + RELAY_DRAIN_LIMIT;
        let mut relay_cut = false;
        // log-close-of-another-run, cr-jlr1-3: the run this close was asked
        // to close — one whose log is open; a log never started has nothing
        // to close.
        let asked_of = {
            let state = self.state();
            state.run.active.as_ref()?;
            state.number
        };
        let (mut active, run, run_id) = loop {
            // cr-jlr1-3: this run's relay, and no other's, is waited on and
            // cut: once another close has ended this run, this one ends
            // nothing. Waiting on what it found when it woke, a close left
            // waiting cut the live lane of the run started since.
            let (waiting, lanes) = {
                let state = self.state();
                if state.number != asked_of {
                    return None;
                }
                (
                    state
                        .run
                        .relay
                        .as_ref()
                        .map(|relay| (relay.drained.clone(), relay.task.clone())),
                    state.run.lanes,
                )
            };
            if let Some((drained, task)) = waiting {
                match tokio::time::timeout_at(deadline, Relay::settled(drained)).await {
                    Ok(Some(true)) => {}
                    Ok(_) => relay_cut = true,
                    Err(_) => {
                        task.abort();
                        relay_cut = true;
                    }
                }
            }
            let mut state = self.state();
            // log-close-of-another-run: another close ended this run's log
            // while this one waited: what is open now is not this close's to
            // end. Taken, a close left waiting ended the next run's log with
            // the outcome of the run before it, and that run's own close
            // found none.
            if state.number != asked_of {
                return None;
            }
            if state.run.lanes != lanes {
                continue;
            }
            let active = state.run.active.take()?;
            // cr-jlr1-3: the run's state goes with its log — its notes,
            // totals, failure, relays and plan — and the next run begins
            // with a state of its own. log-restart-after-cut: left in place,
            // a log started again chained its first lane's relay after this
            // one's, and was called incomplete with every event of its own.
            let run = std::mem::take(&mut state.run);
            state.number += 1;
            state.closed = true;
            break (active, run, state.run_id.clone());
        };
        let RunState {
            notes,
            totals: noted,
            error,
            planned,
            disposition,
            unlogged,
            mut tally,
            lanes_moved,
            ..
        } = run;
        // cancelled-record-zero-counts: the bytes written here, by every lane
        // that watched the end that writes.
        let receiving = |end: Option<End>| match end {
            Some(end) => end == End::Receiving,
            None => active.role != Role::Source,
        };
        tally.bytes_copied += lanes_moved
            .iter()
            .filter(|(end, _)| receiving(*end))
            .map(|(_, planned)| planned.moved())
            .sum::<u64>();
        tally.sent_any |= lanes_moved
            .iter()
            .any(|(end, planned)| !receiving(*end) && planned.moved() > 0);
        let totals = totals.or(noted);
        let planned = planned.as_ref().map_or((0, 0), |planned| planned.get());
        // The open phase ends first: what the summary adds below was learned
        // at the end, while every failure seen live sits inside the phase.
        let mut bodies = vec![EventBody::Phase {
            name: if active.deleting {
                "delete"
            } else {
                "transfer"
            }
            .into(),
            state: PhaseState::End,
        }];
        if let Some(totals) = &totals {
            // Reviews cr-jl3afix1-1, cr-jl3afix2-1: each failure named for a
            // text, by its own bytes when it has them — two entries whose
            // names collapse to one text are two files — and each named
            // once: one already named live, with those bytes, is not again.
            let mut failed = std::mem::take(&mut active.failed);
            // cr-ecm35-3: each failed file once, by its identity, from the
            // one join the saved record uses too. log-named-text: by the
            // identity the account gives it, and no other — a failure the
            // account names by its text alone IS a text name (peers of one
            // contract carry the bytes of every name that is not text), and
            // the bytes heard live for its spelling are another file's.
            // TRANSFER_RULINGS T2 (a later retry): and, after them, what
            // stood at each failed file's place as the run ended — seen live
            // or not, for the place is known only now.
            let mut places = Vec::new();
            for file in totals.failed_files() {
                let raw = file.raw.as_deref().map(crate::raw_name::escape_raw);
                if let Some(place) = &file.place {
                    places.push(EventBody::FilePlace {
                        path: file.path.clone(),
                        raw: raw.clone(),
                        place: crate::job_log::PlaceAtEnd::of(place),
                    });
                }
                if failed.insert((file.path.clone(), raw.clone())) {
                    let left_in_place = file.left_in_place;
                    bodies.push(EventBody::FileFailed {
                        reason: file
                            .reason
                            .unwrap_or_else(|| NO_REASON_REPORTED.to_string()),
                        path: file.path,
                        raw,
                        left_in_place,
                        directory: file.directory,
                    });
                }
            }
            bodies.extend(places);
            if totals.failed_paths_truncated {
                bodies.push(EventBody::Diagnostic {
                    message: format!(
                        "the list of failed files was cut short for size; {} failed in all",
                        totals.files_failed
                    ),
                });
            }
        }
        // log-relay-cut: marked as `log-incomplete`, the fact every reader
        // of a log acts on — events were lost. Said only in a diagnostic's
        // words, the log was read as whole, and a retry completed a record
        // from it.
        if relay_cut {
            bodies.push(EventBody::LogIncomplete {
                reason: RELAY_CUT.into(),
            });
        }
        if unlogged {
            bodies.push(EventBody::LogIncomplete {
                reason: EVENTS_BEFORE_START.into(),
            });
        }
        let elapsed = active.started.elapsed();
        let (planned_files, planned_bytes) = planned;
        if planned_files > 0 {
            bodies.push(EventBody::Diagnostic {
                message: format!(
                    "planned: {planned_files} file(s), {}",
                    format_bytes(planned_bytes)
                ),
            });
        }
        for message in notes {
            bodies.push(EventBody::Diagnostic { message });
        }
        if let Some(totals) = &totals {
            if let Some(in_stream) = totals.in_stream_carrier {
                bodies.push(EventBody::Diagnostic {
                    message: if in_stream {
                        "payload carrier: in-stream (gRPC)".into()
                    } else {
                        "payload carrier: TCP data plane".into()
                    },
                });
            }
            if totals.files_resumed > 0 {
                bodies.push(EventBody::Diagnostic {
                    message: format!("resumed: {} file(s)", totals.files_resumed),
                });
            }
            match disposition {
                Disposition::Written => {}
                // Review cr-jl2fix1-1: what it would have copied is what it
                // planned; a dry run's written totals are nothing.
                Disposition::DryRun => bodies.push(EventBody::Diagnostic {
                    message: format!(
                        "dry run: nothing was written; it would have copied {planned_files} \
                         file(s), {}, and deleted {}",
                        format_bytes(planned_bytes),
                        totals.files_deleted
                    ),
                }),
                Disposition::Discarded => bodies.push(EventBody::Diagnostic {
                    message: format!(
                        "--null: nothing was written; {} file(s), {} read and discarded",
                        totals.files_copied,
                        format_bytes(totals.bytes_copied)
                    ),
                }),
            }
            let seconds = elapsed.as_secs_f64();
            if seconds > 0.0 && totals.bytes_copied > 0 && disposition != Disposition::DryRun {
                bodies.push(EventBody::Diagnostic {
                    message: format!(
                        "average: {}/s over the whole run",
                        format_bytes((totals.bytes_copied as f64 / seconds) as u64)
                    ),
                });
            }
            let written = disposition == Disposition::Written;
            bodies.push(EventBody::Summary(Summary {
                files_copied: if written { totals.files_copied } else { 0 },
                directories_made: if written { totals.directories_made } else { 0 },
                links_made: if written { totals.links_made } else { 0 },
                files_deleted: if written { totals.files_deleted } else { 0 },
                files_failed: totals.files_failed,
                bytes_copied: if written { totals.bytes_copied } else { 0 },
                elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                // TREE_FIDELITY D9 (slice 4): a dry run says the same of what
                // is not carried as a run.
                not_carried: totals.not_carried,
                // cr-ecm41-1: said where it is known — the relay drained.
                all_events_logged: !(relay_cut || unlogged),
            }));
        }
        for body in bodies {
            active.sender.record_async(body).await;
        }
        let detail = error
            .or(detail)
            .or_else(|| disposition.nothing_written().map(str::to_string));
        Some(ClosingLog {
            writer: active.writer,
            finished: active.finished,
            outcome,
            detail,
            run_id,
            // Whole only where every event reached the log.
            tally: (!relay_cut && !unlogged).then_some(tally),
            events_lost: if relay_cut {
                Some(RELAY_CUT)
            } else if unlogged {
                Some(EVENTS_BEFORE_START)
            } else {
                None
            },
        })
    }
}

/// cr-ecm43-3: the newest relay, as every close and the next lane's relay
/// watch it: `Some(drained)` once it, and every relay before it, ended — or
/// its sender gone without a word, cut or stopped with its runtime.
struct Relay {
    drained: tokio::sync::watch::Receiver<Option<bool>>,
    task: tokio::task::AbortHandle,
}

impl Relay {
    /// Whether the relay watched by `drained`, and every one before it,
    /// drained; `None` when it ended without saying — it did not.
    async fn settled(mut drained: tokio::sync::watch::Receiver<Option<bool>>) -> Option<bool> {
        drained
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|said| *said)
    }
}

/// A run's log with every event recorded, to be finished
/// ([`RunLog::prepare_close`]).
pub struct ClosingLog {
    writer: LogWriter,
    finished: Arc<OnceLock<Arc<tokio::sync::Notify>>>,
    outcome: Outcome,
    detail: Option<String>,
    run_id: String,
    /// cancelled-record-zero-counts: what the run's events said it did —
    /// `None` where events were lost.
    tally: Option<EventTally>,
    /// cr-ecm41-1: the relay was cut at the close, so events are missing
    /// that the writer never had — and why (log-events-before-start: or
    /// they were handed over before the log was started).
    events_lost: Option<&'static str>,
}

impl ClosingLog {
    /// cancelled-record-zero-counts: what the run's events said it did,
    /// every one of them having reached the log; `None` where some did not.
    pub fn tally(&self) -> Option<&EventTally> {
        self.tally.as_ref()
    }

    /// Record `run-end`, compress the log into place and prune its folder.
    /// `None` when the log had no place to be kept.
    pub async fn finish(self) -> Option<LogReport> {
        let Self {
            writer,
            finished,
            outcome,
            detail,
            run_id,
            events_lost,
            ..
        } = self;
        let report = match tokio::task::spawn_blocking(move || writer.finish(outcome, detail)).await
        {
            Ok(report) if report.no_place => return None,
            Ok(mut report) => {
                // cr-ecm41-1: the caller told, too, when events were lost
                // before the writer had them; its report knows only its own.
                if let Some(why) = events_lost {
                    if report.complete {
                        report.complete = false;
                        report.problem.get_or_insert_with(|| why.into());
                    }
                }
                if !report.complete {
                    log::warn!(
                        "run {run_id}: its log is incomplete: {}",
                        report.problem.as_deref().unwrap_or_default()
                    );
                }
                report
            }
            Err(error) => {
                log::warn!("run {run_id}: closing its log failed: {error}");
                LogReport {
                    problem: Some(format!("closing the log failed: {error}")),
                    ..LogReport::default()
                }
            }
        };
        if let Some(finished) = finished.get() {
            finished.notify_waiters();
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job_log::{RunInfo, DEFAULT_KEEP};

    /// JOB_LOGS jl-5: a log started before its place is known hands out its
    /// lane at once and keeps what the run reports through it; one whose
    /// place cannot be found closes as a log with no place does — `None`,
    /// nothing kept, nothing said.
    #[tokio::test]
    async fn a_log_started_with_a_resolver_keeps_the_run_or_closes_as_unplaced() {
        use crate::job_log::{logs_in, open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        for found in [false, true] {
            let log = RunLog::new(None, "0123456789abcdef0123456789abcdef");
            let place = LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            };
            log.start_with(Role::Initiator, RunInfo::default(), None, move || {
                found.then_some(place)
            });
            let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(
                log.audit_lane_at(End::Receiving)
                    .expect("a lane before the place is known"),
            );
            progress.report_file_complete("a.txt").await;
            drop(progress);
            let report = log.close(Outcome::Ok, None, None).await;
            if !found {
                assert_eq!(report, None, "a log with no place closes as none");
                assert!(logs_in(dir.path()).unwrap().is_empty());
                continue;
            }
            let report = report.expect("a report");
            assert!(report.complete, "{report:?}");
            let copied: Vec<String> = open_log(&report.path.expect("a log"))
                .unwrap()
                .filter_map(|line| match line.unwrap() {
                    LogLine::Event(event) => match event.body {
                        EventBody::FileCopied { path, .. } => Some(path),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(copied, ["a.txt"]);
        }
    }

    /// Review cr-jl3a-3, manifest-key-display-text: a file is logged by the
    /// exact name its event carries — a name that is not text by its bytes,
    /// and the text name it shows as, another file, by its text alone.
    #[tokio::test]
    async fn a_logged_file_is_named_by_the_bytes_its_event_carries() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(
            Role::Initiator,
            RunInfo {
                verb: "copy".into(),
                ..RunInfo::default()
            },
            None,
        );
        let lane = log.audit_lane_at(End::Receiving).expect("a lane");
        let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(lane);
        let text = "bad\u{FFFD}.txt";
        progress
            .report_file_complete(crate::entry_name::EntryName::of(text, Some(b"bad\xff.txt")))
            .await;
        progress.report_file_complete(text).await;
        drop(progress);
        let report = log.close(Outcome::Ok, None, None).await.expect("a report");
        let copied: Vec<(String, Option<String>)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileCopied { path, raw, .. } => Some((path, raw)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            copied,
            [
                (
                    text.to_string(),
                    Some(crate::raw_name::escape_raw(b"bad\xff.txt"))
                ),
                (text.to_string(), None),
            ]
        );
    }
    /// Review cr-jl3afix1-1: two entries whose names collapse to one text
    /// are two files — the log names each failure by its own bytes, not
    /// by the first entry's that its text maps to.
    /// cancelled-record-zero-counts: a run that ends before its summary has
    /// the account its events give at the end that writes — each file
    /// landed, deleted or failed (one that failed and then landed is not
    /// failed), and the bytes moved there — and an end that only sends knows
    /// only whether it sent anything.
    #[tokio::test]
    async fn a_closing_log_tallies_what_its_run_did() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let written = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        written.report_payload(0, 300);
        written.report_file_complete("a").await;
        written.report_file_failed("b", "denied".into()).await;
        written.report_file_failed("c", "denied".into()).await;
        written.report_file_complete("c").await;
        // manifest-key-display-text: two names of one text are two files —
        // one landing does not clear the other's failure.
        written
            .report_file_failed(
                crate::entry_name::EntryName::owned("x\u{FFFD}".into(), Some(b"x\x80".to_vec())),
                "denied".into(),
            )
            .await;
        written
            .report_file_complete(crate::entry_name::EntryName::owned(
                "x\u{FFFD}".into(),
                Some(b"x\x81".to_vec()),
            ))
            .await;
        written.report_deleted("old".into(), None);
        written.report_deleted("older".into(), None);
        drop(written);
        let sent = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Sending).expect("a lane"),
        );
        sent.report_file_complete("d").await;
        drop(sent);
        let closing = log
            .prepare_close(Outcome::Failed, None, None)
            .await
            .expect("a log");
        let tally = closing
            .tally()
            .expect("every event reached the log")
            .clone();
        assert_eq!(
            (
                tally.files_copied,
                tally.files_deleted,
                tally.files_failed(),
                tally.bytes_copied,
                tally.sent_any
            ),
            (3, 2, 2, 300, true)
        );
        closing.finish().await;
    }

    #[tokio::test]
    async fn each_failure_is_logged_by_its_own_bytes() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        // Another entry of the text, by its own bytes, landed.
        progress
            .report_file_complete(crate::entry_name::EntryName::of(
                "dup\u{FFFD}.bin",
                Some(b"dup\xfe.bin"),
            ))
            .await;
        drop(progress);
        let totals = RunTotals {
            files_failed: 1,
            failed_paths: vec!["dup\u{FFFD}.bin".into()],
            failures: vec![FileFailure {
                relative_path: "dup\u{FFFD}.bin".into(),
                reason: "duplicate".into(),
                raw_relative_path: Some(b"dup\xff.bin".to_vec()),
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                unread: false,
                same_file_as: None,
                entry_kind: Default::default(),
                link_failure: crate::generated::LinkFailure::None,
            }],
            ..RunTotals::default()
        };
        let report = log
            .close(Outcome::Failed, None, Some(totals))
            .await
            .expect("a report");
        let raws: Vec<Option<String>> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileFailed { raw, .. } => Some(raw),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(raws, [Some(crate::raw_name::escape_raw(b"dup\xff.bin"))]);
    }

    /// TRANSFER_RULINGS T2 (a later retry): a log closes with what stood at
    /// each failed file's place as the run ended (`file-place`), each by the
    /// identity its failure has — the place the summary carries at its
    /// path's place; one the summary does not know is not said.
    #[tokio::test]
    async fn a_log_closes_with_each_failed_files_place() {
        use crate::claims::{place_to_wire, EntryName, Place};
        use crate::job_log::{open_log, LogLine, PlaceAtEnd};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let summary = TransferSummary {
            files_failed: 3,
            failed_paths: vec!["y.txt".into(), "e.txt".into(), "u.txt".into()],
            failed_paths_place: vec![
                place_to_wire(Some(&Place::OtherName(EntryName::of("x.txt", None)))),
                place_to_wire(Some(&Place::Empty)),
                place_to_wire(None),
            ],
            ..TransferSummary::default()
        };
        let report = log
            .close(Outcome::Failed, None, Some(RunTotals::from(&summary)))
            .await
            .expect("a report");
        let places: Vec<(String, PlaceAtEnd)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FilePlace { path, place, .. } => Some((path, place)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            places,
            vec![
                (
                    "y.txt".to_string(),
                    PlaceAtEnd::OtherName {
                        path: "x.txt".into(),
                        raw: None
                    }
                ),
                ("e.txt".to_string(), PlaceAtEnd::Empty),
            ]
        );
    }

    /// cr-ecm34-5: a run whose log heard no name live — its account only
    /// the summary — names a failure past the reason cap by the bytes the
    /// summary carries for its path, and says it left its copy by them.
    #[tokio::test]
    async fn a_summary_only_failure_is_named_by_its_own_bytes() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let summary = TransferSummary {
            files_failed: 2,
            failed_paths: vec!["plain.bin".into(), "dup\u{FFFD}.bin".into()],
            failed_paths_raw: vec![Vec::new(), b"dup\xfe.bin".to_vec()],
            left_in_place_raw: vec![b"dup\xfe.bin".to_vec()],
            ..TransferSummary::default()
        };
        let report = log
            .close(Outcome::Failed, None, Some(RunTotals::from(&summary)))
            .await
            .expect("a report");
        let failed: Vec<(String, Option<String>, Option<bool>)> =
            open_log(&report.path.expect("a log"))
                .unwrap()
                .filter_map(|line| match line.unwrap() {
                    LogLine::Event(event) => match event.body {
                        EventBody::FileFailed {
                            path,
                            raw,
                            left_in_place,
                            ..
                        } => Some((path, raw, left_in_place)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
        assert_eq!(
            failed,
            [
                ("plain.bin".to_string(), None, Some(false)),
                (
                    "dup\u{FFFD}.bin".to_string(),
                    Some(crate::raw_name::escape_raw(b"dup\xfe.bin")),
                    Some(true)
                ),
            ]
        );
        // Merged with a part that carried no bytes, each path keeps its own.
        let mut merged = RunTotals {
            failed_paths: vec!["a".into()],
            ..RunTotals::default()
        };
        merged.merge(RunTotals::from(&summary));
        assert_eq!(merged.failed_paths_raw.len(), merged.failed_paths.len());
        assert_eq!(merged.failed_paths_raw[2], b"dup\xfe.bin".to_vec());
    }

    /// cr-ecm35-5: a failed file past the reason cap is told left or not by
    /// the lists alone, and missing from a list cut short it is not known —
    /// logged so, never as known nothing. Logged as nothing left, a recovered
    /// `--ignore-existing` retry could keep its own partial as a file.
    #[test]
    fn a_failure_missing_from_a_cut_list_is_not_known() {
        let totals = RunTotals {
            files_failed: 2,
            failed_paths: vec!["in.bin".into(), "out.bin".into()],
            left_in_place: vec!["in.bin".into()],
            left_in_place_truncated: true,
            ..RunTotals::default()
        };
        let said: Vec<(String, Option<bool>)> = totals
            .failed_files()
            .into_iter()
            .map(|file| (file.path, file.left_in_place))
            .collect();
        assert_eq!(
            said,
            [
                ("in.bin".to_string(), Some(true)),
                ("out.bin".to_string(), None)
            ]
        );
        let whole = RunTotals {
            left_in_place_truncated: false,
            ..totals
        };
        assert_eq!(whole.failed_files()[1].left_in_place, Some(false));
    }

    /// cr-ecm37-5: a failure whose path the wire shortened keeps its reason
    /// in the account, joined to its exact name. Its shortened path no name,
    /// the record lost the reason.
    #[test]
    fn a_shortened_failure_keeps_its_reason() {
        let long = format!("{}/name.bin", "d".repeat(4600));
        let mut outcome = crate::remote::transfer::sink::SinkOutcome::default();
        outcome.record_failure(long.clone(), "source: missing");
        let (paths, raw, truncated) = outcome.wire_failed_identities();
        let summary = crate::generated::TransferSummary {
            files_failed: 1,
            failures: outcome.wire_failures_linked(&paths, &raw),
            failed_paths: paths,
            failed_paths_raw: raw,
            failed_paths_truncated: truncated,
            ..Default::default()
        };
        let files = RunTotals::from(&summary).failed_files();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, long);
        assert_eq!(files[0].reason.as_deref(), Some("source: missing"));
    }

    /// cr-ecm37-3: a failure the report kept as not known to have left its
    /// copy is not known in the account either — never "nothing left".
    #[test]
    fn a_kept_unknown_is_not_known() {
        let totals = RunTotals {
            files_failed: 1,
            failed_paths: vec!["u.bin".into()],
            failures: vec![FileFailure {
                relative_path: "u.bin".into(),
                reason: "unseen".into(),
                left_unknown: true,
                ..FileFailure::default()
            }],
            ..RunTotals::default()
        };
        assert_eq!(totals.failed_files()[0].left_in_place, None);
    }

    /// cr-ecm37-7: the join is linear in the leftover lists as well as in the
    /// failures. A hundred thousand failed files that all left a copy, half
    /// named by text and half by bytes, are joined well inside the bound:
    /// searching either list for each file, half of them took several
    /// seconds in a debug build. (The bound is far from both: the join by
    /// hash takes a small fraction of it.)
    #[test]
    fn the_join_is_linear_in_the_leftovers() {
        const EACH: usize = 50_000;
        let text: Vec<String> = (0..EACH).map(|n| format!("t/{n:06}")).collect();
        let raw: Vec<Vec<u8>> = (0..EACH)
            .map(|n| {
                let mut bytes = format!("r/{n:06}").into_bytes();
                bytes.push(0xFF);
                bytes
            })
            .collect();
        let mut failed_paths = text.clone();
        failed_paths.extend(
            raw.iter()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned()),
        );
        let mut failed_paths_raw = vec![Vec::new(); EACH];
        failed_paths_raw.extend(raw.iter().cloned());
        let totals = RunTotals {
            files_failed: 2 * EACH as u64,
            failed_paths,
            failed_paths_raw,
            left_in_place: text,
            left_in_place_raw: raw,
            ..RunTotals::default()
        };
        let started = std::time::Instant::now();
        let files = totals.failed_files();
        let took = started.elapsed();
        assert_eq!(files.len(), 2 * EACH);
        assert!(files.iter().all(|file| file.left_in_place == Some(true)));
        assert!(
            took < std::time::Duration::from_secs(3),
            "the join took {took:?}"
        );
    }

    /// cr-ecm36-3: a failure whose path the report shortened is no file: the
    /// long name, from the failed-path set, is the one file failed. Taken
    /// for a name, the shortened rendering was a second file, and the list
    /// was called whole.
    #[test]
    fn a_shortened_path_is_no_file() {
        let long = format!("{}/name.bin", "d".repeat(4600));
        let totals = RunTotals {
            files_failed: 1,
            failed_paths: vec![long.clone()],
            failures: vec![FileFailure {
                relative_path: "[truncated]…name.bin".into(),
                reason: "source: missing".into(),
                path_shortened: true,
                ..FileFailure::default()
            }],
            ..RunTotals::default()
        };
        let files = totals.failed_files();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].path, long);
    }

    /// cr-ecm35-3: two failed files of one text, the reason cap falling
    /// between them, are two files — each logged by its own bytes, the one
    /// past the cap with no reason. Joined by the text, the second was not
    /// logged at all.
    #[tokio::test]
    async fn two_failures_of_one_text_past_the_cap_are_two_files() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let text = "dup\u{FFFD}".to_string();
        let totals = RunTotals {
            files_failed: 2,
            failed_paths: vec![text.clone(), text.clone()],
            failed_paths_raw: vec![b"dup\xff".to_vec(), b"dup\xfe".to_vec()],
            failures: vec![FileFailure {
                relative_path: text.clone(),
                reason: "denied".into(),
                raw_relative_path: Some(b"dup\xff".to_vec()),
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                unread: false,
                same_file_as: None,
                entry_kind: Default::default(),
                link_failure: crate::generated::LinkFailure::None,
            }],
            ..RunTotals::default()
        };
        assert_eq!(totals.failed_files().len(), 2);
        let report = log
            .close(Outcome::Failed, None, Some(totals))
            .await
            .expect("a report");
        let failed: Vec<(String, Option<String>)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileFailed { reason, raw, .. } => Some((reason, raw)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            failed,
            [
                (
                    "denied".to_string(),
                    Some(crate::raw_name::escape_raw(b"dup\xff"))
                ),
                (
                    NO_REASON_REPORTED.to_string(),
                    Some(crate::raw_name::escape_raw(b"dup\xfe"))
                ),
            ]
        );
    }

    /// D-2026-11-24-1 (cr-ecm33-5): a failure the summary names without a
    /// reason is logged left in place by the entry's own bytes when it has
    /// them — the raw set, never the text set, which may be another entry's.
    #[tokio::test]
    async fn an_unnamed_failure_is_left_in_place_by_its_own_bytes() {
        use crate::job_log::{open_log, LogLine};
        for (raw_left, text_left, logged_left) in [(true, false, true), (false, true, false)] {
            let dir = tempfile::tempdir().unwrap();
            let log = RunLog::new(
                Some(LogPlace {
                    dir: dir.path().to_path_buf(),
                    participant: "m1".into(),
                    keep: DEFAULT_KEEP,
                    finished: None,
                }),
                "0123456789abcdef0123456789abcdef",
            );
            log.start(Role::Initiator, RunInfo::default(), None);
            let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(
                log.audit_lane_at(End::Receiving).expect("a lane"),
            );
            let text = "dup\u{FFFD}.bin".to_string();
            drop(progress);
            let totals = RunTotals {
                files_failed: 1,
                failed_paths: vec![text.clone()],
                // log-named-text: by its own bytes, as a peer of one
                // contract carries them.
                failed_paths_raw: vec![b"dup\xfe.bin".to_vec()],
                left_in_place: if text_left {
                    vec![text.clone()]
                } else {
                    Vec::new()
                },
                left_in_place_raw: if raw_left {
                    vec![b"dup\xfe.bin".to_vec()]
                } else {
                    Vec::new()
                },
                ..RunTotals::default()
            };
            let report = log
                .close(Outcome::Failed, None, Some(totals))
                .await
                .expect("a report");
            let left: Vec<bool> = open_log(&report.path.expect("a log"))
                .unwrap()
                .filter_map(|line| match line.unwrap() {
                    LogLine::Event(event) => match event.body {
                        EventBody::FileFailed { left_in_place, .. } => left_in_place,
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert_eq!(left, [logged_left], "raw {raw_left}, text {text_left}");
        }
    }

    /// cr-ecm39-4: each pass's live events are named by the bytes heard on
    /// that pass's own lane. A byte-named file copied by one pass, and its
    /// text-named sibling of the same spelling failing on the next, are
    /// logged each as itself. Named by every pass's, the sibling's failure
    /// was logged as the byte-named file.
    #[tokio::test]
    async fn each_pass_names_its_own_files() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let text = "dup\u{FFFD}".to_string();
        let first = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        first
            .report_file_complete(crate::entry_name::EntryName::of(&text, Some(b"dup\xff")))
            .await;
        drop(first);
        let second = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        second
            .report_file_failed(text.clone(), "denied".into())
            .await;
        drop(second);
        let report = log
            .close(Outcome::Failed, None, None)
            .await
            .expect("a report");
        let named: Vec<(&'static str, Option<String>)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileCopied { raw, .. } => Some(("copied", raw)),
                    EventBody::FileFailed { raw, .. } => Some(("failed", raw)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            named,
            [
                ("copied", Some(crate::raw_name::escape_raw(b"dup\xff"))),
                ("failed", None),
            ]
        );
    }

    /// log-relay-cut: a lane the transfer still holds when the run closes is
    /// cut, and the log says it lost events as `log-incomplete`, which a
    /// retry reads — not only in a diagnostic's words.
    #[tokio::test(start_paused = true)]
    async fn a_lane_held_open_at_the_close_leaves_the_log_incomplete() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let held = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        let report = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        drop(held);
        // cr-ecm41-1: the caller is told, and the summary says it.
        assert!(!report.complete, "{report:?}");
        let bodies = |path: &std::path::Path| -> Vec<EventBody> {
            open_log(path)
                .unwrap()
                .filter_map(|line| match line {
                    Ok(LogLine::Event(event)) => Some(event.body),
                    _ => None,
                })
                .collect()
        };
        let cut = bodies(&report.path.expect("a log"));
        assert!(
            cut.iter()
                .any(|body| matches!(body, EventBody::LogIncomplete { .. })),
            "the cut marked"
        );
        assert!(
            cut.iter().any(
                |body| matches!(body, EventBody::Summary(summary) if !summary.all_events_logged)
            ),
            "its summary holds no evidence that every event is here"
        );
        // A run whose relay drained says so.
        let drained = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "1123456789abcdef0123456789abcdef",
        );
        drained.start(Role::Initiator, RunInfo::default(), None);
        let report = drained
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(report.complete, "{report:?}");
        assert!(
            bodies(&report.path.expect("a log")).iter().any(
                |body| matches!(body, EventBody::Summary(summary) if summary.all_events_logged)
            ),
            "its summary holds the evidence"
        );
    }

    /// What a finished log's summary says, and its report.
    fn summary_in(path: &std::path::Path) -> crate::job_log::Summary {
        use crate::job_log::{open_log, LogLine};
        open_log(path)
            .unwrap()
            .find_map(|line| match line {
                Ok(LogLine::Event(event)) => match event.body {
                    EventBody::Summary(summary) => Some(summary),
                    _ => None,
                },
                _ => None,
            })
            .expect("a summary")
    }

    /// cr-ecm42-3: a close dropped while it waits for the relay puts it back,
    /// and a close tried again waits for it: past the limit, the relay is cut
    /// and the log says so; drained, its event is there. Dropped with the
    /// first close, the relay was forgotten, and the second said every event
    /// had reached the log, with none of them in it.
    #[tokio::test(start_paused = true)]
    async fn a_close_tried_again_waits_for_the_relay_the_first_left() {
        let dir = tempfile::tempdir().unwrap();
        let place = || {
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            })
        };
        for (run_id, let_go) in [
            ("2123456789abcdef0123456789abcdef", false),
            ("3123456789abcdef0123456789abcdef", true),
        ] {
            let log = RunLog::new(place(), run_id);
            log.start(Role::Initiator, RunInfo::default(), None);
            let held = crate::remote::transfer::RemoteTransferProgress::audit_only(
                log.audit_lane_at(End::Receiving).expect("a lane"),
            );
            held.report_file_failed("a.txt", "denied".into()).await;
            let first = tokio::time::timeout(
                Duration::from_millis(1),
                log.close(Outcome::Failed, None, Some(RunTotals::default())),
            )
            .await;
            assert!(first.is_err(), "the first close interrupted");
            if let_go {
                drop(held);
                let report = log
                    .close(Outcome::Failed, None, Some(RunTotals::default()))
                    .await
                    .expect("a report");
                assert!(report.complete, "{report:?}");
                let path = report.path.expect("a log");
                assert!(summary_in(&path).all_events_logged);
                let failed = crate::job_log::open_log(&path).unwrap().any(|line| {
                    matches!(line, Ok(crate::job_log::LogLine::Event(event))
                        if matches!(event.body, EventBody::FileFailed { .. }))
                });
                assert!(failed, "the relay's event is in the log");
            } else {
                let report = log
                    .close(Outcome::Failed, None, Some(RunTotals::default()))
                    .await
                    .expect("a report");
                drop(held);
                assert!(!report.complete, "{report:?}");
                assert!(!summary_in(&report.path.expect("a log")).all_events_logged);
            }
        }
    }

    /// cr-ecm42-3: a relay stopped with its runtime lost its events, and a
    /// later lane's relay, chained after it, carries that on: the close is
    /// told the relay was cut. Waiting on the stopped one and going on, the
    /// chain was taken as drained.
    #[test]
    fn a_relay_stopped_with_its_runtime_is_not_taken_for_drained() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "4123456789abcdef0123456789abcdef",
        );
        let gone = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let earlier = gone.block_on(async {
            log.start(Role::Initiator, RunInfo::default(), None);
            log.audit_lane_at(End::Receiving).expect("a lane")
        });
        drop(gone);
        let here = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let report = here.block_on(async {
            let later = log.audit_lane_at(End::Receiving).expect("a lane");
            drop(later);
            drop(earlier);
            log.close(Outcome::Failed, None, Some(RunTotals::default()))
                .await
                .expect("a report")
        });
        assert!(!report.complete, "{report:?}");
        assert!(!summary_in(&report.path.expect("a log")).all_events_logged);
    }

    /// cr-ecm43-3: every close waits for every lane the log accepted. Two
    /// closes at once both wait, and the one that takes the log finds the
    /// lane's event there — taken by the first, the relay was not there for
    /// the second, which said every event had reached the log with none of
    /// them in it. A close cancelled leaves the newest relay where it is —
    /// it put its own back over a newer lane's — and a lane accepted while a
    /// close waits is waited for too. Once the log is closed, no lane is.
    #[tokio::test(start_paused = true)]
    async fn every_close_waits_for_every_lane_the_log_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let place = || {
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            })
        };
        let failures_in = |path: &std::path::Path| -> Vec<String> {
            crate::job_log::open_log(path)
                .unwrap()
                .filter_map(|line| match line {
                    Ok(crate::job_log::LogLine::Event(event)) => match event.body {
                        EventBody::FileFailed { path, .. } => Some(path),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let lane = |log: &RunLog| {
            crate::remote::transfer::RemoteTransferProgress::audit_only(
                log.audit_lane_at(End::Receiving).expect("a lane"),
            )
        };
        let closing = |log: &RunLog| {
            let log = log.clone();
            tokio::spawn(async move {
                log.close(Outcome::Failed, None, Some(RunTotals::default()))
                    .await
            })
        };
        let a_while = || tokio::time::sleep(Duration::from_millis(10));

        // Two closes at once.
        let log = RunLog::new(place(), "5123456789abcdef0123456789abcdef");
        log.start(Role::Initiator, RunInfo::default(), None);
        let held = lane(&log);
        held.report_file_failed("queued", "denied".into()).await;
        let (first, second) = (closing(&log), closing(&log));
        a_while().await;
        assert!(
            !first.is_finished() && !second.is_finished(),
            "both wait for the lane"
        );
        drop(held);
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert_eq!(
            usize::from(first.is_some()) + usize::from(second.is_some()),
            1,
            "one close takes the log"
        );
        let report = first.or(second).unwrap();
        assert!(report.complete, "{report:?}");
        let path = report.path.expect("a log");
        assert!(summary_in(&path).all_events_logged);
        assert_eq!(failures_in(&path), ["queued"]);
        assert!(log.audit_lane().is_none(), "no lane once the log is closed");

        // A close cancelled after a newer lane was accepted; a lane accepted
        // while the next close waits.
        let log = RunLog::new(place(), "6123456789abcdef0123456789abcdef");
        log.start(Role::Initiator, RunInfo::default(), None);
        let earlier = lane(&log);
        let mut cancelled = Box::pin(log.close(Outcome::Failed, None, Some(RunTotals::default())));
        tokio::select! {
            biased;
            _ = &mut cancelled => panic!("the close waits for the lane"),
            _ = std::future::ready(()) => {}
        }
        let later = lane(&log);
        drop(cancelled);
        let close = closing(&log);
        drop(earlier);
        a_while().await;
        assert!(
            !close.is_finished(),
            "the close waits for the lane accepted before the first was cancelled"
        );
        let latest = lane(&log);
        drop(later);
        a_while().await;
        assert!(
            !close.is_finished(),
            "and for the one accepted while it waits"
        );
        latest.report_file_failed("late", "denied".into()).await;
        drop(latest);
        let report = close.await.unwrap().expect("a report");
        assert!(report.complete, "{report:?}");
        let path = report.path.expect("a log");
        assert!(summary_in(&path).all_events_logged);
        assert_eq!(failures_in(&path), ["late"]);
    }

    /// log-events-before-start: events handed to a log before it is started
    /// are lost to it, and it says so — incomplete, its summary holding no
    /// evidence. The reviewer's: a lane opened before the start took one
    /// more failure than its queue holds, so that the relay had taken one
    /// before the log began; the log recorded none of them and said every
    /// event had reached it.
    #[tokio::test]
    async fn events_before_the_start_leave_the_log_incomplete() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "b123456789abcdef0123456789abcdef",
        );
        let early = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        let sent = AUDIT_LANE_DEPTH + 1;
        for n in 0..sent {
            early
                .report_file_failed(format!("file{n}"), "denied".into())
                .await;
        }
        drop(early);
        log.start(Role::Destination, RunInfo::default(), None);
        let report = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(!report.complete, "{report:?}");
        let path = report.path.expect("a log");
        assert!(!summary_in(&path).all_events_logged);
        let (mut recorded, mut marked) = (0, false);
        for line in open_log(&path).unwrap() {
            if let Ok(LogLine::Event(event)) = line {
                match event.body {
                    EventBody::FileFailed { .. } => recorded += 1,
                    EventBody::LogIncomplete { .. } => marked = true,
                    _ => {}
                }
            }
        }
        assert!(recorded < sent, "{recorded} of {sent}");
        assert!(marked, "the loss marked");

        // A log with no event before its start is whole, as before.
        let whole = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "c123456789abcdef0123456789abcdef",
        );
        let lane = whole.audit_lane_at(End::Receiving).expect("a lane");
        whole.start(Role::Destination, RunInfo::default(), None);
        let after = crate::remote::transfer::RemoteTransferProgress::audit_only(lane);
        after.report_file_failed("one", "denied".into()).await;
        drop(after);
        let report = whole
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(report.complete, "{report:?}");
        assert!(summary_in(&report.path.expect("a log")).all_events_logged);
    }

    /// log-close-of-another-run: a close ends the log it was asked to end,
    /// and no other. One left waiting on a held lane while another close
    /// ended the log, and the log then started again for the next run, ended
    /// that run's log — with the first run's outcome — and the next run's own
    /// close found none.
    #[tokio::test]
    async fn a_close_ends_only_the_log_it_was_asked_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "9123456789abcdef0123456789abcdef",
        );
        log.start(Role::Destination, RunInfo::default(), None);
        let held = log.audit_lane().expect("a lane");
        let mut waiting = Box::pin(log.close(
            Outcome::Failed,
            Some("the first run's".into()),
            Some(RunTotals::default()),
        ));
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("the close waits for the lane"),
            _ = std::future::ready(()) => {}
        }
        drop(held);
        let first = log
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("the first run's log");
        assert!(first.complete, "{first:?}");
        log.start(
            Role::Destination,
            RunInfo::default(),
            Some(crate::job_log::RunTag {
                run_id: "a123456789abcdef0123456789abcdef".into(),
                attempt: 1,
            }),
        );
        assert!(
            waiting.await.is_none(),
            "the close left waiting ends no other run's log"
        );
        let second = log
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("the second run's own close ends its log");
        let path = second.path.expect("a log");
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("a123456789abcdef0123456789abcdef"));
        let ended = crate::job_log::open_log(&path)
            .unwrap()
            .find_map(|line| match line {
                Ok(crate::job_log::LogLine::Event(event)) => match event.body {
                    EventBody::RunEnd { outcome, .. } => Some(outcome),
                    _ => None,
                },
                _ => None,
            });
        assert_eq!(ended, Some(Outcome::Ok), "ended as its own run ended");
    }

    /// log-restart-after-cut: a log started again is whole on its own. One
    /// whose relay was cut at its close, then started again for another run
    /// with a lane of its own, holds that run's every event and says so:
    /// chained after the cut relay, the new lane's was not taken for
    /// drained, and the new log was called incomplete.
    #[tokio::test(start_paused = true)]
    async fn a_log_started_again_after_a_cut_is_whole_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "7123456789abcdef0123456789abcdef",
        );
        log.start(Role::Destination, RunInfo::default(), None);
        let held = log.audit_lane().expect("a lane");
        let cut = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(!cut.complete, "{cut:?}");
        drop(held);
        log.start(
            Role::Destination,
            RunInfo::default(),
            Some(crate::job_log::RunTag {
                run_id: "8123456789abcdef0123456789abcdef".into(),
                attempt: 1,
            }),
        );
        let fresh = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane().expect("a lane"),
        );
        fresh.report_file_failed("only", "denied".into()).await;
        drop(fresh);
        let again = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(again.complete, "{again:?}");
        let path = again.path.expect("a log");
        assert!(summary_in(&path).all_events_logged);
        let failed = crate::job_log::open_log(&path)
            .unwrap()
            .filter(|line| {
                matches!(line, Ok(crate::job_log::LogLine::Event(event))
                    if matches!(event.body, EventBody::FileFailed { .. }))
            })
            .count();
        assert_eq!(failed, 1, "its own event");
    }

    /// The files a finished log names failed, in order.
    fn failures_in(path: &std::path::Path) -> Vec<String> {
        crate::job_log::open_log(path)
            .unwrap()
            .filter_map(|line| match line {
                Ok(crate::job_log::LogLine::Event(event)) => match event.body {
                    EventBody::FileFailed { path, .. } => Some(path),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn bodies_in(path: &std::path::Path) -> Vec<EventBody> {
        crate::job_log::open_log(path)
            .unwrap()
            .filter_map(|line| match line {
                Ok(crate::job_log::LogLine::Event(event)) => Some(event.body),
                _ => None,
            })
            .collect()
    }

    fn here(dir: &std::path::Path) -> Option<LogPlace> {
        Some(LogPlace {
            dir: dir.to_path_buf(),
            participant: "m1".into(),
            keep: DEFAULT_KEEP,
            finished: None,
        })
    }

    fn next_run(run_id: &str) -> Option<RunTag> {
        Some(RunTag {
            run_id: run_id.into(),
            attempt: 1,
        })
    }

    /// cr-jlr1-3: a lane delivers to the run that opened it and to no other.
    /// The reviewer's: two lanes, the older held through the close's limit;
    /// the close cut the newer relay, the older ran on, and once the log was
    /// started again for the next run, the older lane's failure was written
    /// into that run's log — whose summary said every event had reached it.
    #[tokio::test(start_paused = true)]
    async fn a_lane_delivers_only_to_the_run_that_opened_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(here(dir.path()), "d123456789abcdef0123456789abcdef");
        log.start(Role::Destination, RunInfo::default(), None);
        let older = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane().expect("a lane"),
        );
        drop(log.audit_lane().expect("a second lane"));
        let first = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("the first run's log");
        assert!(!first.complete, "cut at the limit: {first:?}");
        log.start(
            Role::Destination,
            RunInfo::default(),
            next_run("d223456789abcdef0123456789abcdef"),
        );
        older.report_file_failed("old.txt", "denied".into()).await;
        drop(older);
        // Under the paused clock, every task runs until it waits: the older
        // relay hands on what it was given before this returns.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let second = log
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("the second run's log");
        let path = second.path.clone().expect("a log");
        assert!(
            failures_in(&path).is_empty(),
            "no other run's failure: {:?}",
            failures_in(&path)
        );
        assert!(second.complete, "{second:?}");
        assert!(summary_in(&path).all_events_logged);
    }

    /// cr-jlr1-3: a close waits on, and cuts, only its own run's relay. The
    /// reviewer's: a close of the first run left waiting while another
    /// ended that run; the log started again for the next run, with a live
    /// lane; the first close, woken, waited on that lane's relay until its
    /// own limit and cut it — the next run's log lost its failure, and was
    /// called incomplete.
    #[tokio::test(start_paused = true)]
    async fn a_close_waits_on_and_cuts_only_its_own_runs_relay() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(here(dir.path()), "e123456789abcdef0123456789abcdef");
        log.start(Role::Destination, RunInfo::default(), None);
        let held = log.audit_lane().expect("a lane");
        let mut pending = Box::pin(log.close(
            Outcome::Failed,
            Some("the first run's".into()),
            Some(RunTotals::default()),
        ));
        tokio::select! {
            biased;
            _ = &mut pending => panic!("the close waits for the lane"),
            _ = std::future::ready(()) => {}
        }
        drop(held);
        let first = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("the first run's log");
        assert!(first.complete, "{first:?}");
        log.start(
            Role::Destination,
            RunInfo::default(),
            next_run("e223456789abcdef0123456789abcdef"),
        );
        let live = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane().expect("a lane"),
        );
        assert!(
            pending.await.is_none(),
            "the close left waiting ends nothing"
        );
        live.report_file_failed("live.txt", "denied".into()).await;
        drop(live);
        let second = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("the second run's log");
        assert!(second.complete, "its relay drained: {second:?}");
        let path = second.path.expect("a log");
        assert_eq!(failures_in(&path), ["live.txt"]);
        assert!(summary_in(&path).all_events_logged);
    }

    /// cr-jlr1-3: a log started again begins with a state of its own — no
    /// failed-file list, no planned totals, no disposition of the run before
    /// it. The reviewer's: the first run's noted totals, superseded at its
    /// close by the totals the close was given, stayed, and the next run,
    /// closed with none, named the first run's failed file as its own.
    #[tokio::test]
    async fn a_log_started_again_begins_with_a_state_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(here(dir.path()), "f123456789abcdef0123456789abcdef");
        log.set_disposition(Disposition::DryRun);
        log.start(Role::Destination, RunInfo::default(), None);
        let lane = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane().expect("a lane"),
        );
        lane.report_manifest_batch(7, 70);
        drop(lane);
        log.note_totals(RunTotals {
            files_failed: 1,
            failed_paths: vec!["stale.txt".into()],
            ..RunTotals::default()
        });
        let first = log
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("the first run's log");
        let path = first.path.expect("a log");
        assert!(failures_in(&path).is_empty(), "the close's own totals");
        log.start(
            Role::Destination,
            RunInfo::default(),
            next_run("f223456789abcdef0123456789abcdef"),
        );
        assert_eq!(log.noted_files_failed(), 0, "no totals of the run before");
        let second = log
            .close(Outcome::Ok, None, None)
            .await
            .expect("the second run's log");
        let path = second.path.expect("a log");
        assert!(
            failures_in(&path).is_empty(),
            "no failed file of the run before: {:?}",
            failures_in(&path)
        );
        for body in bodies_in(&path) {
            match body {
                EventBody::Summary(summary) => panic!("the run before's summary: {summary:?}"),
                EventBody::Diagnostic { message } if message.starts_with("planned:") => {
                    panic!("the run before's plan: {message}")
                }
                EventBody::RunEnd { detail, .. } => {
                    assert_eq!(detail, None, "the run before's disposition")
                }
                _ => {}
            }
        }
    }

    /// cr-jlr1-4: an event recorded directly before the log starts is lost
    /// to it, as a lane's is, and the log says so — incomplete, its summary
    /// holding no evidence, the loss marked. The reviewer's: a failure
    /// recorded before the start was dropped, and both the close's report
    /// and the summary on disk said every event had reached the log. One
    /// recorded after the start is in the log, which is whole; one recorded
    /// after the close is the closed log's, and a log started again after it
    /// is whole.
    #[tokio::test]
    async fn a_direct_record_before_the_start_leaves_the_log_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let failed = |path: &str| EventBody::FileFailed {
            path: path.into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        };
        let log = RunLog::new(here(dir.path()), "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4");
        log.record(failed("early.txt")).await;
        log.start(Role::Initiator, RunInfo::default(), None);
        let report = log
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(!report.complete, "{report:?}");
        let path = report.path.expect("a log");
        assert!(!summary_in(&path).all_events_logged);
        assert!(
            bodies_in(&path)
                .iter()
                .any(|body| matches!(body, EventBody::LogIncomplete { .. })),
            "the loss marked"
        );

        let whole = RunLog::new(here(dir.path()), "b1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4");
        whole.start(Role::Initiator, RunInfo::default(), None);
        whole.record(failed("in.txt")).await;
        let report = whole
            .close(Outcome::Failed, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(report.complete, "{report:?}");
        let path = report.path.expect("a log");
        assert_eq!(failures_in(&path), ["in.txt"]);
        assert!(summary_in(&path).all_events_logged);

        whole.record(failed("late.txt")).await;
        whole.start(
            Role::Initiator,
            RunInfo::default(),
            next_run("c1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4"),
        );
        let again = whole
            .close(Outcome::Ok, None, Some(RunTotals::default()))
            .await
            .expect("a report");
        assert!(again.complete, "{again:?}");
        assert!(failures_in(&again.path.expect("a log")).is_empty());
    }

    /// log-named-text: a failure the account names by its text alone is a
    /// text name, logged as one — not by the bytes heard live for its
    /// spelling, which are another file's (a sibling the run sent). Named by
    /// them, a vanished `dup` + U+FFFD was logged as `dup` + byte `FF`, and a
    /// retry from the log asked for the file that had landed.
    #[tokio::test]
    async fn a_text_failure_is_not_named_by_another_files_bytes() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        let text = "dup\u{FFFD}".to_string();
        // A sibling of its spelling, by its own bytes, was sent.
        progress
            .report_file_complete(crate::entry_name::EntryName::of(&text, Some(b"dup\xff")))
            .await;
        drop(progress);
        let totals = RunTotals {
            files_failed: 1,
            failed_paths: vec![text.clone()],
            failures: vec![FileFailure {
                relative_path: text.clone(),
                reason: "source: missing at retry".into(),
                ..FileFailure::default()
            }],
            ..RunTotals::default()
        };
        let report = log
            .close(Outcome::Failed, None, Some(totals))
            .await
            .expect("a report");
        let failed: Vec<(String, Option<String>)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileFailed { path, raw, .. } => Some((path, raw)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(failed, [(text, None)]);
    }

    /// Review cr-jl3afix2-1: a failure named live hides no other failure
    /// of its text — the second entry the summary names, with its own
    /// bytes, is logged too — and is not logged twice.
    #[tokio::test]
    async fn a_live_failure_hides_no_other_failure_of_its_text() {
        use crate::job_log::{open_log, LogLine};
        let dir = tempfile::tempdir().unwrap();
        let log = RunLog::new(
            Some(LogPlace {
                dir: dir.path().to_path_buf(),
                participant: "m1".into(),
                keep: DEFAULT_KEEP,
                finished: None,
            }),
            "0123456789abcdef0123456789abcdef",
        );
        log.start(Role::Initiator, RunInfo::default(), None);
        let progress = crate::remote::transfer::RemoteTransferProgress::audit_only(
            log.audit_lane_at(End::Receiving).expect("a lane"),
        );
        let text = "dup\u{FFFD}.bin".to_string();
        // The first entry fails during the transfer, by its own bytes.
        progress
            .report_file_failed(
                crate::entry_name::EntryName::of(&text, Some(b"dup\xfe.bin")),
                "denied".into(),
            )
            .await;
        drop(progress);
        let totals = RunTotals {
            files_failed: 2,
            failed_paths: vec![text.clone()],
            failures: vec![
                // log-named-text: each by its own bytes, as a peer of one
                // contract carries them.
                FileFailure {
                    relative_path: text.clone(),
                    reason: "denied".into(),
                    raw_relative_path: Some(b"dup\xfe.bin".to_vec()),
                    left_in_place: false,
                    path_shortened: false,
                    left_unknown: false,
                    unread: false,
                    same_file_as: None,
                    entry_kind: Default::default(),
                    link_failure: crate::generated::LinkFailure::None,
                },
                FileFailure {
                    relative_path: text.clone(),
                    reason: "duplicate".into(),
                    raw_relative_path: Some(b"dup\xff.bin".to_vec()),
                    left_in_place: false,
                    path_shortened: false,
                    left_unknown: false,
                    unread: false,
                    same_file_as: None,
                    entry_kind: Default::default(),
                    link_failure: crate::generated::LinkFailure::None,
                },
            ],
            ..RunTotals::default()
        };
        let report = log
            .close(Outcome::Failed, None, Some(totals))
            .await
            .expect("a report");
        let failed: Vec<(String, Option<String>)> = open_log(&report.path.expect("a log"))
            .unwrap()
            .filter_map(|line| match line.unwrap() {
                LogLine::Event(event) => match event.body {
                    EventBody::FileFailed { reason, raw, .. } => Some((reason, raw)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            failed,
            [
                (
                    "denied".to_string(),
                    Some(crate::raw_name::escape_raw(b"dup\xfe.bin"))
                ),
                (
                    "duplicate".to_string(),
                    Some(crate::raw_name::escape_raw(b"dup\xff.bin"))
                ),
            ]
        );
    }
}
