//! This command's run (JOB_LOGS jl-2, jl-3): the run ID made where the
//! command is typed and sent with every session it opens, so every machine
//! involved logs the run under one ID; the numbering of those sessions; the
//! command's own log — the initiator's — in the per-user folder; and the
//! run's job record there: its spec (what to run again) and its record
//! (how this run went).
//!
//! JOB_LOGS jl-5 (FAST): none of it is on the command's clock. Starting
//! touches no disk: this machine's folder and settings are read, an
//! earlier command's log finished, and the record written on two threads
//! of their own while the transfer goes; the log's events wait in its
//! bounded queue meanwhile. At the end the log and the record are finished
//! at the same time. The one read left on the clock is a `--files-from`
//! list's, taken before the transfer can write it (review cr-jl5-1).

use crate::cli::TransferArgs;
use blit_core::config;
use blit_core::endpoints::{parse_transfer_endpoint, Endpoint};
use blit_core::job_log::{self, EventBody, Outcome, Role, RunInfo, RunTag};
use blit_core::job_record::{
    self, Failure, JobFile, JobSpec, LiveRun, NoteChange, RunRecord, RunState, RunStore, SavedJobs,
    SpecEndpoint, SpecOptions,
};
use blit_core::remote::transfer::RemoteTransferProgress;
use blit_core::remote::RemotePath;
use blit_core::run_log::{Disposition, End, LogPlace, RunLog, RunTotals};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// One copy, mirror or move command's run, shared by every pass and every
/// `--retry` rerun of it (clones share it).
#[derive(Clone)]
pub struct CommandRun {
    inner: Arc<Inner>,
}

struct Inner {
    run_id: String,
    /// Sessions opened so far.
    sessions: AtomicU32,
    log: RunLog,
    /// How the run ended, when a route says so before it returns.
    ending: Mutex<Option<Ending>>,
    /// The start's own thread — this machine, the run's record — until
    /// [`CommandRun::settle_start`] joins it.
    starting: Mutex<Option<std::thread::JoinHandle<Started>>>,
    /// What the start found, once joined.
    started: tokio::sync::OnceCell<Started>,
    /// The run's final account, for its record.
    totals: Mutex<Option<RunTotals>>,
    source_removed: AtomicBool,
    /// cr-ecm13-2: whether the source went under the destination by its
    /// name, once the command's arguments were read.
    destination_nested: Mutex<Option<bool>>,
    /// The run is made of parts whose accounts add up (review cr-jl4-1).
    parts: AtomicBool,
    /// Whether the run writes what it moves (review cr-jl2-1).
    disposition: Disposition,
    /// cancelled-record-zero-counts: the ends this command's lanes watch —
    /// the one that sends, the one that writes here.
    sends: AtomicBool,
    writes_here: AtomicBool,
}

/// cancelled-record-zero-counts: what a run that ended before its end had
/// done, for its record and its last words: known — from the destination
/// that said it, or from this end's own events where this end wrote — or
/// not. (Boxed: an account is large beside the word that none is known.)
#[derive(Clone, Debug, PartialEq, Eq)]
enum SoFar {
    Known(Box<RunTotals>),
    NotKnown,
}

/// Where a run comes from, for its record (JOB_LOGS jl-3b, jl-4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOrigin {
    /// The saved job it runs (`blit jobs run <name>`).
    pub saved_job: Option<String>,
    /// The run it retries and that run's attempt (`blit jobs retry`): this
    /// run is the next attempt.
    pub parent: Option<(String, u32)>,
}

/// cancel-has-no-kind: what the command says of a cancelled run.
pub const CANCELLED_LINE: &str = "the transfer was cancelled on the daemon";

/// How a route said the run ended.
enum Ending {
    Interrupted(String),
    /// Went on on `daemon` as its job `job_id`.
    Detached {
        daemon: String,
        job_id: String,
    },
}

/// What a run's start found, off the command's clock (JOB_LOGS jl-5).
struct Started {
    /// The run's job record, when one could be kept.
    record: Mutex<Option<Recorded>>,
    /// Why it could not, when it could not.
    unkept: Option<String>,
    /// The per-user folder and the run store, for `--save`/`--export`.
    config_dir: Option<PathBuf>,
    store: Option<RunStore>,
    /// Warnings for stderr, said when the command ends: while it runs, the
    /// live progress row may own stderr (clp-2, review cr-ls1-3).
    warnings: Mutex<Vec<String>>,
}

impl Started {
    /// A start that found no machine and kept no record, and why.
    fn unkept(why: Option<String>, warnings: Vec<String>) -> Self {
        Self {
            record: Mutex::new(None),
            unkept: why,
            config_dir: None,
            store: None,
            warnings: Mutex::new(warnings),
        }
    }
}

/// A run's record in the store, its command going.
struct Recorded {
    store: RunStore,
    spec: JobSpec,
    record: RunRecord,
    keep: usize,
    /// Held while the command goes.
    _live: LiveRun,
}

impl std::fmt::Debug for CommandRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CommandRun({})", self.inner.run_id)
    }
}

/// This machine as the CLI keeps it: the per-user folder, its ID and
/// settings.
#[derive(Clone)]
struct Machine {
    config_dir: PathBuf,
    id: String,
    keep: usize,
}

impl CommandRun {
    /// Start this command's run, its log and its job record in the per-user
    /// folder, after finishing any log an earlier, killed command left
    /// there. `None` only when the system cannot make a random ID; a log or
    /// record that cannot be kept is skipped with a warning — neither ever
    /// stops a command.
    ///
    /// JOB_LOGS jl-5 (FAST): returns at once, touching no disk. The log's
    /// thread finds this machine and the log's place; a thread of the
    /// start's own, handed the machine, writes the run's spec and record.
    /// Their warnings are said at [`finish`](Self::finish).
    ///
    /// `origin` says what the run runs: a saved job, a retry of a run.
    pub fn start(verb: &str, args: &TransferArgs, origin: RunOrigin) -> Option<Self> {
        let run_id = job_log::new_run_id().ok()?;
        // Review cr-jl5-2: the record's start is the command's, taken
        // before the log starts, not when its thread gets to writing it.
        let started_ms = now_ms();
        let log = RunLog::new(None, &run_id);
        // Review cr-jl2-1: a dry run or a null-sink run writes nothing, and
        // its log must not say otherwise.
        let disposition = if args.dry_run {
            Disposition::DryRun
        } else if args.null {
            Disposition::Discarded
        } else {
            Disposition::Written
        };
        log.set_disposition(disposition);
        let (machine_tx, machine_rx) = std::sync::mpsc::sync_channel(1);
        let starting = {
            let (verb, args, run_id) = (verb.to_string(), args.clone(), run_id.clone());
            std::thread::Builder::new()
                .name("blit-job-record".into())
                .spawn(move || {
                    // No machine comes when the log's thread could not start.
                    let (machine, mut warnings): (Option<Machine>, Vec<String>) =
                        machine_rx.recv().unwrap_or_default();
                    let Some(machine) = machine else {
                        return Started::unkept(
                            Some("this machine's folder or ID cannot be had".into()),
                            warnings,
                        );
                    };
                    let (recorded, unkept) = begin_record(
                        &machine,
                        &verb,
                        &args,
                        &run_id,
                        started_ms,
                        origin,
                        &mut warnings,
                    );
                    Started {
                        record: Mutex::new(recorded),
                        unkept,
                        store: Some(RunStore::new(runs_dir(&machine.config_dir))),
                        config_dir: Some(machine.config_dir),
                        warnings: Mutex::new(warnings),
                    }
                })
        };
        let (starting, started) = match starting {
            Ok(thread) => (Some(thread), tokio::sync::OnceCell::new()),
            Err(error) => {
                let why = format!("could not start keeping it: {error}");
                let warning = format!("blit: warning: this run's job is not kept: {why}");
                (
                    None,
                    tokio::sync::OnceCell::new_with(Some(Started::unkept(
                        Some(why),
                        vec![warning],
                    ))),
                )
            }
        };
        log.start_with(
            Role::Initiator,
            RunInfo {
                verb: verb.to_string(),
                source: args.source.clone(),
                destination: args.destination.clone(),
                options: option_words(args),
                job_id: None,
            },
            Some(RunTag {
                run_id: run_id.clone(),
                attempt: 1,
            }),
            move || {
                let mut warnings = Vec::new();
                let machine = this_machine(&mut warnings);
                // The record starts now, beside the log.
                let _ = machine_tx.send((machine.clone(), warnings));
                let machine = machine?;
                Some(LogPlace {
                    dir: logs_dir(&machine.config_dir),
                    participant: machine.id,
                    keep: machine.keep,
                    finished: None,
                })
            },
        );
        if args.verbose && !args.json {
            eprintln!("blit: job {run_id} (`blit jobs log {run_id}` shows its log)");
        }
        Some(Self {
            inner: Arc::new(Inner {
                run_id,
                sessions: AtomicU32::new(0),
                log,
                ending: Mutex::new(None),
                starting: Mutex::new(starting),
                started,
                totals: Mutex::new(None),
                source_removed: AtomicBool::new(false),
                destination_nested: Mutex::new(None),
                parts: AtomicBool::new(false),
                disposition,
                sends: AtomicBool::new(false),
                writes_here: AtomicBool::new(false),
            }),
        })
    }

    /// What the start found: its thread joined the first time, off the
    /// async workers.
    async fn settle_start(&self) -> &Started {
        self.inner
            .started
            .get_or_init(|| async {
                let Some(thread) = lock(&self.inner.starting).take() else {
                    return Started::unkept(None, Vec::new());
                };
                match tokio::task::spawn_blocking(move || thread.join()).await {
                    Ok(Ok(started)) => started,
                    _ => {
                        Started::unkept(Some("keeping it stopped unexpectedly".into()), Vec::new())
                    }
                }
            })
            .await
    }

    /// The run's ID.
    pub fn run_id(&self) -> &str {
        &self.inner.run_id
    }

    /// A run that keeps no log, for tests.
    #[cfg(test)]
    pub fn unlogged() -> Self {
        let run_id = job_log::new_run_id().expect("a run ID");
        Self {
            inner: Arc::new(Inner {
                log: RunLog::new(None, &run_id),
                run_id,
                sessions: AtomicU32::new(0),
                ending: Mutex::new(None),
                starting: Mutex::new(None),
                started: tokio::sync::OnceCell::new_with(Some(Started::unkept(None, Vec::new()))),
                totals: Mutex::new(None),
                source_removed: AtomicBool::new(false),
                destination_nested: Mutex::new(None),
                parts: AtomicBool::new(false),
                disposition: Disposition::Written,
                sends: AtomicBool::new(false),
                writes_here: AtomicBool::new(false),
            }),
        }
    }

    /// `--save NAME` (JOB_LOGS jl-3b): keep this command's job as the
    /// saved job `name`, before it runs, its note as `note` asks (LIST_JOBS
    /// rule 12). An error when the job cannot be kept — the person asked
    /// for it.
    pub async fn save_as(&self, name: &str, note: NoteChange, quiet: bool) -> eyre::Result<()> {
        let started = self.settle_start().await;
        let spec = {
            let mut record = lock(&started.record);
            let recorded = record.as_mut().ok_or_else(|| {
                eyre::eyre!(
                    "this command cannot be saved as a job: {}",
                    started.unkept.as_deref().unwrap_or("its job is not kept")
                )
            })?;
            recorded.record.saved_job = Some(name.to_string());
            recorded.spec.clone()
        };
        let config_dir = started
            .config_dir
            .clone()
            .ok_or_else(|| eyre::eyre!("this machine's folder cannot be had"))?;
        let name_owned = name.to_string();
        let given = note != NoteChange::Keep;
        let saved = tokio::task::spawn_blocking(move || {
            SavedJobs::new(saved_dir(&config_dir)).save(&name_owned, &spec, note)
        })
        .await??;
        if !quiet {
            let replacing = if saved.replaced {
                " (replacing the job saved under that name before)"
            } else {
                ""
            };
            eprintln!("blit: saved job {name}{replacing}; `blit jobs run {name}` runs it again");
            for line in crate::jobs::saved_note_lines(name, &saved, given) {
                eprintln!("blit: {}", lower_first(&line));
            }
        }
        Ok(())
    }

    /// `--export FILE` (JOB_LOGS jl-3b): write this command's job, and how
    /// its run went, to `file` — after [`finish`](Self::finish).
    pub async fn export_to(&self, file: &Path, quiet: bool) -> eyre::Result<()> {
        let started = self.settle_start().await;
        let store = started.store.clone().ok_or_else(|| {
            eyre::eyre!(
                "this command's job cannot be exported: {}",
                started.unkept.as_deref().unwrap_or("its job is not kept")
            )
        })?;
        let (run_id, file_owned) = (self.inner.run_id.clone(), file.to_path_buf());
        tokio::task::spawn_blocking(move || -> eyre::Result<()> {
            let (spec, record) = store
                .load(&run_id)
                .map_err(|error| eyre::eyre!("this command's job cannot be exported: {error}"))?;
            let job = JobFile::new(record.saved_job.clone(), spec, Some(record));
            job_record::write_document(&file_owned, &job)
                .map_err(|error| eyre::eyre!("writing {}: {error}", file_owned.display()))
        })
        .await??;
        if !quiet {
            sayln!("blit: wrote this job to {}", blit_core::shown::path(file));
        }
        Ok(())
    }

    /// The tag for the next session this run opens: its number counts every
    /// session of the run from 1 — the main pass, each retry session, each
    /// `--retry` rerun — so no two share a daemon's log key.
    pub fn next_session(&self) -> RunTag {
        RunTag {
            run_id: self.inner.run_id.clone(),
            attempt: self.inner.sessions.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    /// A progress handle that also feeds this run's log from `end` of the
    /// transfer: `progress` with a fresh audit lane attached, or a log-only
    /// handle when there is no live display. `progress` unchanged when the
    /// run keeps no log.
    pub fn with_log(
        &self,
        progress: Option<RemoteTransferProgress>,
        end: End,
    ) -> Option<RemoteTransferProgress> {
        match end {
            End::Sending => &self.inner.sends,
            End::Receiving => &self.inner.writes_here,
        }
        .store(true, Ordering::Relaxed);
        let Some(audit) = self.inner.log.audit_lane_at(end) else {
            return progress;
        };
        Some(match progress {
            Some(progress) => progress.with_audit(audit),
            None => RemoteTransferProgress::audit_only(audit),
        })
    }

    /// Record a line in the run's log now, in order with the transfer's.
    pub async fn record(&self, body: EventBody) {
        self.inner.log.record(body).await;
    }

    /// A diagnostic for the run's log, recorded at its close.
    pub fn note(&self, line: String) {
        self.inner.log.note(line);
    }

    /// The run's final account, across every pass — added to the parts'
    /// before it when the run is made of parts.
    pub fn note_totals(&self, totals: RunTotals) {
        let mut noted = lock(&self.inner.totals);
        let totals = match (noted.take(), self.inner.parts.load(Ordering::Relaxed)) {
            (Some(mut earlier), true) => {
                earlier.merge(totals);
                earlier
            }
            _ => totals,
        };
        *noted = Some(totals.clone());
        self.inner.log.note_totals(totals);
    }

    /// The run is made of parts, each a transfer of its own (review
    /// cr-jl4-1); their accounts add up.
    pub fn add_up_parts(&self) {
        self.inner.parts.store(true, Ordering::Relaxed);
    }

    /// Where the run writes (cr-ecm13-2): under the destination by the
    /// source's name, or not. Kept in the run's record for its retry.
    pub fn note_destination_nested(&self, nested: bool) {
        *self
            .inner
            .destination_nested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(nested);
    }

    /// A move removed its source.
    pub fn note_source_removed(&self, source: &str) {
        self.inner.source_removed.store(true, Ordering::Relaxed);
        self.note(format!("move: removed the source {source}"));
    }

    /// The run went on on `daemon` (`host:port`) as its job `job_id` after
    /// this command returns (`--detach`).
    pub fn note_detached(&self, daemon: &str, job_id: &str) {
        *lock(&self.inner.ending) = Some(Ending::Detached {
            daemon: daemon.to_string(),
            job_id: job_id.to_string(),
        });
    }

    /// The run stopped on Ctrl-C.
    pub fn note_interrupted(&self, detail: String) {
        *lock(&self.inner.ending) = Some(Ending::Interrupted(detail));
    }

    /// Close the run's log, and finish its record, with how the command
    /// ended.
    pub async fn finish(&self, result: &eyre::Result<ExitCode>) {
        let ending = lock(&self.inner.ending).take();
        // retry-of-unfinished-run-noop: the run reached its end when its
        // command returned what it did — an exit status, failures listed —
        // and no route said it stopped first. An error is a run that
        // stopped before its end; Ctrl-C is one too.
        let reached_end = ending.is_none() && result.is_ok();
        let (outcome, detail) = match (&ending, result) {
            (Some(Ending::Interrupted(detail)), _) => (Outcome::Interrupted, Some(detail.clone())),
            (Some(Ending::Detached { daemon, job_id }), _) => (
                Outcome::Detached,
                Some(format!(
                    "runs on {daemon} as job {job_id} (`blit jobs log {daemon} {job_id}`)"
                )),
            ),
            // cancel-has-no-kind: a cancel is a run's outcome of its own,
            // told by its kind; it needs no words.
            (None, Err(error)) if blit_core::transfers::failures::cancelled(error) => {
                (Outcome::Cancelled, None)
            }
            (None, Err(error)) => (Outcome::Failed, Some(format!("{error:#}"))),
            // TREE_FIDELITY D9 (slice 4): told as its exit status tells it —
            // a run that left what its source held and it did not carry is
            // not `ok`, as one whose file failed is not.
            (None, Ok(_)) => skipped_too(
                Outcome::of_an_ended_run(
                    self.inner.log.noted_files_failed(),
                    &self.inner.log.noted_not_carried(),
                ),
                self.inner.log.noted_entries_skipped(),
            ),
        };
        let closing = self
            .inner
            .log
            .prepare_close(outcome, detail.clone(), None)
            .await;
        // cancelled-record-zero-counts: a run that ended before its end has
        // no summary; what it did up to then is its account.
        let so_far = (!reached_end
            && !matches!(ending, Some(Ending::Detached { .. }))
            && lock(&self.inner.totals).is_none())
        .then(|| self.so_far(result, closing.as_ref()));
        let started = self.settle_start().await;
        for warning in std::mem::take(&mut *lock(&started.warnings)) {
            sayln!("{warning}");
        }
        if self.inner.sessions.load(Ordering::Relaxed) > 0 {
            // cancel-has-no-kind: a cancel said in its own words, by its kind
            // — the command's error is not said after it (`run_command`).
            let how = if outcome == Outcome::Cancelled {
                format!("{CANCELLED_LINE}; ")
            } else {
                String::new()
            };
            match &so_far {
                Some(SoFar::Known(totals)) => sayln!(
                    "blit: {how}before it stopped: {} copied, {} deleted, {} failed",
                    totals.files_copied,
                    totals.files_deleted,
                    totals.files_failed
                ),
                Some(SoFar::NotKnown) => {
                    sayln!("blit: {how}what landed before it stopped is not known")
                }
                None if outcome == Outcome::Cancelled => sayln!("blit: {CANCELLED_LINE}"),
                None => {}
            }
        }
        let recorded = lock(&started.record).take();
        // JOB_LOGS jl-5 (FAST): the log and the record finish at once.
        let log = async {
            match closing {
                Some(closing) => closing.finish().await,
                None => None,
            }
        };
        let (report, ()) = tokio::join!(
            log,
            self.close_record(recorded, ending, outcome, detail, reached_end, so_far)
        );
        if let Some(report) = report {
            if !report.complete {
                sayln!(
                    "blit: this run's log is incomplete: {}",
                    report.problem.unwrap_or_default()
                );
            }
        }
    }

    /// cancelled-record-zero-counts: what a run that ended before its end
    /// had done, from the same facts a finished run's account comes from:
    /// the destination's own — the daemon's, said as the transfer ended
    /// (`AccountSoFar`), or this end's events where this end wrote. A run
    /// whose sending end sent nothing landed nothing. Anything else is not
    /// known.
    fn so_far(
        &self,
        result: &eyre::Result<ExitCode>,
        closing: Option<&blit_core::run_log::ClosingLog>,
    ) -> SoFar {
        if let Some(said) = result
            .as_ref()
            .err()
            .and_then(blit_core::transfers::failures::account_so_far)
        {
            return SoFar::Known(Box::new(RunTotals {
                files_copied: said.files_copied,
                files_deleted: said.entries_deleted,
                files_failed: said.files_failed,
                bytes_copied: said.bytes_copied,
                ..RunTotals::default()
            }));
        }
        let sends = self.inner.sends.load(Ordering::Relaxed);
        let writes_here = self.inner.writes_here.load(Ordering::Relaxed);
        let Some(tally) = closing.and_then(blit_core::run_log::ClosingLog::tally) else {
            return SoFar::NotKnown;
        };
        if writes_here && !sends {
            return SoFar::Known(Box::new(RunTotals {
                files_copied: tally.files_copied,
                files_deleted: tally.files_deleted,
                files_failed: tally.files_failed(),
                bytes_copied: tally.bytes_copied,
                ..RunTotals::default()
            }));
        }
        if sends && !writes_here && !tally.sent_any {
            return SoFar::Known(Box::default());
        }
        SoFar::NotKnown
    }

    /// Finish the run's record, when one is kept, with how it ended.
    async fn close_record(
        &self,
        recorded: Option<Recorded>,
        ending: Option<Ending>,
        outcome: Outcome,
        mut detail: Option<String>,
        reached_end: bool,
        so_far: Option<SoFar>,
    ) {
        let Some(recorded) = recorded else {
            return;
        };
        let mut totals = lock(&self.inner.totals).take();
        let counts_not_known = matches!(so_far, Some(SoFar::NotKnown));
        if let Some(SoFar::Known(so_far)) = so_far {
            totals.get_or_insert(*so_far);
        }
        // Review cr-jl2-1: a run that wrote nothing copied nothing.
        if let Some(said) = self.inner.disposition.nothing_written() {
            if let Some(totals) = totals.as_mut() {
                totals.files_copied = 0;
                totals.files_deleted = 0;
                totals.bytes_copied = 0;
            }
            if detail.is_none() {
                detail = Some(said.to_string());
            }
        }
        let source_removed = self.inner.source_removed.load(Ordering::Relaxed);
        let destination_nested = *self
            .inner
            .destination_nested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = tokio::task::spawn_blocking(move || {
            finish_record(
                recorded,
                ending,
                outcome,
                detail,
                totals,
                source_removed,
                destination_nested,
                reached_end,
                counts_not_known,
            )
        })
        .await;
    }
}

/// LIST_JOBS "Running": a run that skipped entries of its list did not
/// succeed, whatever else it did — told by the count, as its exit status is.
fn skipped_too(
    (outcome, detail): (Outcome, Option<String>),
    entries_skipped: u64,
) -> (Outcome, Option<String>) {
    if entries_skipped == 0 {
        return (outcome, detail);
    }
    let skipped = format!("{entries_skipped} listed entries skipped");
    let detail = match detail {
        Some(detail) => format!("{detail}; {skipped}"),
        None => skipped,
    };
    (Outcome::Failed, Some(detail))
}

/// A sentence after `blit: `, which starts in lower case.
fn lower_first(sentence: &str) -> String {
    let mut chars = sentence.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The per-user folder, this machine's ID and its settings. `None`, with a
/// warning added to `warnings`, when the folder or the ID cannot be had.
/// Blocking.
fn this_machine(warnings: &mut Vec<String>) -> Option<Machine> {
    let not_logged = |what: String| format!("blit: warning: this run is not logged: {what}");
    let config_dir = match config::config_dir() {
        Ok(dir) => dir,
        Err(error) => {
            warnings.push(not_logged(format!("{error:#}")));
            return None;
        }
    };
    let settings = config::load_settings(&config_dir).unwrap_or_else(|error| {
        warnings.push(format!(
            "blit: warning: {error:#}; using the default settings"
        ));
        config::Settings::default()
    });
    let id = match job_log::machine_id(&config_dir) {
        Ok(id) => id,
        Err(error) => {
            warnings.push(not_logged(format!("{error}")));
            return None;
        }
    };
    Some(Machine {
        config_dir,
        id,
        keep: settings.jobs_keep,
    })
}

/// This machine's run records: `<per-user folder>/jobs/runs`.
pub fn runs_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("jobs").join("runs")
}

/// This machine's saved jobs: `<per-user folder>/jobs/saved`.
pub fn saved_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("jobs").join("saved")
}

/// Write the run's spec and its `running` record, the run started at
/// `started_ms`. `None`, with a warning added to `warnings` and why, when
/// either cannot be kept — the command runs regardless. Blocking.
fn begin_record(
    machine: &Machine,
    verb: &str,
    args: &TransferArgs,
    run_id: &str,
    started_ms: u64,
    origin: RunOrigin,
    warnings: &mut Vec<String>,
) -> (Option<Recorded>, Option<String>) {
    let mut unkept = |what: String| {
        warnings.push(format!("blit: warning: this run's job is not kept: {what}"));
        (None, Some(what))
    };
    let spec = match job_spec(verb, args, &machine.id) {
        Ok(spec) => spec,
        Err(what) => return unkept(what),
    };
    let store = RunStore::new(runs_dir(&machine.config_dir));
    let mut record = RunRecord::starting_at(run_id, &spec, started_ms);
    record.saved_job = origin.saved_job;
    if let Some((parent, attempt)) = origin.parent {
        record.parent = Some(parent);
        record.attempt = attempt.saturating_add(1);
    }
    match store.begin(&spec, &record) {
        Ok(live) => (
            Some(Recorded {
                store,
                spec,
                record,
                keep: machine.keep,
                _live: live,
            }),
            None,
        ),
        Err(error) => unkept(format!("{error}")),
    }
}

/// The run's record as the command ended, then pruning. Blocking.
fn finish_record(
    mut recorded: Recorded,
    ending: Option<Ending>,
    outcome: Outcome,
    detail: Option<String>,
    totals: Option<RunTotals>,
    source_removed: bool,
    destination_nested: Option<bool>,
    reached_end: bool,
    counts_not_known: bool,
) {
    let record = &mut recorded.record;
    record.counts_not_known = counts_not_known;
    record.ended_ms = Some(now_ms());
    // A run that went on on a daemon has not ended yet: its daemon says.
    record.reached_end = Some(reached_end && ending.is_none());
    record.state = match ending {
        Some(Ending::Detached { daemon, job_id }) => RunState::Waiting { daemon, job_id },
        Some(Ending::Interrupted(_)) => RunState::Interrupted,
        None => RunState::Finished,
    };
    record.outcome = match record.state {
        RunState::Waiting { .. } => None,
        _ => Some(outcome),
    };
    record.detail = detail;
    record.source_removed = source_removed;
    record.destination_nested = destination_nested;
    if let Some(totals) = totals {
        record.files_copied = totals.files_copied;
        record.files_deleted = totals.files_deleted;
        record.files_failed = totals.files_failed;
        record.bytes_copied = totals.bytes_copied;
        // TREE_FIDELITY D9 (slice 4): and what the source did not carry — and
        // the directories made, which slice 3 counted everywhere but here.
        record.not_carried = totals.not_carried;
        record.directories_made = totals.directories_made;
        // TREE_FIDELITY D9 (slice 5): and the links made.
        record.links_made = totals.links_made;
        // LIST_JOBS "Running": and the entries of its list it skipped.
        record.entries_skipped = totals.entries_skipped;
        // Each failed file once, by its identity — review cr-jl3afix1-1: by
        // its own bytes when it has them, else the bytes the log knows for its
        // text — from the one join the log uses too (cr-ecm35-3).
        let failed = totals.failed_files();
        // cr-ecm38-3: a file whose failure may or may not have left its copy
        // — the destination could not tell — leaves the saved account of
        // leftovers incomplete: a retry with --ignore-existing then declines
        // rather than keep that copy as a file someone put there. Saved as
        // whole, `jobs retry` left a nine-byte partial for an eight-byte
        // source in place.
        let not_known = failed.iter().any(|file| file.left_in_place.is_none());
        record.failures = failed
            .into_iter()
            .map(|file| Failure {
                // log-named-text: by the identity the account gives it, and
                // no other — the bytes the log heard for its spelling are
                // another file's.
                raw: file.raw.as_deref().map(blit_core::raw_name::escape_raw),
                // TRANSFER_RULINGS T2 (a later retry): and what stood at its
                // place as the run ended, for its retry to obey.
                place: file.place.as_ref().map(blit_core::job_log::PlaceAtEnd::of),
                // TREE_FIDELITY D7 (slice 3): and whether it is a directory's
                // entry, for its retry to ask for the directory it is.
                directory: file.directory,
                path: file.path,
                reason: file.reason.unwrap_or_default(),
            })
            .collect();
        record.failures_truncated =
            totals.failed_paths_truncated || (record.failures.len() as u64) < totals.files_failed;
        record.left_in_place = totals.left_in_place;
        record.left_in_place_truncated = totals.left_in_place_truncated || not_known;
        record.left_in_place_raw = totals
            .left_in_place_raw
            .iter()
            .map(|raw| blit_core::raw_name::escape_raw(raw))
            .collect();
        record.left_in_place_exact = true;
        // cr-ecm39-3: and its leftover account says what is not known.
        record.dispositions_exact = true;
    }
    if let Err(error) = recorded.store.update(&recorded.record) {
        sayln!("blit: warning: could not finish this run's job record: {error}");
    }
    let (store, keep) = (recorded.store.clone(), recorded.keep);
    // Let go of the run before pruning, so it counts as ended.
    drop(recorded);
    if let Err(error) = store.prune(keep) {
        log::warn!(
            "job records: pruning {} failed: {error}",
            store.dir().display()
        );
    }
}

/// Review cr-jl5-1: read the command's `--files-from` list once, before
/// the transfer can write anything, into `args` for the run's spec — the
/// record is written beside the transfer, which may overwrite its own list
/// (one kept in its destination). On the command's clock, as the list's
/// read always was; a command with no list waits on nothing. An unreadable
/// list is kept as why, in words; the transfer reports it itself.
pub async fn capture_files_from(args: &mut TransferArgs) {
    let Some(list) = args.files_from.clone() else {
        return;
    };
    let shown = list.display().to_string();
    let read = tokio::task::spawn_blocking(move || {
        std::fs::read_to_string(&list).map_err(|error| format!("{}: {error}", list.display()))
    })
    .await
    .unwrap_or_else(|error| Err(format!("{shown}: {error}")));
    args.files_from_text = Some(Arc::new(read));
}

/// The run's job: what to run again. An error, in words, when the command
/// line cannot be kept exactly (a folder or list name that is not UTF-8, an
/// unreadable `--files-from` list — the command reports those itself).
/// The list is the one [`capture_files_from`] read before the transfer
/// started, never the file as it is now (review cr-jl5-1).
fn job_spec(verb: &str, args: &TransferArgs, machine: &str) -> Result<JobSpec, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("the current folder: {error}"))?;
    let cwd_text = cwd
        .to_str()
        .ok_or("the current folder's name is not UTF-8")?
        .to_string();
    let endpoint = |text: &str| -> Result<SpecEndpoint, String> {
        match parse_transfer_endpoint(text).map_err(|error| format!("{error:#}"))? {
            Endpoint::Remote(remote) => {
                let (module, path) = match &remote.path {
                    RemotePath::Module { module, rel_path } => (
                        Some(module.clone()),
                        rel_path.to_string_lossy().into_owned(),
                    ),
                    RemotePath::Root { rel_path } => {
                        (None, rel_path.to_string_lossy().into_owned())
                    }
                    RemotePath::Discovery => (None, String::new()),
                };
                Ok(SpecEndpoint::Remote {
                    locator: text.to_string(),
                    host: remote.host.clone(),
                    port: remote.port,
                    module,
                    path,
                })
            }
            Endpoint::Local(_) => job_record::absolute_local(&cwd, text)
                .map(|path| SpecEndpoint::Local { path })
                .ok_or_else(|| format!("{text}: its full name is not UTF-8")),
        }
    };
    let files_from = match (&args.files_from, &args.files_from_text) {
        (Some(_), Some(read)) => {
            let text = read.as_ref().as_ref().map_err(String::clone)?;
            Some(text.lines().map(str::to_string).collect())
        }
        (Some(list), None) => {
            return Err(format!(
                "{}: the list was not read before the run",
                list.display()
            ))
        }
        (None, _) => None,
    };
    let mut spec = JobSpec::new(
        machine,
        verb,
        cwd_text,
        endpoint(&args.source)?,
        endpoint(&args.destination)?,
        spec_options(args),
        files_from,
    );
    // LIST_JOBS rule 7: a list's job keeps its entries — and so does each
    // run of it, for `blit jobs save` and `blit jobs retry`.
    spec.selection = args.selection.as_deref().cloned();
    Ok(spec)
}

/// Every option of `args` that changes what the transfer does.
fn spec_options(args: &TransferArgs) -> SpecOptions {
    SpecOptions {
        dry_run: args.dry_run,
        checksum: args.checksum,
        size_only: args.size_only,
        ignore_times: args.ignore_times,
        ignore_existing: args.ignore_existing,
        force: args.force,
        delete_scope: args.delete_scope.clone(),
        resume: args.resume,
        drop_windows_metadata: args.drop_windows_metadata,
        retries: args.retries,
        retry_wait: args.retry_wait,
        retry: args.retry,
        wait: args.wait,
        exclude: args.exclude.clone(),
        include: args.include.clone(),
        match_case: args.match_case,
        ignore_case: args.ignore_case,
        min_size: args.min_size.clone(),
        max_size: args.max_size.clone(),
        min_age: args.min_age.clone(),
        max_age: args.max_age.clone(),
        force_grpc: args.force_grpc,
        detach: args.detach,
        null: args.null,
        yes: args.yes,
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// This machine's log folder in the per-user folder `config_dir`, after
/// finishing any log an earlier, killed command left there (a running
/// command's log is left alone). Blocking.
pub fn logs_dir(config_dir: &std::path::Path) -> std::path::PathBuf {
    let logs = config_dir.join("jobs").join("logs");
    for problem in job_log::recover(&logs).problems {
        log::warn!("job log recovery: {problem}");
    }
    logs
}

/// The command's transfer options, in words, for its log's `run-start`.
fn option_words(args: &TransferArgs) -> Vec<String> {
    let mut words = Vec::new();
    let flags = [
        (args.dry_run, "dry-run"),
        (args.checksum, "checksum"),
        (args.size_only, "size-only"),
        (args.ignore_times, "ignore-times"),
        (args.ignore_existing, "ignore-existing"),
        (args.force, "force"),
        (args.resume, "resume"),
        (args.detach, "detach"),
        (args.null, "null"),
    ];
    words.extend(
        flags
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, word)| word.to_string()),
    );
    words.extend(args.include.iter().map(|glob| format!("include={glob}")));
    words.extend(args.exclude.iter().map(|glob| format!("exclude={glob}")));
    if args.retries > 0 {
        words.push(format!("retries={}", args.retries));
    }
    if args.retry > 0 {
        words.push(format!("retry={}", args.retry));
    }
    words
}

/// A local run's final account, for its log.
pub fn totals_from_local(summary: &blit_core::transfer_session::LocalMirrorSummary) -> RunTotals {
    RunTotals {
        files_copied: summary.copied_files as u64,
        directories_made: summary.directories_made,
        files_deleted: (summary.deleted_files + summary.deleted_dirs) as u64,
        files_failed: summary.files_failed,
        bytes_copied: summary.total_bytes,
        files_resumed: 0,
        in_stream_carrier: None,
        failed_paths: summary.failed_paths.clone(),
        failed_paths_raw: blit_core::run_log::raw_at_their_places(
            &summary.failed_paths,
            &summary.failed_paths_raw,
        ),
        failed_paths_truncated: summary.failed_paths_truncated,
        failures: summary.failures.clone(),
        left_in_place: summary.left_in_place.clone(),
        left_in_place_truncated: summary.left_in_place_truncated,
        left_in_place_raw: summary.left_in_place_raw.clone(),
        failed_paths_place: summary.failed_paths_place.clone(),
        failed_paths_kind: summary.failed_paths_kind.clone(),
        not_carried: summary.not_carried,
        links_made: summary.links_made,
        entries_skipped: summary.selection.as_ref().map_or(0, |run| run.skipped),
    }
}

/// What a local run's `-v` shows about how its work was shaped, plus what
/// its scan could not read and what it repaired in place, for its log.
pub fn local_details(summary: &blit_core::transfer_session::LocalMirrorSummary) -> Vec<String> {
    use blit_core::display::format_bytes;
    let mut lines = vec![
        format!(
            "planned {} file(s), total bytes {}",
            summary.planned_files,
            format_bytes(summary.total_bytes)
        ),
        format!(
            "planner mix: {} tar shard(s) [{} file(s), {}], {} bundle(s) [{} file(s), {}], {} large task(s) [{}]",
            summary.tar_shard_tasks,
            summary.tar_shard_files,
            format_bytes(summary.tar_shard_bytes),
            summary.raw_bundle_tasks,
            summary.raw_bundle_files,
            format_bytes(summary.raw_bundle_bytes),
            summary.large_tasks,
            format_bytes(summary.large_bytes),
        ),
        format!(
            "workers used: {}",
            blit_core::transfer_session::DEFAULT_SINK_WORKERS
        ),
    ];
    if summary.files_repaired > 0 {
        lines.push(format!(
            "metadata repaired, content already in place: {} file(s)",
            summary.files_repaired
        ));
    }
    lines.extend(
        summary
            .unreadable_paths
            .iter()
            .map(|entry| format!("could not read during the scan: {entry}")),
    );
    lines
}

/// A remote-to-remote run's final account, as its destination daemon
/// reported it, for the initiator's log.
pub fn totals_from_delegated(summary: &blit_core::generated::DelegatedPullSummary) -> RunTotals {
    RunTotals {
        files_copied: summary.files_transferred,
        directories_made: summary.directories_made,
        files_deleted: summary.entries_deleted,
        files_failed: summary.files_failed,
        bytes_copied: summary.bytes_transferred,
        files_resumed: 0,
        in_stream_carrier: Some(summary.tcp_fallback_used),
        failed_paths: summary.failed_paths.clone(),
        failed_paths_raw: blit_core::run_log::raw_at_their_places(
            &summary.failed_paths,
            &summary.failed_paths_raw,
        ),
        failed_paths_truncated: summary.failed_paths_truncated,
        failures: blit_core::remote::transfer::delegated_summary::delegated_summary_failures(
            summary,
        ),
        left_in_place: summary.left_in_place.clone(),
        left_in_place_truncated: summary.left_in_place_truncated,
        left_in_place_raw: summary.left_in_place_raw.clone(),
        failed_paths_place: summary.failed_paths_place.clone(),
        failed_paths_kind: summary.failed_paths_kind.clone(),
        not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(&summary.not_carried),
        links_made: summary.links_made,
        entries_skipped: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review cr-jl3a-3: a run's record names a failed non-UTF-8 file by
    /// its exact bytes as well as its text.
    /// cr-ecm35-3: the saved record names a failure past the reason cap by
    /// the bytes the summary carries for its path — the log heard no name
    /// live — so a retry asks for that file. Named by the text alone, its
    /// bytes were lost while the list was taken for whole.
    #[test]
    fn a_failure_past_the_cap_is_saved_by_its_own_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let run_id = job_log::new_run_id().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            SpecEndpoint::Local { path: "/a/".into() },
            SpecEndpoint::Local { path: "/b/".into() },
            SpecOptions::default(),
            None,
        );
        let record = RunRecord::starting(&run_id, &spec);
        let live = store.begin(&spec, &record).unwrap();
        let recorded = Recorded {
            store: store.clone(),
            spec,
            record,
            keep: 50,
            _live: live,
        };
        let totals = RunTotals {
            files_failed: 2,
            failed_paths: vec!["a.txt".into(), "b\u{FFFD}.txt".into()],
            failed_paths_raw: vec![Vec::new(), b"b\xfe.txt".to_vec()],
            failures: vec![blit_core::remote::transfer::sink::FileFailure {
                relative_path: "a.txt".into(),
                reason: "denied".into(),
                raw_relative_path: None,
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                unread: false,
                same_file_as: None,
                entry_kind: Default::default(),
                link_failure: blit_core::generated::LinkFailure::None,
            }],
            ..RunTotals::default()
        };
        finish_record(
            recorded,
            None,
            Outcome::Failed,
            None,
            Some(totals),
            false,
            None,
            true,
            false,
        );
        let record = store.load(&run_id).unwrap().1;
        assert!(!record.failures_truncated);
        assert_eq!(
            record.failures[1].raw,
            Some(blit_core::raw_name::escape_raw(b"b\xfe.txt"))
        );
    }

    #[test]
    fn a_record_keeps_a_failed_names_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::new(dir.path());
        let run_id = job_log::new_run_id().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            SpecEndpoint::Local { path: "/a/".into() },
            SpecEndpoint::Local { path: "/b/".into() },
            SpecOptions::default(),
            None,
        );
        let record = RunRecord::starting(&run_id, &spec);
        let live = store.begin(&spec, &record).unwrap();
        let recorded = Recorded {
            store: store.clone(),
            spec,
            record,
            keep: 50,
            _live: live,
        };
        let shown = "bad\u{FFFD}.txt".to_string();
        // Review cr-jl3afix1-1: two entries whose names collapse to one
        // text — the first failed on its own, the second as its duplicate,
        // with its own bytes.
        let totals = RunTotals {
            files_failed: 3,
            failed_paths: vec![shown.clone(), "plain.txt".into()],
            failures: vec![
                // log-named-text: by its own bytes, as a peer of one
                // contract carries them.
                blit_core::remote::transfer::sink::FileFailure {
                    relative_path: shown.clone(),
                    reason: "denied".into(),
                    raw_relative_path: Some(b"bad\xff.txt".to_vec()),
                    left_in_place: false,
                    path_shortened: false,
                    left_unknown: false,
                    unread: false,
                    same_file_as: None,
                    entry_kind: Default::default(),
                    link_failure: blit_core::generated::LinkFailure::None,
                },
                blit_core::remote::transfer::sink::FileFailure {
                    relative_path: shown.clone(),
                    reason: "duplicate".into(),
                    raw_relative_path: Some(b"bad\xfe.txt".to_vec()),
                    left_in_place: false,
                    path_shortened: false,
                    left_unknown: false,
                    unread: false,
                    same_file_as: None,
                    entry_kind: Default::default(),
                    link_failure: blit_core::generated::LinkFailure::None,
                },
            ],
            // Review cr-jl4-1: which failures left their own copy is kept.
            left_in_place: vec![shown.clone()],
            left_in_place_truncated: true,
            left_in_place_raw: vec![b"bad\xfe.txt".to_vec()],
            ..RunTotals::default()
        };
        finish_record(
            recorded,
            None,
            Outcome::Failed,
            None,
            Some(totals),
            false,
            None,
            true,
            false,
        );
        let record = store.load(&run_id).unwrap().1;
        assert_eq!(
            (record.left_in_place.clone(), record.left_in_place_truncated),
            (vec![shown.clone()], true)
        );
        assert_eq!(
            record.left_in_place_raw,
            [blit_core::raw_name::escape_raw(b"bad\xfe.txt")]
        );
        assert!(record.left_in_place_exact);
        let failures = record.failures;
        assert_eq!(
            failures,
            [
                Failure {
                    path: shown.clone(),
                    reason: "denied".into(),
                    raw: Some("bad\\xff.txt".into()),
                    place: None,
                    directory: false,
                },
                Failure {
                    path: shown,
                    reason: "duplicate".into(),
                    raw: Some(blit_core::raw_name::escape_raw(b"bad\xfe.txt")),
                    place: None,
                    directory: false,
                },
                Failure {
                    path: "plain.txt".into(),
                    reason: String::new(),
                    raw: None,
                    place: None,
                    directory: false,
                },
            ]
        );
    }

    /// cr-ecm38-3: a failure whose disposition is not known leaves the saved
    /// account of leftovers incomplete, so `jobs retry --ignore-existing`
    /// declines; one known either way leaves it whole.
    #[test]
    fn a_failure_not_known_to_have_left_its_copy_leaves_the_account_incomplete() {
        for unknown in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = RunStore::new(dir.path());
            let run_id = job_log::new_run_id().unwrap();
            let spec = JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                SpecEndpoint::Local { path: "/a/".into() },
                SpecEndpoint::Local { path: "/b/".into() },
                SpecOptions::default(),
                None,
            );
            let record = RunRecord::starting(&run_id, &spec);
            let live = store.begin(&spec, &record).unwrap();
            let recorded = Recorded {
                store: store.clone(),
                spec,
                record,
                keep: 50,
                _live: live,
            };
            let totals = RunTotals {
                files_failed: 1,
                failed_paths: vec!["u.bin".into()],
                failures: vec![blit_core::remote::transfer::sink::FileFailure {
                    relative_path: "u.bin".into(),
                    reason: "unseen".into(),
                    left_unknown: unknown,
                    ..Default::default()
                }],
                ..RunTotals::default()
            };
            finish_record(
                recorded,
                None,
                Outcome::Failed,
                None,
                Some(totals),
                false,
                None,
                true,
                false,
            );
            let record = store.load(&run_id).unwrap().1;
            assert_eq!(
                record.left_in_place_truncated, unknown,
                "not known: {unknown}"
            );
            assert!(record.dispositions_exact, "cr-ecm39-3: written so");
        }
    }

    /// Write the spec and record of a `copy src/ dst/` run with `args`
    /// started at `started_ms`, as the start's thread does, and read them
    /// back from the store.
    fn record_of(
        args: &TransferArgs,
        started_ms: u64,
    ) -> (Vec<String>, Option<(JobSpec, RunRecord)>) {
        let dir = tempfile::tempdir().unwrap();
        let machine = Machine {
            config_dir: dir.path().to_path_buf(),
            id: "m1".into(),
            keep: 50,
        };
        let run_id = job_log::new_run_id().unwrap();
        let mut warnings = Vec::new();
        let (recorded, _) = begin_record(
            &machine,
            "copy",
            args,
            &run_id,
            started_ms,
            RunOrigin::default(),
            &mut warnings,
        );
        let kept = recorded.map(|recorded| {
            drop(recorded);
            RunStore::new(runs_dir(&machine.config_dir))
                .load(&run_id)
                .unwrap()
        });
        (warnings, kept)
    }

    /// Review cr-jl5-1: the run's spec keeps the `--files-from` list as the
    /// command read it before the transfer started — every line, comments
    /// and blank ones too — not the file as the record's thread finds it:
    /// the transfer may have overwritten its own list by then.
    #[tokio::test]
    async fn the_spec_keeps_the_list_the_run_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        std::fs::write(&list, "a.txt\n# kept\n\nlist.txt\n").unwrap();
        let mut args = TransferArgs::for_tests("src/", "dst/");
        args.files_from = Some(list.clone());
        capture_files_from(&mut args).await;
        // The transfer writes the list before the record is written.
        std::fs::write(&list, "b.txt\n").unwrap();
        let (warnings, kept) = record_of(&args, now_ms());
        assert_eq!(warnings, Vec::<String>::new());
        let (spec, _) = kept.expect("the job is kept");
        assert_eq!(
            spec.files_from,
            Some(vec![
                "a.txt".to_string(),
                "# kept".into(),
                String::new(),
                "list.txt".into(),
            ])
        );
    }

    /// EXCLUDE_CASE_MATCHING: the run's spec keeps the case mode as typed,
    /// so the run made again reads every pattern as this one did — a spec
    /// that dropped `--ignore-case` would replay a mirror under the exact
    /// reading. A mode that was not typed leaves no trace in the record.
    #[tokio::test]
    async fn the_spec_keeps_the_case_mode_as_typed() {
        for (match_case, ignore_case) in [(false, false), (true, false), (false, true)] {
            let mut args = TransferArgs::for_tests("src/", "dst/");
            args.exclude = vec!["*cache".to_string()];
            args.match_case = match_case;
            args.ignore_case = ignore_case;
            let (warnings, kept) = record_of(&args, now_ms());
            assert_eq!(warnings, Vec::<String>::new());
            let (spec, _) = kept.expect("the job is kept");
            assert_eq!(
                (spec.options.match_case, spec.options.ignore_case),
                (match_case, ignore_case)
            );
            let written = serde_json::to_string(&spec.options).unwrap();
            assert_eq!(written.contains("match_case"), match_case, "{written}");
            assert_eq!(written.contains("ignore_case"), ignore_case, "{written}");
        }
    }

    /// Review cr-jl5-1: a list that cannot be read keeps no job and says
    /// why, as before; the command goes on and reports the list itself.
    #[tokio::test]
    async fn an_unreadable_list_keeps_no_job_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("missing.txt");
        let mut args = TransferArgs::for_tests("src/", "dst/");
        args.files_from = Some(list.clone());
        capture_files_from(&mut args).await;
        let (warnings, kept) = record_of(&args, now_ms());
        assert!(kept.is_none());
        let prefix = format!(
            "blit: warning: this run's job is not kept: {}: ",
            list.display()
        );
        assert!(
            warnings.len() == 1 && warnings[0].starts_with(&prefix),
            "{warnings:?}"
        );
    }

    /// Review cr-jl5-2: the record's start is the command's start, handed
    /// to the record's thread, not the moment that thread writes it.
    #[test]
    fn the_record_starts_when_its_command_did() {
        let args = TransferArgs::for_tests("src/", "dst/");
        let (warnings, kept) = record_of(&args, 1_000);
        assert_eq!(warnings, Vec::<String>::new());
        let (_, record) = kept.expect("the job is kept");
        assert_eq!(record.started_ms, 1_000);
    }

    #[test]
    fn every_session_of_a_run_takes_the_next_number() {
        let run = CommandRun::unlogged();
        let pass = run.clone();
        assert_eq!(run.next_session().attempt, 1);
        assert_eq!(pass.next_session().attempt, 2);
        let tag = run.next_session();
        assert_eq!((tag.run_id.as_str(), tag.attempt), (run.run_id(), 3));
        assert!(job_log::valid_id(run.run_id()));
    }
}
