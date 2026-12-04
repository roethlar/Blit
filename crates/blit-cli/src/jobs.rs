use crate::cli::{
    JobsCancelArgs, JobsCommand, JobsDeleteArgs, JobsExportArgs, JobsListArgs, JobsLogArgs,
    JobsNoteArgs, JobsSaveArgs, JobsWatchArgs, LogRole, TransferArgs,
};
use crate::run_log::RunOrigin;
use blit_core::admin::jobs;
use blit_core::admin::jobs::{CancelJobOutcome, WatchSnapshot};
use blit_core::generated::{daemon_event, DaemonState, JobLogHeader};
use blit_core::job_log::{self, LogLine, LogLines, Outcome, Role};
use blit_core::job_record::{
    self, DaemonAnswer, JobFile, JobSpec, NoteChange, NoteChanged, RunRecord, RunState, RunStore,
    Saved, SavedJobs, StoredRun,
};
use blit_core::remote::endpoint::RemoteEndpoint;
use eyre::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Return shape from [`run_jobs`]. `list` always exits with
/// success once the RPC returned cleanly; `cancel` carries
/// the per-outcome exit code mandated by the CLI contract
/// (`docs/plan/TUI_DESIGN.md` §6.5):
///
///   Cancelled  → 0
///   NotFound   → 1
///   Unsupported → 2
///
/// Same pattern as `run_check`: the verb owns the
/// `ExitCode`, `main` returns it.
pub async fn run_jobs(command: JobsCommand) -> Result<ExitCode> {
    match command {
        JobsCommand::List(args) => {
            run_jobs_list(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        JobsCommand::Cancel(args) => run_jobs_cancel(args).await,
        JobsCommand::Watch(args) => run_jobs_watch(args).await,
        JobsCommand::Log(args) => {
            run_jobs_log(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        JobsCommand::Save(args) => {
            run_jobs_save(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        JobsCommand::Note(args) => {
            run_jobs_note(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        JobsCommand::Export(args) => {
            run_jobs_export(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        JobsCommand::Delete(args) => {
            run_jobs_delete(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        // A saved job, or a retry, runs as the transfer command it is
        // (`main`).
        JobsCommand::Run(_) | JobsCommand::Retry(_) => {
            eyre::bail!("`blit jobs run` and `retry` are dispatched with the transfer verbs")
        }
    }
}

/// This machine's run records and saved jobs.
fn local_stores() -> Result<(PathBuf, RunStore, SavedJobs)> {
    let config_dir = blit_core::config::config_dir()?;
    let runs = RunStore::new(crate::run_log::runs_dir(&config_dir));
    let saved = SavedJobs::new(crate::run_log::saved_dir(&config_dir));
    Ok((config_dir, runs, saved))
}

/// A run on this machine, its record settled — a `--detach` run asked of
/// its daemon first (plan "Detached jobs"). `None` when no run has that
/// ID here.
async fn local_run(runs: &RunStore, run_id: &str) -> Result<Option<(JobSpec, RunRecord)>> {
    if !job_log::valid_id(run_id) {
        return Ok(None);
    }
    let loaded = {
        let (runs, run_id) = (runs.clone(), run_id.to_string());
        tokio::task::spawn_blocking(move || runs.load(&run_id))
            .await
            .context("reading the job")?
    };
    let (spec, record) = match loaded {
        Ok(found) => found,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(eyre::eyre!("reading job {run_id}: {error}")),
    };
    let (record, note) = settle_detached(runs, record).await;
    if let Some(note) = note {
        eprintln!("blit: job {run_id}: {note}");
    }
    Ok(Some((spec, record)))
}

/// `blit jobs save <job-id> <name> [--note TEXT]` (JOB_LOGS jl-3b): keep a
/// run's job as a saved job — with the note given, or, replacing a job of
/// that name, the note it had (LIST_JOBS rule 12).
async fn run_jobs_save(args: JobsSaveArgs) -> Result<()> {
    if let Some(problem) = args.note.as_deref().and_then(job_record::note_problem) {
        eyre::bail!("--note: {problem}");
    }
    let (_, runs, saved) = local_stores()?;
    let (spec, _) = local_run(&runs, &args.job_id)
        .await?
        .ok_or_else(|| no_such_run(&args.job_id))?;
    let (name, note) = (args.name.clone(), NoteChange::given(args.note.as_deref()));
    let done = tokio::task::spawn_blocking(move || saved.save(&name, &spec, note))
        .await
        .context("saving the job")??;
    let replacing = if done.replaced {
        " (replacing the job saved under that name before)"
    } else {
        ""
    };
    outln!(
        "Saved job {} from run {}{replacing}; `blit jobs run {}` runs it again.",
        args.name,
        args.job_id,
        args.name
    );
    for line in saved_note_lines(&args.name, &done, args.note.is_some()) {
        outln!("{line}");
    }
    Ok(())
}

/// `blit jobs note <name> [text]` (LIST_JOBS rule 12): the saved job's
/// note shown, or set — replaced, or removed by an empty text — the rest of
/// the job left as it is.
async fn run_jobs_note(args: JobsNoteArgs) -> Result<()> {
    let (_, _, saved) = local_stores()?;
    let name = args.name.clone();
    let Some(text) = args.text else {
        let job = tokio::task::spawn_blocking(move || saved.load(&name))
            .await
            .context("reading the saved job")??;
        match job.note {
            Some(note) => outln!("The note of saved job {}: {}", args.name, shown_text(&note)),
            None => outln!("Saved job {} has no note.", args.name),
        }
        return Ok(());
    };
    if let Some(problem) = job_record::note_problem(&text) {
        eyre::bail!("{problem}");
    }
    let changed = tokio::task::spawn_blocking(move || saved.set_note(&name, &text))
        .await
        .context("setting the note")??;
    for line in note_lines(&args.name, &changed, true) {
        outln!("{line}");
    }
    Ok(())
}

/// LIST_JOBS rule 12: `--note` is a saved job's, refused — with why, and
/// what to do — on a command that saves none, and when it is longer than a
/// note can be. Asked first, before anything is read, kept or transferred.
pub(crate) fn refuse_unkept_note(args: &TransferArgs) -> Result<()> {
    let Some(note) = &args.note else {
        return Ok(());
    };
    if !saves_a_job(args) {
        eyre::bail!(
            "--note is the note of a saved job, and this command saves none: give it with \
             --save NAME, or set a saved job's note with `blit jobs note NAME \"TEXT\"`"
        );
    }
    if let Some(problem) = job_record::note_problem(note) {
        eyre::bail!("--note: {problem}");
    }
    Ok(())
}

/// Whether a transfer command saves a job: `--save NAME` — and (LIST_JOBS
/// rule 8) a command given a list, which always saves one.
fn saves_a_job(args: &TransferArgs) -> bool {
    args.save.is_some() || args.files_from.is_some()
}

/// LIST_JOBS rule 8: `--now` runs the job a list is saved as, at once —
/// refused, with why and what to do, on a command with no list. Asked
/// first, before anything is read, kept or transferred.
pub(crate) fn refuse_now_without_a_list(args: &TransferArgs) -> Result<()> {
    if args.now && args.files_from.is_none() {
        eyre::bail!(
            "--now runs at once the job a list is saved as, and this command gives no list: give \
             --files-from FILE, or leave --now out (a command with no list runs at once)"
        );
    }
    Ok(())
}

/// What a save said of the saved job's note (LIST_JOBS rule 12): what
/// became of it — nothing when no note was `given` and the job has none, as
/// before notes — and, when the job it replaced could not be read, that
/// any note of it is not kept.
pub(crate) fn saved_note_lines(name: &str, saved: &Saved, given: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(why) = &saved.unread {
        lines.push(format!(
            "The job saved as {name} before could not be read, so any note it had is not \
             kept: {why}"
        ));
    }
    lines.extend(note_lines(name, &saved.note, given));
    lines
}

/// What became of saved job `name`'s note, in words — the job named in each
/// line, and every note shown by [`shown_text`]. Nothing when the job had
/// none, has none, and none was `given`.
pub(crate) fn note_lines(name: &str, changed: &NoteChanged, given: bool) -> Vec<String> {
    match changed {
        NoteChanged::None if given => vec![format!("Saved job {name} has no note.")],
        NoteChanged::None => Vec::new(),
        NoteChanged::Set(now) => vec![format!(
            "Set the note of saved job {name}: {}",
            shown_text(now)
        )],
        NoteChanged::Replaced { before, now } => vec![
            format!("Replaced the note of saved job {name}: {}", shown_text(now)),
            format!("Its note before: {}", shown_text(before)),
        ],
        NoteChanged::Kept(note) => vec![format!(
            "Saved job {name} keeps its note: {}",
            shown_text(note)
        )],
        NoteChanged::Removed(before) => vec![format!(
            "Removed the note of saved job {name}; it was: {}",
            shown_text(before)
        )],
    }
}

/// A text of a job as people are shown it — a note (LIST_JOBS rule 12), and
/// (jobs-list-raw-paths) a source, a destination, a name, what a run's
/// record or log says of it: on one line, its characters as typed but for
/// those that move the terminal or the text — control characters (a line
/// break, a tab, an escape), the line and paragraph separators, and the
/// marks that reorder text — each written as `\n`, `\r`, `\t` or `\u{…}`:
/// the one rendering of what blit shows people (`blit_core::shown`,
/// names-raw-on-terminal). So such a text cannot begin a line of what `blit
/// jobs list` and `blit jobs log` show, nor change how the rest is read; its
/// exact text is in the job's files and in their `--json`.
pub(crate) fn shown_text(text: &str) -> String {
    blit_core::shown::text(text)
}

fn no_such_run(run_id: &str) -> eyre::Report {
    eyre::eyre!("no job {run_id} on this machine (`blit jobs list` shows the jobs kept here)")
}

/// `blit jobs export <job-id|name> <file>` (JOB_LOGS jl-3b): a run's job
/// and how it went, or a saved job, as a file of its own.
async fn run_jobs_export(args: JobsExportArgs) -> Result<()> {
    let (_, runs, saved) = local_stores()?;
    let job = match local_run(&runs, &args.job).await? {
        Some((spec, record)) => JobFile::new(record.saved_job.clone(), spec, Some(record)),
        None if job_record::valid_job_name(&args.job) => {
            let name = args.job.clone();
            tokio::task::spawn_blocking(move || saved.load(&name))
                .await
                .context("reading the saved job")?
                .map_err(|error| match error.kind() {
                    std::io::ErrorKind::NotFound => eyre::eyre!(
                        "no job or saved job named {} on this machine \
                         (`blit jobs list` shows both)",
                        args.job
                    ),
                    _ => eyre::eyre!("{error}"),
                })?
        }
        None => return Err(no_such_run(&args.job)),
    };
    let file = args.file.clone();
    tokio::task::spawn_blocking(move || job_record::write_document(&file, &job))
        .await
        .context("writing the job")?
        .with_context(|| format!("writing {}", args.file.display()))?;
    outln!("Wrote job {} to {}.", args.job, args.file.display());
    Ok(())
}

/// `blit jobs delete <name>` (JOB_LOGS jl-3b).
async fn run_jobs_delete(args: JobsDeleteArgs) -> Result<()> {
    let (_, _, saved) = local_stores()?;
    let name = args.name.clone();
    tokio::task::spawn_blocking(move || saved.delete(&name))
        .await
        .context("deleting the job")??;
    outln!("Deleted saved job {}.", args.name);
    Ok(())
}

/// A job to run again (`blit jobs run`): the transfer command it is, and
/// the saved job's name. (LIST_JOBS rule 7: a list's job holds its entries;
/// no list is written out for its run.)
pub(crate) struct JobToRun {
    pub verb: String,
    pub args: crate::cli::TransferArgs,
    pub origin: RunOrigin,
}

/// `blit jobs run <name|file>` (JOB_LOGS jl-3b): a saved job, or a job file,
/// as the command to run — refused unless it belongs to this machine (R4).
/// A name that is a file is read as one.
pub(crate) async fn job_to_run(target: &str) -> Result<JobToRun> {
    let target = target.to_string();
    tokio::task::spawn_blocking(move || job_to_run_blocking(&target))
        .await
        .context("reading the job")?
}

fn job_to_run_blocking(target: &str) -> Result<JobToRun> {
    let (config_dir, _, saved) = local_stores()?;
    // Review cr-jl3b-1: a path is a job file; a bare word is a saved job,
    // whatever files the current folder holds.
    let job = if job_record::names_a_path(target) {
        let bytes = std::fs::read(target).with_context(|| format!("reading {target}"))?;
        job_record::read_job_file(&bytes).with_context(|| format!("reading {target}"))?
    } else if job_record::valid_job_name(target) {
        saved.load(target).map_err(|error| {
            let hint = if Path::new(target).is_file() {
                format!(" (to run the file {target}, give it as a path: ./{target})")
            } else {
                String::new()
            };
            eyre::eyre!("{error}{hint}")
        })?
    } else {
        eyre::bail!("{target} is not a saved job's name; give a job file as a path (./{target})");
    };
    check_machine(&config_dir, &job.spec)?;
    let args = spec_args(&config_dir, &job.spec)?;
    Ok(JobToRun {
        verb: job.spec.verb.clone(),
        args,
        origin: RunOrigin {
            saved_job: job.name.clone(),
            parent: None,
        },
    })
}

/// `blit jobs retry <job-id|file>` (JOB_LOGS jl-4): a run's failed files
/// sent again, as a new run — that run's next attempt, its parent
/// recorded — on the machine the job belongs to. `None`, said, when the
/// run reached its end and failed nothing; a run that did not reach its
/// end (retry-of-unfinished-run-noop) is run again, with its own options.
/// Refused while the run goes on (here, or on the
/// daemon a `--detach` run went on), and when its failures are not all
/// known by name.
///
/// A copy's or a mirror's retry is a copy of exactly the failed files,
/// through the retry passes' own `retry_only` set: a mirror's deletions
/// ran in its first run, and a mirror limited to a few files could delete
/// the rest under `--delete-scope all`. A move's retry is the move again:
/// its compare re-sends only what did not land, and its source is removed
/// only once everything has — sending only the failed files and then
/// removing the source would lose whatever changed there since.
pub(crate) async fn job_to_retry(target: &str) -> Result<Option<JobToRun>> {
    let (config_dir, runs, _) = local_stores()?;
    // Review cr-jl3b-1: a path is a job file, a bare word a run ID.
    let (spec, record) = if job_record::names_a_path(target) {
        let bytes = std::fs::read(target).with_context(|| format!("reading {target}"))?;
        let file =
            job_record::read_job_file(&bytes).with_context(|| format!("reading {target}"))?;
        let run = file.run.ok_or_else(|| {
            eyre::eyre!("{target} holds a job but no run of it to retry; `blit jobs run` runs it")
        })?;
        // A run in a file that waited on its daemon: ask it now.
        let run = match job_record::ask_daemon(&run).await {
            Ok(DaemonAnswer::Ended(ended)) => *ended,
            _ => run,
        };
        (file.spec, run)
    } else {
        local_run(&runs, target)
            .await?
            .ok_or_else(|| no_such_run(target))?
    };
    check_machine(&config_dir, &spec)?;
    match &record.state {
        RunState::Running => eyre::bail!(
            "job {} is still running; retry it once it has ended",
            record.run_id
        ),
        RunState::Waiting { daemon, job_id } => eyre::bail!(
            "job {} went on on {daemon} as job {job_id}, and how it ended is not known \
             yet; retry it once `blit jobs list` shows it ended",
            record.run_id
        ),
        RunState::Finished | RunState::Interrupted => {}
    }
    // retry-of-unfinished-run-noop: a run that did not reach its end is not
    // a run that failed no files — it never listed what it failed. Told by
    // the record's own account (`RunRecord::reached_its_end`), never by its
    // words; its retry is the run again.
    let unfinished = !record.reached_its_end();
    if !unfinished && record.files_failed == 0 && record.failures.is_empty() {
        if record.not_carried.is_empty() {
            outln!("Job {} failed no files; nothing to retry.", record.run_id);
        } else {
            // TREE_FIDELITY D9 (slice 4): a run that left what its source
            // held and it did not carry did not succeed, and its retry says
            // so — what was left, and that no retry carries it — with the
            // status of a retry with nothing to retry.
            outln!(
                "Job {} failed no files; not carried: {} — a retry cannot carry them; nothing to \
                 retry.",
                record.run_id,
                record.not_carried.said()
            );
        }
        return Ok(None);
    }
    let mut args = spec_args(&config_dir, &spec)?;
    // cr-ecm13-2: the retry writes where the run wrote. `copy src backup`
    // with no `backup` there made it and wrote into it; read again, the
    // same words put the files that failed under `backup/src/`.
    args.destination_nested = record.destination_nested;
    // cr-ecm14-4: a record from before that answer was kept. Where the
    // answer turned on what stood at the destination THEN, nothing gives
    // it back now — read again, the same words wrote the files that
    // failed under `backup/src/` for a run that had made `backup`. The
    // retry says so and writes nothing; where the two words alone decide,
    // they decide now as they did.
    //
    // retry-of-unfinished-run-noop: a record of this build of a run that
    // stopped before its end and holds no answer is of a run that stopped
    // before it had read where it writes — it wrote nothing — and its run
    // again decides it as that run would have.
    let stopped_unread = unfinished && record.reached_end.is_some();
    if record.destination_nested.is_none() && !stopped_unread {
        let source = blit_core::endpoints::parse_transfer_endpoint(&args.source)?;
        let destination = blit_core::endpoints::parse_transfer_endpoint(&args.destination)?;
        // cr-ecm15-3: refused only where the two readings write to
        // different places. A source with no name to put under the
        // destination (`source/child/..`) is written to the same place
        // under both.
        if blit_core::transfers::resolution::nesting_changes_the_destination(
            &args.source,
            &args.destination,
            &source,
            &destination,
        ) {
            eyre::bail!(
                "job {} was recorded by an earlier build of blit, which did not note where it \
                 wrote. `{}` to `{}`, with no `/` after either, writes into `{}` when nothing \
                 is there and under it, by the source's name, when a directory is — and which \
                 it was then cannot be told now, so nothing is retried. Run the transfer again \
                 with the destination spelled out: a `/` after it to copy under it, a `/` \
                 after the source to copy its contents",
                record.run_id,
                args.source,
                args.destination,
                args.destination
            );
        }
    }
    if unfinished {
        sayln!("{}", unfinished_line(&record, &spec));
    }
    let verb = if spec.verb == "move" {
        // TRANSFER_RULINGS T2 (a later retry): a move's retry reads the whole
        // source again, and each file the run failed is held to what that
        // run found at its place — a clash still unsettled stays the clash,
        // and closes the gate on removing the source.
        let mut places = blit_core::claims::RetryPlaces::new();
        for failure in &record.failures {
            places.insert(
                record_name(&failure.path, failure.raw.as_deref()),
                failure.place.as_ref().and_then(job_log::PlaceAtEnd::place),
            );
        }
        if !places.is_empty() {
            args.retry_places = Some(std::sync::Arc::new(places));
        }
        "move"
    } else if unfinished {
        // retry-of-unfinished-run-noop: the run again, with its own options —
        // as a directory the run could not read is run again — its compare
        // sending what did not land. A mirror's is a copy: the retry of a
        // mirror deletes nothing, finished or not (its words say so, and
        // name the mirror itself for the deletions).
        "copy"
    } else {
        let older = spec.options.ignore_existing && !record.dispositions_exact;
        let (failed, logged_left) = failed_identities(&config_dir, &record, older)?;
        // Review cr-jl4-1: under `--ignore-existing`, a path whose failed
        // write left this run's own incomplete copy is retried with the
        // flag off — the copy is not one the person asked to keep — as the
        // in-command retry passes do; the rest with it on.
        if spec.options.ignore_existing {
            if record.left_in_place_truncated {
                eyre::bail!(
                    "job {} ran with --ignore-existing, and which of its failed files left \
                     their own incomplete copy at the destination is not all known; a retry \
                     could skip those copies as files to keep, so it is not made",
                    record.run_id
                );
            }
            dispositions_known(&record, &failed, &logged_left)?;
            let own_leftovers = own_leftovers(&record, &failed, &logged_left)?;
            let (own, own_raw) = retry_names(own_leftovers.iter());
            if !own.is_empty() || !own_raw.is_empty() {
                args.retry_left_in_place = Some(own);
                args.retry_left_in_place_raw = Some(own_raw);
            }
        }
        // TRANSFER_RULINGS T2 (a later retry): each failed file with what
        // the run found at its place; a clash is not sent again.
        let (sent, places, clashes) = split_by_place(&record, &logged_left, &failed);
        if let Some(own) = args.retry_left_in_place.as_mut() {
            own.retain(|path| {
                !clashes
                    .iter()
                    .any(|clash| clash.name.raw.is_none() && Path::new(&clash.name.text) == path)
            });
        }
        if let Some(own) = args.retry_left_in_place_raw.as_mut() {
            own.retain(|raw| {
                !clashes
                    .iter()
                    .any(|clash| clash.name.raw.as_ref() == Some(raw))
            });
        }
        let (names, raw_names) = retry_names(sent.iter());
        // TREE_FIDELITY D7 (slice 3): and which of them are a directory's
        // entry — by the record's word, else its log's — asked for as the
        // directory each is. Named only, a directory freed since was a name
        // the source reported not found.
        let directories: FailedIdentities = sent
            .iter()
            .filter(|identity| {
                record.failures.iter().any(|failure| {
                    failure.directory && failure.path == identity.0 && failure.raw == identity.1
                }) || logged_left.directories.contains(*identity)
            })
            .cloned()
            .collect();
        let (directory_names, directory_raw_names) = retry_names(directories.iter());
        args.retry_directories = (!directory_names.is_empty()).then_some(directory_names);
        args.retry_directories_raw =
            (!directory_raw_names.is_empty()).then_some(directory_raw_names);
        // cr-ecm11-1: as they failed. A source that is one file failed
        // under the empty path, and that is what its retry asks for —
        // the source itself, not whatever now bears its name.
        args.retry_only = Some(names);
        args.retry_only_raw = Some(raw_names);
        args.retry_places = Some(std::sync::Arc::new(places));
        args.retry_clashes = (!clashes.is_empty()).then_some(clashes);
        "copy"
    };
    Ok(Some(JobToRun {
        verb: verb.to_string(),
        args,
        origin: RunOrigin {
            saved_job: record.saved_job.clone(),
            parent: Some((record.run_id.clone(), record.attempt)),
        },
    }))
}

/// retry-of-unfinished-run-noop: what `blit jobs retry` says of a run that
/// did not reach its end before it runs it again — how it ended, by the
/// record's outcome, and what the retry does.
fn unfinished_line(record: &RunRecord, spec: &JobSpec) -> String {
    let how = match (&record.state, record.outcome) {
        (RunState::Interrupted, _) | (_, Some(Outcome::Interrupted)) => {
            "its command stopped before the run ended"
        }
        (_, Some(Outcome::Cancelled)) => "it was cancelled",
        _ => "it stopped before its end",
    };
    let job = shown_text(&record.run_id);
    if spec.verb == "mirror" {
        // The retry of a mirror deletes nothing: said, with the way to make
        // the deletions — the mirror itself, run again AS IT WAS RUN. No
        // command is made up from its two paths: a mirror without that
        // run's options (its filters, what it may delete) is another
        // mirror, and deletes by other rules. The run is kept with all of
        // them, so it is the run that is named.
        return format!(
            "blit: job {job} did not finish ({how}): its retry copies what the mirror sends \
             and deletes nothing. The mirror's deletions were not made, or not all of them; \
             to make them, run the mirror itself again, with the options it had: \
             blit jobs save {job} NAME, then blit jobs run NAME"
        );
    }
    format!(
        "blit: job {job} did not finish ({how}); its retry runs the {} again",
        shown_text(&spec.verb)
    )
}

/// Whether a failed file's write left the run's own incomplete copy at the
/// destination, by the file's identity — its text, or its bytes when its
/// name is not UTF-8 (review cr-jl4fix2-1: two names of one text never
/// share the status): the record's lists, or what this machine's log said.
fn is_left_in_place(
    record: &RunRecord,
    logged: &HashSet<(String, Option<String>)>,
    path: &str,
    raw: Option<&str>,
) -> bool {
    let in_record = match raw {
        Some(raw) => record.left_in_place_raw.iter().any(|left| left == raw),
        None => record.left_in_place.iter().any(|left| left == path),
    };
    in_record || logged.contains(&(path.to_string(), raw.map(str::to_string)))
}

/// What this machine's log of a run says of the files whose write left
/// the run's own incomplete copy, when it was read.
#[derive(Default)]
struct LoggedLeftovers {
    /// A log of the run was found and read.
    read: bool,
    /// Every log of the run here is finished, ends with its `run-end` and
    /// lost nothing: it settles a file's status both ways.
    complete: bool,
    left: HashSet<(String, Option<String>)>,
    /// cr-ecm34-6, cr-ecm35-5: the failed files whose events do not say
    /// whether they left their copy, by identity: for those, `left` is not
    /// the answer.
    left_unknown: HashSet<(String, Option<String>)>,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at each failed file's
    /// place as the run ended, as the log said it (`file-place`), by
    /// identity — for a file the record does not say it of.
    places: HashMap<(String, Option<String>), job_log::PlaceAtEnd>,
    /// TREE_FIDELITY D7 (slice 3): the failed entries the log says are a
    /// directory's, by identity — for a file the record does not name.
    directories: HashSet<(String, Option<String>)>,
    /// cr-ecm40-2: the files whose events SAY what their failure left — a
    /// failure with its disposition, a copy that landed it, a removal — by
    /// identity. A file the log never mentions is not among them: absent
    /// from `left_unknown` says nothing of it.
    settled: HashSet<(String, Option<String>)>,
}

/// The failed files that left the run's own incomplete copy, by identity.
/// Reviews cr-jl4fix3-1, cr-jl4fix4-1: a record from before its lists kept
/// identities filed a raw-named file under its text, so from such a record
/// a raw-named failure whose text is in the text list is ambiguous — its
/// own leftover, or a UTF-8 sibling's. This machine's log settles it: a log
/// that names the exact identity makes it the run's own; a complete log
/// that does not makes it not; an absent or incomplete log leaves it
/// unknowable, and the retry is refused, as when the list is not whole.
fn own_leftovers(
    record: &RunRecord,
    failed: &HashSet<(String, Option<String>)>,
    logged: &LoggedLeftovers,
) -> Result<HashSet<(String, Option<String>)>> {
    let mut own = HashSet::new();
    for identity in failed {
        let (path, raw) = identity;
        if is_left_in_place(record, &logged.left, path, raw.as_deref()) {
            own.insert(identity.clone());
            continue;
        }
        let ambiguous = !record.left_in_place_exact
            && raw.is_some()
            && record.left_in_place.iter().any(|left| left == path);
        if ambiguous && !(logged.read && logged.complete && !logged.left_unknown.contains(identity))
        {
            eyre::bail!(
                "job {} ran with --ignore-existing, and its record (from an earlier blit) \
                 cannot say whether the failed file {} left its own incomplete copy at \
                 the destination, nor can this machine's log of the run; a retry could \
                 skip that copy as a file to keep, so it is not made",
                record.run_id,
                job_log::shown_name(path, raw.as_deref())
            );
        }
    }
    Ok(own)
}

/// Every file a run failed, by its text and bytes: its record's, completed
/// from this machine's log of the run when the record's list was cut
/// short — with, from the log's whole reasons, the texts of those whose
/// failed write left the run's own incomplete copy. An error when they are
/// still not all known — a retry would leave the rest.
/// cr-ecm39-3: whether every failed file's disposition is known — by a record
/// written so, or, for one from before, by the run's whole log, none of whose
/// failures says it is not known. Else the retry under --ignore-existing is
/// declined: it could keep a copy of the run's own as a file someone put
/// there, as one did, leaving a nine-byte partial for an eight-byte source.
fn dispositions_known(
    record: &RunRecord,
    failed: &HashSet<(String, Option<String>)>,
    logged: &LoggedLeftovers,
) -> Result<()> {
    if record.dispositions_exact {
        return Ok(());
    }
    if logged.read
        && logged.complete
        && failed.iter().all(|identity| {
            logged.settled.contains(identity) && !logged.left_unknown.contains(identity)
        })
    {
        return Ok(());
    }
    eyre::bail!(
        "job {} ran with --ignore-existing, and its record (from an earlier blit) cannot say \
         whether each failed file left its own incomplete copy at the destination, nor can this \
         machine's whole log of the run; a retry could keep such a copy as a file to keep, so it \
         is not made",
        record.run_id
    )
}

/// `need_log`: read the run's log whatever the record says (cr-ecm39-3).
fn failed_identities(
    config_dir: &Path,
    record: &RunRecord,
    need_log: bool,
) -> Result<(HashSet<(String, Option<String>)>, LoggedLeftovers)> {
    // cr-ecm34-7: every recorded failure is a file, whatever its name; the
    // failures no retry pass was given are not in the list, and the count
    // says the list is short. cr-ecm35-6: in a record that does not say so
    // — one from before — an entry named as the old synthetic count was is
    // not taken for a file: the run's log, which names files only, settles
    // it, and without a whole log nothing is retried.
    let legacy_entry = |failure: &blit_core::job_record::Failure| {
        !record.failures_are_files && failure.raw.is_none() && failure.path == LEGACY_UNRETRIED_PATH
    };
    let legacy = record.failures.iter().any(legacy_entry);
    let mut known: HashSet<(String, Option<String>)> = record
        .failures
        .iter()
        .filter(|failure| !legacy_entry(failure))
        .map(|failure| (failure.path.clone(), failure.raw.clone()))
        .collect();
    // cr-ecm37-6: a record names each file it failed once. One that names
    // more than it counts was saved by a build that could name a file twice
    // — by its name, and by a rendering of it shortened for the wire (before
    // cr-ecm36-3) — and which entry is the file cannot be told from the
    // record, nor from its log, which that build wrote the same way; its
    // words decide nothing. Nothing is retried. Retried, the rendering was
    // asked for as a file, and a second failure reported.
    if (known.len() as u64) > record.files_failed {
        eyre::bail!(
            "job {} names {} files for the {} it failed — a record from an earlier blit can \
             name a long file twice, once by a shortened rendering of its name, and which entry \
             is the file cannot be told — so nothing is retried; run the whole job again \
             instead (`blit jobs save {} <name>`, then `blit jobs run <name>`)",
            record.run_id,
            known.len(),
            record.files_failed,
            record.run_id
        );
    }
    let short = |known: &HashSet<(String, Option<String>)>| {
        record.failures_truncated || (known.len() as u64) < record.files_failed
    };
    let was_short = short(&known);
    let named_by_record = known.len();
    let mut logged = LoggedLeftovers::default();
    // Review cr-jl4fix4-1: a record from before its lists kept identities,
    // naming a raw-named failure whose text is in its text list, needs the
    // log whether or not its failure list is whole.
    let ambiguous_legacy = !record.left_in_place_exact
        && record.failures.iter().any(|failure| {
            failure.raw.is_some()
                && record
                    .left_in_place
                    .iter()
                    .any(|left| left == &failure.path)
        });
    if short(&known) || ambiguous_legacy || legacy || need_log {
        // Review cr-jl4-3: the run's terminal state, read from its log in
        // order — a file that failed, and was not landed by a later pass —
        // not every failure the run ever met.
        let logs = config_dir.join("jobs").join("logs");
        let found = job_log::logs_for_run(&logs, &record.run_id, None).unwrap_or_default();
        logged.complete = !found.is_empty();
        // Reviews cr-jl4fix5-1, cr-jl4fix6-1: a run's sessions on one
        // machine in one role are one stream, folded in attempt order (as
        // `logs_for_run` lists them) — a later attempt's copy clears an
        // earlier one's leftover, a later failure without one does not
        // revive it; one stream's events never clear another's evidence;
        // what each stream holds at its end is united.
        type Identities = HashSet<(String, Option<String>)>;
        let mut streams: HashMap<(String, Role), (Identities, Identities, Identities, Identities)> =
            HashMap::new();
        for log in found {
            let Ok(lines) = job_log::open_log(&log.path) else {
                logged.complete = false;
                continue;
            };
            logged.read = true;
            // cr-ecm40-1: and closed by its run — its own summary, which a
            // log recovery finished (`run-end` appended to what a crash
            // left), or one whose handles all went away, never holds — with
            // every event its writer numbered there, in order. Taken whole
            // so, a recovered log completed a record with what its crash
            // had lost, and the retry overwrote a file that had landed.
            // cr-ecm41-1, cr-ecm42-1: in the one shape every reader asks of
            // a log (`LogShape`): its summary holds the evidence that every
            // event reached it, and nothing follows its end. Events written
            // after the end, numbered on, completed a record. cr-ecm43-2: and
            // it is the log its name says: its run-start names that key.
            let mut shape = job_log::LogShape::of(log.key.clone());
            let (left, still_failed, unknown, said) = streams
                .entry((log.key.participant().to_string(), log.key.role()))
                .or_default();
            for line in lines {
                let Ok(LogLine::Event(event)) = line else {
                    shape.lost();
                    continue;
                };
                shape.take(&event);
                // log-not-its-own: a log that is not the one its name says
                // gives the retry nothing. Held only not to be whole, another
                // run's log under this run's name still added the files it
                // had failed to the ones retried, where the record's own
                // list was whole.
                if !shape.its_own() {
                    break;
                }
                match event.body {
                    job_log::EventBody::FileFailed {
                        path,
                        raw,
                        left_in_place,
                        directory,
                        ..
                    } => {
                        let identity = (path.clone(), raw.clone());
                        if directory {
                            logged.directories.insert(identity.clone());
                        }
                        if left_in_place.is_some() {
                            said.insert(identity.clone());
                        }
                        match left_in_place {
                            Some(true) => {
                                unknown.remove(&identity);
                                left.insert(identity);
                            }
                            // cr-ecm36-6: settled by what the destination
                            // shows, never by a failure saying nothing was
                            // left.
                            Some(false) => {}
                            None => {
                                unknown.insert(identity);
                            }
                        }
                        still_failed.insert((path, raw));
                    }
                    // A copy landed the file; a send only sent it — whether it
                    // landed is the destination's to say, so a send clears no
                    // leftover.
                    // TRANSFER_RULINGS T2 (a later retry): the latest said.
                    job_log::EventBody::FilePlace { path, raw, place } => {
                        logged.places.insert((path, raw), place);
                    }
                    job_log::EventBody::FileCopied { path, raw, .. } => {
                        let identity = (path, raw);
                        logged.places.remove(&identity);
                        // cr-ecm41-5: the evidence kept only for a file a
                        // failure is pending on — every copied name kept,
                        // a retry's reading grew with the run.
                        let pending = left.remove(&identity)
                            | unknown.remove(&identity)
                            | still_failed.remove(&identity);
                        if pending {
                            said.insert(identity);
                        }
                    }
                    job_log::EventBody::FileSent { path, raw } => {
                        still_failed.remove(&(path, raw));
                    }
                    // A file removed from the destination leaves nothing of
                    // the run's there.
                    job_log::EventBody::FileDeleted { path, raw } => {
                        let identity = (path, raw);
                        let pending = left.remove(&identity)
                            | unknown.remove(&identity)
                            | still_failed.contains(&identity);
                        if pending {
                            said.insert(identity);
                        }
                    }
                    _ => {}
                }
            }
            logged.complete &= log.finished && shape.whole();
        }
        for (left, still_failed, unknown, said) in streams.into_values() {
            logged.left.extend(left);
            logged.left_unknown.extend(unknown);
            logged.settled.extend(said);
            known.extend(still_failed);
        }
        if legacy && !(logged.read && logged.complete) {
            eyre::bail!(
                "job {} was recorded by an earlier blit, whose record may count the files no \
                 retry was given as one entry named {LEGACY_UNRETRIED_PATH}; without this \
                 machine's whole log of the run that entry cannot be told from a file of that \
                 name, so nothing is retried; run the whole job again instead (`blit jobs save \
                 {} <name>`, then `blit jobs run <name>`)",
                record.run_id,
                record.run_id
            );
        }
        // cr-ecm39-2: a list cut short is completed from the log only when the
        // log is whole. One that lost events can still name a failure a later
        // pass landed, which then stands in for one that is missing: the
        // count matched, the files did not, and the retry left a failed file
        // out and wrote over one that had landed.
        if was_short && !(logged.read && logged.complete) {
            eyre::bail!(
                "job {} names only {} of the {} files it failed, and this machine's log of the run \
                 is not whole, so which of them failed cannot be told; run the whole job again \
                 instead (`blit jobs save {} <name>`, then `blit jobs run <name>`)",
                record.run_id,
                named_by_record,
                record.files_failed,
                record.run_id
            );
        }
        if (known.len() as u64) < record.files_failed {
            eyre::bail!(
                "job {} names only {} of the {} files it failed, so a retry would leave the \
                 rest; run the whole job again instead (`blit jobs save {} <name>`, then \
                 `blit jobs run <name>`)",
                record.run_id,
                known.len(),
                record.files_failed,
                record.run_id
            );
        }
        // cr-ecm38-7: nor more, once the log has completed the list — the
        // record's own check (cr-ecm37-6) holds for what its log adds: a log
        // an earlier blit wrote can name a long file twice, once by a
        // rendering of its name, and which is the file cannot be told.
        if (known.len() as u64) > record.files_failed {
            eyre::bail!(
                "job {} failed {} files, and with its log it names {} — a log from an earlier \
                 blit can name a long file twice, once by a shortened rendering of its name, and \
                 which entry is the file cannot be told — so nothing is retried; run the whole \
                 job again instead (`blit jobs save {} <name>`, then `blit jobs run <name>`)",
                record.run_id,
                record.files_failed,
                known.len(),
                record.run_id
            );
        }
    }
    Ok((known, logged))
}

/// The name the synthetic entry for failures no retry pass was given bore
/// in a record from before cr-ecm34-7 (cr-ecm35-6): only a candidate, in
/// such a record, for its log to settle.
const LEGACY_UNRETRIED_PATH: &str = "(not retried)";

/// A retry's names (reviews cr-jl4-2, cr-jl4fix1-2): each failed file by
/// its text, or — a name that is not UTF-8, whose text names no file — by
/// its exact bytes, kept as bytes whatever this host is, so they reach a
/// remote source as they are; only the host that enumerates them turns them
/// into its paths. Bytes the record cannot give back fall to the text.
fn retry_names<'a>(
    failed: impl Iterator<Item = &'a (String, Option<String>)>,
) -> (HashSet<PathBuf>, HashSet<Vec<u8>>) {
    let mut names = HashSet::new();
    let mut raw_names = HashSet::new();
    for (path, raw) in failed {
        match raw.as_deref().and_then(blit_core::raw_name::unescape_raw) {
            Some(bytes) => {
                raw_names.insert(bytes);
            }
            None => {
                names.insert(PathBuf::from(path));
            }
        }
    }
    (names, raw_names)
}

/// TRANSFER_RULINGS T2 (a later retry): the failed files a retry of a copy
/// sends again, each with what the run found at its place — the record's
/// word, else its log's; nothing known, where neither says — and the clashes
/// it does not send: a file whose place held one the run vouched for under
/// another name is not sent again (sent, it would be written over the file
/// that won), and is the retry's failure from its start, the clash it is.
type FailedIdentities = HashSet<(String, Option<String>)>;
fn split_by_place(
    record: &RunRecord,
    logged: &LoggedLeftovers,
    failed: &FailedIdentities,
) -> (
    FailedIdentities,
    blit_core::claims::RetryPlaces,
    Vec<blit_core::claims::SameFile>,
) {
    let place_of = |identity: &(String, Option<String>)| {
        record
            .failures
            .iter()
            .find(|failure| failure.path == identity.0 && failure.raw == identity.1)
            .and_then(|failure| failure.place.clone())
            .or_else(|| logged.places.get(identity).cloned())
            .and_then(|place| place.place())
    };
    let mut places = blit_core::claims::RetryPlaces::new();
    let mut clashes = Vec::new();
    let mut sent = HashSet::new();
    for identity in failed {
        let name = record_name(&identity.0, identity.1.as_deref());
        match place_of(identity) {
            Some(blit_core::claims::Place::OtherName(other)) => {
                clashes.push(blit_core::claims::SameFile { name, other });
            }
            place => {
                places.insert(name, place);
                sent.insert(identity.clone());
            }
        }
    }
    clashes.sort_by(|a, b| (&a.name.text, &a.name.raw).cmp(&(&b.name.text, &b.name.raw)));
    (sent, places, clashes)
}

/// TRANSFER_RULINGS T2 (a later retry): a record's name of a failed file as
/// the exact name a transfer gives it — its text, and its bytes where the
/// record keeps them escaped (and they read back).
fn record_name(path: &str, raw: Option<&str>) -> blit_core::claims::EntryName {
    blit_core::claims::EntryName {
        text: path.to_string(),
        raw: raw.and_then(blit_core::raw_name::unescape_raw),
    }
}

/// R4: a job runs only on the machine it was made on; refused, naming
/// that machine (by ID, and by host name when it has one), anywhere else.
fn check_machine(config_dir: &Path, spec: &JobSpec) -> Result<()> {
    let machine = job_log::machine_id(config_dir)
        .map_err(|error| eyre::eyre!("this machine's ID: {error}"))?;
    if spec.machine != machine {
        let host = if spec.host.is_empty() {
            String::new()
        } else {
            format!(" ({})", spec.host)
        };
        eyre::bail!(
            "this job belongs to machine {}{host}; a job runs only on the machine it was made on",
            spec.machine
        );
    }
    Ok(())
}

/// The command line a job's spec stands for.
fn spec_args(config_dir: &Path, spec: &JobSpec) -> Result<crate::cli::TransferArgs> {
    // cr-ecm1-4: the arguments below never pass the command line's parser,
    // which is what refuses two options that cannot be taken together.
    if let Some((one, other)) = spec.options.conflict() {
        eyre::bail!("this job asks for both {one} and {other}; a transfer takes only one of them");
    }
    // LIST_JOBS rule 14: a job an earlier blit saved with a list kept the
    // list's lines, to read again at each run; nothing of that reading is
    // kept. Refused, nothing run, in words that say what to give instead.
    if spec.holds_an_earlier_list() {
        eyre::bail!("{}", job_record::EARLIER_LIST_REFUSAL);
    }
    let _ = config_dir;
    let o = &spec.options;
    let args = crate::cli::TransferArgs {
        source: spec.source.as_arg().to_string(),
        destination: spec.destination.as_arg().to_string(),
        dry_run: o.dry_run,
        checksum: o.checksum,
        size_only: o.size_only,
        ignore_times: o.ignore_times,
        ignore_existing: o.ignore_existing,
        force: o.force,
        delete_scope: o.delete_scope.clone(),
        resume: o.resume,
        drop_windows_metadata: o.drop_windows_metadata,
        retries: o.retries,
        retry_wait: o.retry_wait,
        retry: o.retry,
        wait: o.wait,
        exclude: o.exclude.clone(),
        include: o.include.clone(),
        match_case: o.match_case,
        ignore_case: o.ignore_case,
        min_size: o.min_size.clone(),
        max_size: o.max_size.clone(),
        min_age: o.min_age.clone(),
        max_age: o.max_age.clone(),
        force_grpc: o.force_grpc,
        detach: o.detach,
        null: o.null,
        yes: o.yes,
        // LIST_JOBS "Running": a list's job runs its entries.
        selection: spec.selection.clone().map(std::sync::Arc::new),
        ..Default::default()
    };
    Ok(args)
}

/// `blit jobs log` (JOB_LOGS jl-1b, jl-2): each log kept for the job — by
/// the daemon named first, or on this machine — or the one log file named,
/// as text or, with `--json`, as its JSON lines.
async fn run_jobs_log(args: JobsLogArgs) -> Result<()> {
    let role = args.role.map(|role| match role {
        LogRole::Initiator => Role::Initiator,
        LogRole::Source => Role::Source,
        LogRole::Destination => Role::Destination,
    });
    let json = args.json;
    let Some(job_id) = args.job_id else {
        let target = args.target;
        let went_on = detached_ending(&target).await;
        let shown = {
            let target = target.clone();
            tokio::task::spawn_blocking(move || {
                let mut out = crate::output::Stdout;
                write_local_log(&mut out, &target, role, json)
            })
            .await
            .context("reading the log")?
        };
        if let Some(went_on) = went_on {
            // Its daemon's words and names, on one line.
            eprintln!("blit: {}", shown_text(&went_on));
        }
        return shown;
    };
    let remote = RemoteEndpoint::parse(&args.target)
        .with_context(|| format!("parsing remote endpoint '{}'", args.target))?;
    let mut first = true;
    let asked = job_id.clone();
    jobs::read_job_logs(&remote, &job_id, role, false, move |header, lines| {
        let (start, mut lines) = opened_with_start(lines)?;
        if !is_asked_for(start.as_ref(), &asked) {
            // Another pass's, from a daemon that sends a run's every log
            // for a job's ID: read past it.
            std::io::copy(&mut lines, &mut std::io::sink())?;
            return Ok(());
        }
        let mut out = crate::output::Stdout;
        if json {
            write_json_log(&mut out, lines)?;
        } else {
            if !first {
                writeln!(out)?;
            }
            write_text_log(&mut out, &Heading::from_daemon(&header), lines)?;
        }
        first = false;
        out.flush()?;
        Ok(())
    })
    .await?;
    // jobs-watch-other-pass: and the run's other passes, which it does not
    // show.
    if let Ok(state) = jobs::query(&remote, 0).await {
        if let Some(note) = other_passes_note(&state, &args.target, &job_id) {
            eprintln!("{note}");
        }
    }
    Ok(())
}

/// A daemon's log as it arrives, its first line read: the `run-start` it
/// begins with, when it does, and every line of it still to be read.
fn opened_with_start(
    mut lines: Box<dyn BufRead + Send>,
) -> Result<(Option<job_log::RunStart>, Box<dyn BufRead + Send>)> {
    let mut first = Vec::new();
    lines.read_until(b'\n', &mut first)?;
    let start = match LogLines::new(Box::new(std::io::Cursor::new(first.clone()))).next() {
        Some(Ok(LogLine::Event(job_log::Event {
            body: job_log::EventBody::RunStart(start),
            ..
        }))) => Some(*start),
        _ => None,
    };
    Ok((
        start,
        Box::new(std::io::Read::chain(std::io::Cursor::new(first), lines)),
    ))
}

/// jobs-watch-other-pass: whether a log a daemon sent for the ID `asked` is
/// one asked for — the job's own (its `run-start` names the job) or, asked
/// by a run's ID, any log of that run. A daemon before this sent every log
/// of a job's run for its ID: a retry pass's ID gave the main pass's log
/// and failures. Told by the log's own fields, never its text; a log whose
/// first line is not its `run-start` cannot be told, and is taken as sent.
fn is_asked_for(start: Option<&job_log::RunStart>, asked: &str) -> bool {
    start.is_none_or(|start| start.run.job_id.as_deref() == Some(asked) || start.run_id == asked)
}

/// jobs-watch-other-pass: what to say of the run the transfer `transfer_id`
/// is a pass of, when the daemon's recent transfers hold other passes of it
/// — the run each belongs to is the daemon's own record of it (`run_id`).
/// `None` when it names no run for the transfer, or no other pass.
fn other_passes_note(state: &DaemonState, remote_arg: &str, transfer_id: &str) -> Option<String> {
    let run = state
        .recent
        .iter()
        .find(|record| record.transfer_id == transfer_id)
        .map(|record| record.run_id.as_str())
        .filter(|run| !run.is_empty())?;
    let others: Vec<&str> = state
        .recent
        .iter()
        .filter(|record| record.run_id == run && record.transfer_id != transfer_id)
        .map(|record| record.transfer_id.as_str())
        .collect();
    if others.is_empty() {
        return None;
    }
    Some(format!(
        "blit: transfer {transfer_id} is one pass of run {run}; its other pass(es) on \
         {remote_arg}: {}; `blit jobs log {remote_arg} {run}` shows every pass",
        others.join(", ")
    ))
}

/// [`other_passes_note`], printed, from the daemon's state as it is now.
async fn print_other_passes(remote: &RemoteEndpoint, remote_arg: &str, transfer_id: &str) {
    if let Ok(state) = jobs::query(remote, 0).await {
        if let Some(note) = other_passes_note(&state, remote_arg, transfer_id) {
            eprintln!("{note}");
        }
    }
}

/// For a job run here that went on on a daemon (`--detach`): how it ended
/// there, once the daemon is asked (its record is updated), or why that is
/// not known yet. `None` for any other job, or a file.
async fn detached_ending(target: &str) -> Option<String> {
    if job_record::names_a_path(target) || !job_log::valid_id(target) {
        return None;
    }
    let store = RunStore::new(crate::run_log::runs_dir(
        &blit_core::config::config_dir().ok()?,
    ));
    let loaded = {
        let (store, run_id) = (store.clone(), target.to_string());
        tokio::task::spawn_blocking(move || store.load(&run_id))
            .await
            .ok()?
            .ok()?
    };
    let RunState::Waiting { daemon, job_id } = loaded.1.state.clone() else {
        return None;
    };
    let (record, note) = settle_detached(&store, loaded.1).await;
    let there = format!("`blit jobs log {daemon} {job_id}` shows its log there");
    Some(match (note, record.outcome) {
        (Some(note), _) => format!("job {target} went on on {daemon} as job {job_id}: {note}"),
        (None, Some(outcome)) => {
            let detail = record
                .detail
                .map(|detail| format!(": {detail}"))
                .unwrap_or_default();
            format!(
                "job {target} went on on {daemon} as job {job_id} and ended {}{detail}; {there}",
                outcome.as_str()
            )
        }
        (None, None) => format!("job {target} went on on {daemon} as job {job_id}; {there}"),
    })
}

/// What `blit jobs log` prints above a log's text.
struct Heading {
    role: String,
    participant: String,
    attempt: u32,
    /// Why the log may not be finished, when it is not.
    unfinished: Option<&'static str>,
}

impl Heading {
    fn from_daemon(header: &JobLogHeader) -> Self {
        Self {
            role: header.role.clone(),
            participant: header.participant.clone(),
            attempt: header.attempt,
            unfinished: (!header.finished)
                .then_some("the job is running, or the daemon stopped during it"),
        }
    }

    fn from_disk(role: Role, participant: &str, attempt: u32, finished: bool) -> Self {
        Self {
            role: role.as_str().to_string(),
            participant: participant.to_string(),
            attempt,
            unfinished: (!finished).then_some("the job is running"),
        }
    }
}

/// `blit jobs log <job-id|file>` (jl-2): a job run on this machine — every
/// log kept for it here — or the one log file named. A name that is a file
/// is read as one; any other is a job ID.
fn write_local_log(
    out: &mut impl Write,
    target: &str,
    role: Option<Role>,
    json: bool,
) -> Result<()> {
    let file = Path::new(target);
    // Review cr-jl3b-1: a path is a file, a bare word a job ID.
    let logs: Vec<(PathBuf, Heading)> = if job_record::names_a_path(target) {
        if role.is_some() {
            eyre::bail!("--role picks among a job's logs; {target} is one log file");
        }
        if json {
            // Any file's lines as stored, a damaged log's too.
            write_json_log(out, open_stored(file)?)?;
            out.flush()?;
            return Ok(());
        }
        let start =
            job_log::read_start(file).with_context(|| format!("reading {}", file.display()))?;
        let heading = Heading::from_disk(
            start.role,
            &start.participant,
            start.attempt,
            !job_log::is_partial(file),
        );
        vec![(file.to_path_buf(), heading)]
    } else if job_log::valid_id(target) {
        let dir = crate::run_log::logs_dir(&blit_core::config::config_dir()?);
        let found = job_log::logs_for_run(&dir, target, role)?;
        if found.is_empty() {
            eyre::bail!(
                "no log for job {target} on this machine (`blit jobs list` shows the \
                 jobs kept here; for a daemon's job, name its host first: \
                 `blit jobs log <host> <job-id>`)"
            );
        }
        found
            .into_iter()
            .map(|log| {
                let heading = Heading::from_disk(
                    log.key.role(),
                    log.key.participant(),
                    log.key.attempt(),
                    log.finished,
                );
                (log.path, heading)
            })
            .collect()
    } else {
        eyre::bail!("{target} is not a log file or a job ID");
    };
    for (index, (path, heading)) in logs.iter().enumerate() {
        let lines = open_stored(path)?;
        if json {
            write_json_log(out, lines)?;
        } else {
            if index > 0 {
                writeln!(out)?;
            }
            write_text_log(out, heading, lines)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// A log file's lines as stored.
fn open_stored(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    std::fs::File::open(path)
        .and_then(job_log::decode)
        .with_context(|| format!("reading {}", path.display()))
}

fn write_text_log(
    out: &mut impl Write,
    heading: &Heading,
    lines: Box<dyn BufRead + Send>,
) -> Result<()> {
    let unfinished = heading
        .unfinished
        .map(|why| format!(" — not finished: {why}"))
        .unwrap_or_default();
    // jobs-list-raw-paths: every line of the log on one line of what is
    // shown — its names, paths and reasons as a note is shown
    // (`shown_text`). A source holding a line break made a line of its
    // own here too. `--json` keeps the exact text.
    writeln!(
        out,
        "== {} log from machine {} (attempt {}){unfinished} ==",
        shown_text(&heading.role),
        shown_text(&heading.participant),
        heading.attempt
    )?;
    for line in LogLines::new(lines) {
        match line? {
            LogLine::Event(event) => writeln!(out, "{}", shown_text(&job_log::text_line(&event)))?,
            LogLine::Unreadable { line, torn: true } => {
                writeln!(out, "(line {line} was cut short)")?
            }
            LogLine::Unreadable { line, torn: false } => {
                writeln!(out, "(line {line} is not a log event)")?
            }
        }
    }
    Ok(())
}

/// The log's lines as stored. A log cut short mid-line still ends with a
/// newline, so the next log starts on a line of its own.
fn write_json_log(out: &mut impl Write, mut lines: Box<dyn BufRead + Send>) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        out.write_all(&line)?;
        if !line.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
    }
}

async fn run_jobs_list(args: JobsListArgs) -> Result<()> {
    let Some(remote) = args.remote else {
        return local_jobs_list(args.recent_limit, args.json).await;
    };
    let remote = RemoteEndpoint::parse(&remote)
        .with_context(|| format!("parsing remote endpoint '{remote}'"))?;
    let state = jobs::query(&remote, args.recent_limit).await?;

    if args.json {
        print_json(&state)?;
    } else {
        print_human(&remote, &state);
    }
    Ok(())
}

/// `blit jobs list` with no host (jl-2, jl-3): the jobs run on this
/// machine, newest first — `limit` of them, or all when 0 — from their run
/// records, each run still going on a daemon (`--detach`) asked how it
/// ended first.
async fn local_jobs_list(limit: u32, json: bool) -> Result<()> {
    let config_dir = blit_core::config::config_dir()?;
    let store = RunStore::new(crate::run_log::runs_dir(&config_dir));
    let logs = config_dir.join("jobs").join("logs");
    let listed = {
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.list())
            .await
            .context("listing the jobs")?
    }
    .with_context(|| format!("reading {}", store.dir().display()))?;
    let mut runs: Vec<(StoredRun, Option<String>)> = Vec::new();
    for run in listed.into_iter().take(if limit == 0 {
        usize::MAX
    } else {
        limit as usize
    }) {
        let (record, note) = settle_detached(&store, run.record.clone()).await;
        runs.push((StoredRun { record, ..run }, note));
    }
    let saved = SavedJobs::new(crate::run_log::saved_dir(&config_dir));
    tokio::task::spawn_blocking(move || {
        let saved_jobs = saved
            .list()
            .with_context(|| format!("reading {}", saved.dir().display()))?;
        let mut out = crate::output::Stdout;
        write_local_list(&mut out, &store, &logs, &runs, &saved, &saved_jobs, json)
    })
    .await
    .context("listing the jobs")?
}

/// A run's record once the daemon a `--detach` run went on has said how it
/// ended (plan "Detached jobs"): updated here, so the daemon is not asked
/// again. While it goes on, or when the daemon cannot be asked, the record
/// as it was, with a note saying so.
pub(crate) async fn settle_detached(
    store: &RunStore,
    record: RunRecord,
) -> (RunRecord, Option<String>) {
    let RunState::Waiting { daemon, .. } = &record.state else {
        return (record, None);
    };
    let daemon = daemon.clone();
    match job_record::ask_daemon(&record).await {
        Ok(DaemonAnswer::Ended(ended)) => {
            let ended = *ended;
            let saved = {
                let (store, ended) = (store.clone(), ended.clone());
                tokio::task::spawn_blocking(move || store.update(&ended)).await
            };
            match saved {
                Ok(Ok(())) => (ended, None),
                Ok(Err(error)) => (ended, Some(format!("could not update its record: {error}"))),
                Err(error) => (ended, Some(format!("could not update its record: {error}"))),
            }
        }
        Ok(DaemonAnswer::Going) => (record, Some(format!("still going on {daemon}"))),
        Err(error) => (record, Some(format!("could not ask {daemon}: {error:#}"))),
    }
}

fn write_local_list(
    out: &mut impl Write,
    store: &RunStore,
    logs: &Path,
    runs: &[(StoredRun, Option<String>)],
    saved: &SavedJobs,
    saved_jobs: &[(String, std::io::Result<JobFile>)],
    json: bool,
) -> Result<()> {
    let saved_rows = saved_jobs.iter().map(|(name, job)| match job {
        // LIST_JOBS rule 12: the note as stored, exactly — `null` for none.
        Ok(job) => serde_json::json!({
            "name": name,
            "verb": job.spec.verb,
            "source": job.spec.source.as_arg(),
            "destination": job.spec.destination.as_arg(),
            "note": job.note,
            // LIST_JOBS "The saved selection": for people, what list it was
            // made from.
            "list": job.spec.selection.as_ref().map(|selection| serde_json::json!({
                "name": selection.list,
                "lines": selection.lines,
                "skipped": selection.skipped,
                "entries": selection.entries.len(),
            })),
            "file": saved.dir().join(format!("{name}.json")).display().to_string(),
        }),
        Err(error) => serde_json::json!({ "name": name, "error": error.to_string() }),
    });
    if json {
        let jobs: Vec<serde_json::Value> = runs
            .iter()
            .map(|(run, note)| {
                let mut row = serde_json::to_value(&run.record)?;
                row["spec_file"] = run.spec_path.display().to_string().into();
                row["record_file"] = run.record_path.display().to_string().into();
                if let Some(log) = initiator_log(logs, &run.record.run_id) {
                    row["log"] = log.display().to_string().into();
                }
                if let Some(note) = note {
                    row["note"] = note.clone().into();
                }
                Ok(row)
            })
            .collect::<Result<_, serde_json::Error>>()?;
        let listing = serde_json::json!({
            "runs_dir": store.dir().display().to_string(),
            "jobs": jobs,
            "saved_dir": saved.dir().display().to_string(),
            "saved": saved_rows.collect::<Vec<_>>(),
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&listing)?)?;
    } else {
        if runs.is_empty() {
            writeln!(out, "Jobs on this machine: (none)")?;
        } else {
            writeln!(out, "Jobs on this machine ({}), newest first:", runs.len())?;
            for (run, note) in runs {
                write!(out, "  {}", local_row(&run.record))?;
                match note {
                    Some(note) => writeln!(out, " — {}", shown_text(note))?,
                    None => writeln!(out)?,
                }
            }
        }
        if !saved_jobs.is_empty() {
            writeln!(out)?;
            writeln!(out, "Saved jobs ({}):", saved_jobs.len())?;
            for (name, job) in saved_jobs {
                match job {
                    Ok(job) => {
                        // jobs-list-raw-paths: on one line, as a note is.
                        writeln!(
                            out,
                            "  {}  {}  {} -> {}",
                            shown_text(name),
                            shown_text(&job.spec.verb),
                            shown_text(job.spec.source.as_arg()),
                            shown_text(job.spec.destination.as_arg())
                        )?;
                        // LIST_JOBS rule 12: under its job, on one line of
                        // its own, set off by its label.
                        if let Some(note) = &job.note {
                            writeln!(out, "    note: {}", shown_text(note))?;
                        }
                        // LIST_JOBS "The saved selection": the list it was
                        // made from, for people.
                        if let Some(selection) = &job.spec.selection {
                            writeln!(out, "    list: {}", list_said(selection))?;
                        }
                    }
                    Err(error) => writeln!(
                        out,
                        "  {}  (unreadable: {})",
                        shown_text(name),
                        shown_text(&error.to_string())
                    )?,
                }
            }
        }
    }
    out.flush()?;
    Ok(())
}

/// LIST_JOBS: what a saved job's list was, in words — its file's name, how
/// many lines it had, the entries it made and the lines skipped.
pub(crate) fn list_said(selection: &blit_core::list_jobs::Selection) -> String {
    format!(
        "{} ({} line{}: {} entr{}, {} skipped)",
        shown_text(&selection.list),
        selection.lines,
        if selection.lines == 1 { "" } else { "s" },
        selection.entries.len(),
        if selection.entries.len() == 1 {
            "y"
        } else {
            "ies"
        },
        selection.skipped
    )
}

/// This machine's own log of the run, if it kept one.
fn initiator_log(logs: &Path, run_id: &str) -> Option<PathBuf> {
    job_log::logs_for_run(logs, run_id, Some(Role::Initiator))
        .ok()?
        .into_iter()
        .next()
        .map(|log| log.path)
}

/// One job's line in `blit jobs list` (no host): its ID, when it started,
/// what it did, and where it is or how it ended.
fn local_row(record: &RunRecord) -> String {
    let started = i64::try_from(record.started_ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "-".into());
    // jobs-list-raw-paths: each of the run's own texts on one line
    // (`shown_text`); a source holding a line break made a line of its own,
    // which could read as another job.
    let mut status = match &record.state {
        RunState::Running => "running".to_string(),
        RunState::Waiting { daemon, job_id } => format!(
            "waiting on {} (job {})",
            shown_text(daemon),
            shown_text(job_id)
        ),
        RunState::Interrupted | RunState::Finished => record
            .outcome
            .map_or(record.state.as_str(), Outcome::as_str)
            .to_string(),
    };
    if !matches!(record.state, RunState::Running | RunState::Waiting { .. }) {
        if let Some(detail) = &record.detail {
            status.push_str(&format!(": {}", shown_text(detail)));
        }
    }
    if record.state == RunState::Finished {
        // cancelled-record-zero-counts: a run that stopped with no account
        // of what it did says so, never a count of nothing.
        if record.counts_not_known {
            status.push_str(" (what landed before it stopped is not known)");
        } else {
            // TREE_FIDELITY D9 (slice 3): the directories made, beside the
            // files, where any were.
            let mut made = if record.directories_made > 0 {
                format!(", {} dir(s) made", record.directories_made)
            } else {
                String::new()
            };
            // TREE_FIDELITY D9 (slice 5): and the links made.
            if record.links_made > 0 {
                made.push_str(&format!(", {} link(s) made", record.links_made));
            }
            // TREE_FIDELITY D9 (slice 4): and how many were not carried,
            // where any were — beside the failed files' count, as the run's
            // outcome says what they were (`Outcome::of_an_ended_run`).
            let not_carried = if record.not_carried.is_empty() {
                String::new()
            } else {
                format!(", {} not carried", record.not_carried.total())
            };
            status.push_str(&format!(
                " ({} copied{made}, {} deleted, {} failed{not_carried})",
                record.files_copied, record.files_deleted, record.files_failed
            ));
        }
    }
    format!(
        "{}  {started}  {}  {} -> {}  {status}",
        shown_text(&record.run_id),
        shown_text(&record.verb),
        shown_text(&record.source),
        shown_text(&record.destination)
    )
}

async fn run_jobs_cancel(args: JobsCancelArgs) -> Result<ExitCode> {
    // cancel-refusal-wrong-exit: an empty ID is a value the command does
    // not take; the daemon refused it in its wire's own names.
    if args.transfer_id.trim().is_empty() {
        eprintln!("blit: jobs cancel: a transfer ID is needed");
        return Ok(ExitCode::from(2));
    }
    let remote = RemoteEndpoint::parse(&args.remote)
        .with_context(|| format!("parsing remote endpoint '{}'", args.remote))?;
    let outcome = jobs::cancel(&remote, &args.transfer_id).await?;
    if args.json {
        print_cancel_json(&outcome);
    } else {
        print_cancel_human(&remote, &outcome);
    }
    Ok(cancel_exit_code(&outcome))
}

/// Map [`CancelJobOutcome`] to the contract's exit codes.
/// Pulled out as a sync helper so unit tests can pin the
/// mapping without spinning up a tonic server.
pub(crate) fn cancel_exit_code(outcome: &CancelJobOutcome) -> ExitCode {
    match outcome {
        CancelJobOutcome::Cancelled { .. } => ExitCode::SUCCESS,
        CancelJobOutcome::NotFound { .. } => ExitCode::from(1),
        CancelJobOutcome::Unsupported { .. } | CancelJobOutcome::Refused { .. } => {
            ExitCode::from(2)
        }
    }
}

/// Snapshot of the active row's metadata, captured by the
/// initial `GetState` before the streaming loop. Used to merge
/// the wire `TransferComplete` / `TransferError` event's
/// (sparse) fields back into the pre-existing
/// `WatchSnapshot::Finished` JSON schema so JSON-Lines
/// consumers see a stable terminal shape on both the
/// snapshot-finished and stream-finished paths.
struct ActiveSnapshot {
    kind: i32,
    peer: String,
    module: String,
    path: String,
    start_unix_ms: u64,
    bytes_completed: u64,
    files_completed: u64,
}

impl ActiveSnapshot {
    /// jobs-watch-counts-from-watch-start: a progress event as the watch
    /// shows it — the transfer's own totals, and its rate over its run:
    /// what it moved since it started, in bytes a second. `None` for an
    /// event behind what the watch has shown: one the daemon replays from
    /// before the watch began (`replay_recent`). Shown, those counted the
    /// transfer from nothing again after the watch's first line had its
    /// totals, and the rate of one tick swung between nothing and a burst.
    fn progress(&mut self, p: &blit_core::generated::TransferProgress, now_ms: u64) -> Option<u64> {
        if p.bytes_completed < self.bytes_completed || p.files_completed < self.files_completed {
            return None;
        }
        self.bytes_completed = p.bytes_completed;
        self.files_completed = p.files_completed;
        let elapsed_ms = now_ms.saturating_sub(self.start_unix_ms);
        Some(if elapsed_ms == 0 {
            0
        } else {
            u64::try_from(u128::from(p.bytes_completed) * 1000 / u128::from(elapsed_ms))
                .unwrap_or(u64::MAX)
        })
    }

    /// Merge with a `TransferComplete` to produce a
    /// `TransferRecord`-shaped value that matches the JSON
    /// schema emitted by `print_watch_json(Finished(...))`.
    fn to_finished_complete(
        &self,
        c: &blit_core::generated::TransferComplete,
    ) -> blit_core::generated::TransferRecord {
        blit_core::generated::TransferRecord {
            transfer_id: c.transfer_id.clone(),
            kind: self.kind,
            peer: self.peer.clone(),
            module: self.module.clone(),
            path: self.path.clone(),
            start_unix_ms: self.start_unix_ms,
            duration_ms: c.duration_ms,
            bytes: c.bytes,
            files: c.files,
            tcp_fallback_used: c.tcp_fallback_used,
            ok: true,
            error_message: String::new(),
            files_failed: c.files_failed,
            run_id: String::new(),
            not_carried: c.not_carried.clone(),
            ..Default::default()
        }
    }

    /// Merge with a `TransferError` to produce the same shape.
    /// `duration_ms` derives from `start_unix_ms` since the
    /// event itself doesn't carry it; partial bytes/files come from the
    /// initial active snapshot.
    fn to_finished_error(
        &self,
        e: &blit_core::generated::TransferError,
    ) -> blit_core::generated::TransferRecord {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let duration_ms = now_ms.saturating_sub(self.start_unix_ms);
        blit_core::generated::TransferRecord {
            transfer_id: e.transfer_id.clone(),
            kind: self.kind,
            peer: self.peer.clone(),
            module: self.module.clone(),
            path: self.path.clone(),
            start_unix_ms: self.start_unix_ms,
            duration_ms,
            bytes: self.bytes_completed,
            files: self.files_completed,
            tcp_fallback_used: false,
            ok: false,
            error_message: e.message.clone(),
            files_failed: 0,
            run_id: String::new(),
            cancelled: e.cancelled,
            ..Default::default()
        }
    }
}

/// Stream live progress for a single transfer until it
/// terminates or the optional timeout fires. Uses the c-2
/// `Subscribe` RPC scoped by c-5a's `transfer_id_filter` so
/// the CLI only receives events for the watched transfer.
///
/// Exit codes:
///
///   Finished + ok=true, no file failed → 0
///   Finished + ok=false, or files failed → 1 (the failed files are
///                              named from the job's log)
///   NotFound             → 2 (id never seen, or completed
///                              before subscribe + rotated out
///                              of the recent ring)
///   Timeout while active → 3 (deadline fired before any
///                              terminal event arrived)
///
/// Flow:
/// 1. Open the Subscribe stream FIRST — registers our
///    per-subscriber forwarder with the daemon so any terminal
///    event fired after this point lands in the mpsc and is
///    observable on the loop's first `message().await`.
/// 2. Query GetState. Three branches:
///    - Already in recent[] → drop stream, emit terminal,
///      return appropriate exit code.
///    - In active[]        → emit initial line, cache active
///      metadata, fall through to stream loop.
///    - NotFound           → emit not-found, return 2.
/// 3. Consume Subscribe stream events for the transfer:
///    - TransferProgress → update progress line / JSON.
///    - TransferComplete → emit terminal line, return 0 — or 1, naming
///      the failed files, when any failed.
///    - TransferError    → emit failed line, return 1.
///    - TransferStarted  → ignored (initial GetState already
///      reported state).
/// 4. Stream errors fall back to a final GetState query so a
///    Subscribe Lagged or daemon disconnect doesn't leave the
///    operator without a terminal answer.
async fn run_jobs_watch(args: JobsWatchArgs) -> Result<ExitCode> {
    let remote = RemoteEndpoint::parse(&args.remote)
        .with_context(|| format!("parsing remote endpoint '{}'", args.remote))?;
    if args.transfer_id.trim().is_empty() {
        eyre::bail!("transfer_id must not be empty");
    }
    let deadline = if args.timeout_secs > 0 {
        Some(Instant::now() + Duration::from_secs(args.timeout_secs))
    } else {
        None
    };

    if !args.json {
        eprintln!(
            "Watching transfer {} on {} (streaming)...",
            args.transfer_id,
            remote.display(),
        );
    }

    // c-6 round 2: subscribe FIRST so terminal events that
    // fire between the snapshot and our stream registration
    // land in the per-subscriber mpsc and are observable on
    // the loop's first `message().await`. The original
    // ordering (GetState first, Subscribe second) allowed a
    // race: transfer was Active at snapshot time, then drained
    // before Subscribe registered, terminal events broadcast
    // before our receiver existed, no replay (c-5b deferred),
    // and the stream hung forever waiting for a transfer_id
    // that's never going to fire again.
    // c-7: ask for replay_recent so any TransferProgress
    // events that fired between our snapshot and the next
    // tick land in the stream immediately instead of waiting
    // up to ~100ms. The replayed TransferStarted that comes
    // through is harmless — the loop's TransferStarted arm is
    // a no-op since the initial GetState already rendered the
    // active line.
    let mut stream = jobs::subscribe(&remote, &args.transfer_id, true).await?;

    // Step 1: GetState snapshot so we handle the already-
    // completed and never-existed cases (and the in-flight
    // case where we want to render an initial line + cache
    // metadata for terminal JSON merge).
    let state = jobs::query(&remote, 0).await?;
    let snap = jobs::watch_snapshot(&state, &args.transfer_id);
    let mut active_snapshot = match &snap {
        WatchSnapshot::Finished(r) => {
            if args.json {
                print_watch_json(&snap);
            } else {
                emit_human_finished(r);
                if r.ok && r.files_failed > 0 {
                    print_failed_files(&remote, &args.remote, &r.transfer_id, r.files_failed).await;
                }
                if let Some(note) = other_passes_note(&state, &args.remote, &r.transfer_id) {
                    eprintln!("{note}");
                }
            }
            return Ok(finished_exit(r));
        }
        WatchSnapshot::NotFound => {
            if args.json {
                print_watch_json(&snap);
            } else {
                eprintln!(
                    "[not-found] transfer '{}' is not on {} (already completed \
                     and rotated out of the recent ring, or never existed)",
                    args.transfer_id,
                    remote.display()
                );
            }
            return Ok(ExitCode::from(2));
        }
        WatchSnapshot::Active(a) => {
            if args.json {
                print_watch_json(&snap);
            } else {
                emit_human_active(a, None);
            }
            // c-6 round 2: cache the active row's metadata so
            // when a terminal event arrives over the stream we
            // can synthesize a `WatchSnapshot::Finished`-shaped
            // JSON object — same schema (kind, peer, module,
            // path, start_unix_ms, duration_ms, ok,
            // error_message) that the snapshot-finished path
            // emits. Subscribers iterating JSON-Lines see one
            // stable terminal shape regardless of which path
            // produced it.
            ActiveSnapshot {
                kind: a.kind,
                peer: a.peer.clone(),
                module: a.module.clone(),
                path: a.path.clone(),
                start_unix_ms: a.start_unix_ms,
                bytes_completed: a.bytes_completed,
                files_completed: a.files_completed,
            }
        }
    };

    loop {
        // tonic's `Streaming::message()` returns
        // `Result<Option<T>, Status>`:
        //   Ok(Some(msg))  → forward frame
        //   Ok(None)        → stream ended cleanly
        //   Err(status)     → stream error (Aborted = Lagged)
        let next_message = match deadline {
            Some(d) => {
                let remaining = d.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if args.json {
                        print_watch_timeout_json(&args.transfer_id, args.timeout_secs);
                    } else {
                        eprintln!(
                            "[timeout] transfer '{}' still active after {}s",
                            args.transfer_id, args.timeout_secs
                        );
                    }
                    return Ok(ExitCode::from(3));
                }
                match tokio::time::timeout(remaining, stream.message()).await {
                    Ok(item) => item,
                    Err(_) => {
                        if args.json {
                            print_watch_timeout_json(&args.transfer_id, args.timeout_secs);
                        } else {
                            eprintln!(
                                "[timeout] transfer '{}' still active after {}s",
                                args.transfer_id, args.timeout_secs
                            );
                        }
                        return Ok(ExitCode::from(3));
                    }
                }
            }
            None => stream.message().await,
        };
        match next_message {
            Ok(Some(event)) => match event.payload {
                Some(daemon_event::Payload::TransferProgress(p)) => {
                    let Some(rate) = active_snapshot.progress(&p, unix_now_ms()) else {
                        continue;
                    };
                    if args.json {
                        print_watch_progress_json(&p, rate);
                    } else {
                        emit_human_progress(&args.transfer_id, &p, rate);
                    }
                }
                Some(daemon_event::Payload::TransferComplete(c)) => {
                    if args.json {
                        // Synthesize a Finished-shaped JSON
                        // object by merging the event's fields
                        // with the cached active snapshot —
                        // schema matches the GetState-finished
                        // path so JSON-Lines consumers see one
                        // stable terminal shape.
                        let merged = active_snapshot.to_finished_complete(&c);
                        print_watch_json(&WatchSnapshot::Finished(merged));
                    } else {
                        emit_human_complete(&c, &active_snapshot.to_finished_complete(&c));
                        if c.files_failed > 0 {
                            print_failed_files(
                                &remote,
                                &args.remote,
                                &c.transfer_id,
                                c.files_failed,
                            )
                            .await;
                        }
                        print_other_passes(&remote, &args.remote, &c.transfer_id).await;
                    }
                    return Ok(finished_exit(&active_snapshot.to_finished_complete(&c)));
                }
                Some(daemon_event::Payload::TransferError(e)) => {
                    if args.json {
                        let merged = active_snapshot.to_finished_error(&e);
                        print_watch_json(&WatchSnapshot::Finished(merged));
                    } else if e.cancelled {
                        // cancel-has-no-kind: a cancel seen as it happens is
                        // told as one seen after — by its kind.
                        emit_human_finished(&active_snapshot.to_finished_error(&e));
                    } else {
                        eprintln!("{}", watch_failed_line(&e.transfer_id, &e.message));
                        print_other_passes(&remote, &args.remote, &e.transfer_id).await;
                    }
                    return Ok(ExitCode::from(1));
                }
                Some(daemon_event::Payload::TransferStarted(_)) | None => {
                    // Started already covered by the initial
                    // GetState. None happens for a future
                    // wire variant we don't recognize — drop.
                }
            },
            Err(status) => {
                // Stream error (typically Lagged → Aborted).
                // Fall back to a final GetState so the operator
                // gets a terminal answer rather than a stream
                // failure.
                eprintln!(
                    "blit: subscribe stream failed ({}); reconciling via GetState...",
                    status.message()
                );
                return reconcile_via_get_state(&args, &remote).await;
            }
            Ok(None) => {
                // Daemon closed the stream — likely shutting
                // down. Same fallback.
                eprintln!(
                    "blit: daemon closed the subscribe stream; \
                     reconciling via GetState..."
                );
                return reconcile_via_get_state(&args, &remote).await;
            }
        }
    }
}

/// On Subscribe stream error / end, query GetState once more
/// to decide the terminal exit. Mirrors the initial-snapshot
/// branches so the operator always gets a coherent answer.
async fn reconcile_via_get_state(
    args: &JobsWatchArgs,
    remote: &RemoteEndpoint,
) -> Result<ExitCode> {
    let state = jobs::query(remote, 0).await?;
    let snap = jobs::watch_snapshot(&state, &args.transfer_id);
    if args.json {
        print_watch_json(&snap);
    }
    match snap {
        WatchSnapshot::Finished(r) => {
            if !args.json {
                emit_human_finished(&r);
                if r.ok && r.files_failed > 0 {
                    print_failed_files(remote, &args.remote, &r.transfer_id, r.files_failed).await;
                }
                if let Some(note) = other_passes_note(&state, &args.remote, &r.transfer_id) {
                    eprintln!("{note}");
                }
            }
            Ok(finished_exit(&r))
        }
        WatchSnapshot::Active(a) => {
            if !args.json {
                emit_human_active(&a, Some("still active after stream loss"));
            }
            // Stream is gone and the transfer is still active.
            // Without polling we can't follow it further; exit
            // 3 (timeout-equivalent: "we gave up watching").
            Ok(ExitCode::from(3))
        }
        WatchSnapshot::NotFound => {
            if !args.json {
                eprintln!(
                    "[not-found] transfer '{}' is no longer on {}",
                    args.transfer_id,
                    remote.display()
                );
            }
            Ok(ExitCode::from(2))
        }
    }
}

fn emit_human_active(a: &blit_core::generated::ActiveTransfer, note: Option<&str>) {
    let age_ms = age_ms_since(a.start_unix_ms);
    let progress = format!(
        "bytes={} files={}",
        format_progress_pair(a.bytes_completed, a.bytes_total),
        format_progress_pair(a.files_completed, a.files_total),
    );
    if let Some(note) = note {
        eprintln!(
            "[active] {} {} peer={} {} age={} ({})",
            jobs::kind_label(a.kind),
            module_path(&a.module, &a.path),
            a.peer,
            progress,
            format_ms(age_ms),
            note,
        );
    } else {
        eprintln!(
            "[active] {} {} peer={} {} age={}",
            jobs::kind_label(a.kind),
            module_path(&a.module, &a.path),
            a.peer,
            progress,
            format_ms(age_ms),
        );
    }
}

/// How a finished job ended, in words: a job whose files failed on their
/// own ran to its end but did not succeed (jl-1c) — nor did one whose source
/// held what it did not carry (TREE_FIDELITY D9), by the one rule every
/// record of a run is told by ([`finished_ok`]).
fn finished_status(r: &blit_core::generated::TransferRecord) -> String {
    if finished_ok(r) {
        return "ok".to_string();
    }
    // cancel-has-no-kind: by its kind, in its own word.
    let ended = if r.cancelled {
        Some("CANCELLED".to_string())
    } else if !r.ok {
        // jobs-daemon-words-raw: a daemon's words can hold a file's name.
        Some(format!("FAILED: {}", shown_text(&r.error_message)))
    } else if r.files_failed > 0 {
        // TREE_FIDELITY D9 (slice 5): said by what each entry is, from the
        // record's count by kind, where it has one.
        Some(format!(
            "FAILED: {} did not land",
            blit_core::entry_kind::entries_said(
                r.files_failed,
                r.failed_by_kind
                    .as_ref()
                    .map(|by_kind| (by_kind.directories, by_kind.links)),
            )
        ))
    } else {
        None
    };
    let not_carried = blit_core::not_carried::NotCarriedCounts::from_wire(&r.not_carried);
    let left = (!not_carried.is_empty()).then(|| format!("not carried: {}", not_carried.said()));
    match (ended, left) {
        (Some(ended), Some(left)) => format!("{ended}; {left}"),
        (Some(ended), None) => ended,
        // It ran to its end and no file failed: what its source did not
        // carry is why it did not succeed.
        (None, Some(left)) => format!("FAILED: {left}"),
        (None, None) => "FAILED".to_string(),
    }
}

/// Whether a finished job succeeded: it ran to its end (`ok`, which stays
/// true for a job whose files failed on their own), and by the one rule a
/// run's record is told by ([`Outcome::of_an_ended_run`]) nothing failed and
/// its source held nothing it did not carry.
fn finished_ok(r: &blit_core::generated::TransferRecord) -> bool {
    r.ok && !r.cancelled
        && Outcome::of_an_ended_run(
            r.files_failed,
            &blit_core::not_carried::NotCarriedCounts::from_wire(&r.not_carried),
        )
        .0 == Outcome::Ok
}

/// TREE_FIDELITY D9 (slice 4): what a daemon's record says was not carried,
/// in `--json`: the total and each kind's count.
fn not_carried_json(r: &blit_core::generated::TransferRecord) -> serde_json::Value {
    let counts = blit_core::not_carried::NotCarriedCounts::from_wire(&r.not_carried);
    let by_kind: serde_json::Map<String, serde_json::Value> = counts
        .by_kind()
        .map(|(kind, count)| (kind.word().to_string(), serde_json::json!(count)))
        .collect();
    serde_json::json!({ "total": counts.total(), "by_kind": by_kind })
}

/// `jobs watch`'s exit for a finished job: 0 only when it ran to its end
/// with no file failed and nothing left not carried ([`finished_ok`]); 1
/// otherwise (jl-1c — before, a job whose files failed one by one exited 0,
/// defect (c) of 2026-10-07).
fn finished_exit(r: &blit_core::generated::TransferRecord) -> ExitCode {
    if finished_ok(r) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Name the files a finished job failed, from the job's log on the daemon
/// (jl-1c). The daemon closes the log a moment after the job's record, so
/// this waits briefly for the log to finish; at most [`FAILED_SHOWN`] are
/// listed, with a pointer to `blit jobs log` for the rest.
async fn print_failed_files(
    remote: &RemoteEndpoint,
    remote_arg: &str,
    transfer_id: &str,
    files_failed: u64,
) {
    eprintln!("blit: {files_failed} file(s) failed in transfer {transfer_id}:");
    // Review cr-jl1c-1: the daemon waits for the job's log to finish and
    // sends it once; nothing here re-reads it.
    let named = Arc::new(Mutex::new(FailedNames::default()));
    let sink = Arc::clone(&named);
    let asked = transfer_id.to_string();
    let read = jobs::read_job_logs(remote, transfer_id, None, true, move |header, lines| {
        // jobs-watch-other-pass: this transfer's own log, never another
        // pass's of its run.
        let (start, mut lines) = opened_with_start(lines)?;
        if !is_asked_for(start.as_ref(), &asked) {
            std::io::copy(&mut lines, &mut std::io::sink())?;
            return Ok(());
        }
        let mut named = sink.lock().unwrap_or_else(|e| e.into_inner());
        named.unfinished |= !header.finished;
        for line in LogLines::new(lines) {
            if let LogLine::Event(job_log::Event {
                body:
                    job_log::EventBody::FileFailed {
                        path, reason, raw, ..
                    },
                ..
            }) = line?
            {
                named.add(path, raw, reason);
            }
        }
        Ok(())
    })
    .await;
    let named = std::mem::take(&mut *named.lock().unwrap_or_else(|e| e.into_inner()));
    for (path, reason) in &named.shown {
        eprintln!("  {path}: {}", shown_text(reason));
    }
    if let Err(error) = read {
        eprintln!("  (could not read the job's log: {error:#})");
        return;
    }
    let distinct = named.distinct.len() as u64;
    if distinct > named.shown.len() as u64 {
        eprintln!(
            "  ... and {} more; `blit jobs log {remote_arg} {transfer_id}` lists them all",
            distinct - named.shown.len() as u64
        );
    }
    if distinct != files_failed {
        let why = if named.unfinished {
            "; the log was still being written"
        } else {
            ""
        };
        eprintln!("  (the job's log names {distinct} of the {files_failed} failed file(s){why})");
    }
}

/// The failed files `jobs watch` names, de-duplicated by the file's identity
/// — its text and, for a name that is not valid UTF-8, its exact bytes —
/// never by how it reads (review cr-jlfix1-2).
#[derive(Default)]
struct FailedNames {
    shown: Vec<(String, String)>,
    distinct: std::collections::HashSet<(String, Option<String>)>,
    unfinished: bool,
}

impl FailedNames {
    fn add(&mut self, path: String, raw: Option<String>, reason: String) {
        let name = job_log::shown_name(&path, raw.as_deref());
        if self.distinct.insert((path, raw)) && self.shown.len() < FAILED_SHOWN {
            self.shown.push((name, reason));
        }
    }
}

/// How many failed files `jobs watch` names before pointing at `jobs log`.
const FAILED_SHOWN: usize = 20;

fn emit_human_finished(r: &blit_core::generated::TransferRecord) {
    let status = finished_status(r);
    eprintln!(
        "[done] {} {} bytes={} files={} carrier={} duration={} {}",
        jobs::kind_label(r.kind),
        shown_text(&module_path(&r.module, &r.path)),
        r.bytes,
        r.files,
        if !r.ok {
            "-"
        } else if r.tcp_fallback_used {
            "gRPC"
        } else {
            "TCP"
        },
        format_ms(r.duration_ms),
        status,
    );
}

fn emit_human_progress(transfer_id: &str, p: &blit_core::generated::TransferProgress, rate: u64) {
    eprintln!("{}", human_progress_line(transfer_id, p, rate));
}

/// A progress line; `rate` is the transfer's, over its run.
fn human_progress_line(
    transfer_id: &str,
    p: &blit_core::generated::TransferProgress,
    rate: u64,
) -> String {
    let bps = rate;
    format!(
        "[progress] {} bytes={} files={} throughput={}",
        shown_text(transfer_id),
        format_progress_pair(p.bytes_completed, p.bytes_total),
        format_progress_pair(p.files_completed, p.files_total),
        blit_core::display::format_bps(bps),
    )
}

fn format_progress_pair(completed: u64, total: u64) -> String {
    if total == 0 {
        format!("{completed}/?")
    } else {
        format!("{completed}/{total}")
    }
}

/// A job seen to complete: `finished` is the record it makes, whose status
/// is told by the one rule ([`finished_status`]).
fn emit_human_complete(
    c: &blit_core::generated::TransferComplete,
    finished: &blit_core::generated::TransferRecord,
) {
    let status = finished_status(finished);
    eprintln!(
        "[done] transfer {} bytes={} files={} carrier={} duration={} {status}",
        c.transfer_id,
        c.bytes,
        c.files,
        if c.tcp_fallback_used { "gRPC" } else { "TCP" },
        format_ms(c.duration_ms),
    );
}

fn print_watch_progress_json(p: &blit_core::generated::TransferProgress, rate: u64) {
    let body = watch_progress_json(p, rate);
    if let Ok(line) = serde_json::to_string(&body) {
        outln!("{}", line);
    }
}

fn watch_progress_json(p: &blit_core::generated::TransferProgress, rate: u64) -> serde_json::Value {
    serde_json::json!({
        "state": "progress",
        "transfer_id": p.transfer_id,
        "bytes_completed": p.bytes_completed,
        "bytes_total": p.bytes_total,
        "files_completed": p.files_completed,
        "files_total": p.files_total,
        "throughput_bps": p.throughput_bps,
        // jobs-watch-counts-from-watch-start: the transfer's rate over its
        // run, as the text line gives it.
        "average_bps": rate,
    })
}

/// Milliseconds since the Unix epoch, now.
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

// c-6 round 2: the standalone `print_watch_complete_json` /
// `print_watch_error_json` emitters were replaced by merging
// the event into a `WatchSnapshot::Finished` via
// `ActiveSnapshot::into_finished_*`, then routing through the
// existing `print_watch_json`. That keeps the terminal JSON
// schema identical regardless of which path produced it.

fn print_watch_json(snap: &WatchSnapshot) {
    let body = watch_json(snap);
    // JSON-Lines: one object per poll, no trailing newline
    // from to_string (outln! adds it).
    if let Ok(line) = serde_json::to_string(&body) {
        outln!("{}", line);
    }
}

fn watch_json(snap: &WatchSnapshot) -> serde_json::Value {
    use serde_json::json;
    match snap {
        WatchSnapshot::Active(a) => json!({
            "state": "active",
            "transfer_id": a.transfer_id,
            "kind": jobs::kind_label(a.kind),
            "peer": a.peer,
            "module": a.module,
            "path": a.path,
            "start_unix_ms": a.start_unix_ms,
            "bytes_completed": a.bytes_completed,
            "bytes_total": a.bytes_total,
            "files_completed": a.files_completed,
            "files_total": a.files_total,
        }),
        WatchSnapshot::Finished(r) => json!({
            "state": "finished",
            "transfer_id": r.transfer_id,
            "kind": jobs::kind_label(r.kind),
            "peer": r.peer,
            "module": r.module,
            "path": r.path,
            "start_unix_ms": r.start_unix_ms,
            "duration_ms": r.duration_ms,
            "bytes": r.bytes,
            "files": r.files,
            "tcp_fallback_used": r.tcp_fallback_used,
            "ok": r.ok,
            "error_message": r.error_message,
            "files_failed": r.files_failed,
            // cancel-has-no-kind: said as a fact.
            "cancelled": r.cancelled,
            "files_deleted": r.entries_deleted,
            // TREE_FIDELITY D9 (slice 3): beside the files.
            "directories_made": r.directories_made,
            // TREE_FIDELITY D9 (slice 5): and the links made.
            "links_made": r.links_made,
            // TREE_FIDELITY D9 (slice 4): and what was not carried.
            "not_carried": not_carried_json(r),
        }),
        WatchSnapshot::NotFound => json!({
            "state": "not_found",
        }),
    }
}

/// Emit the terminal `state: "timeout"` line when --timeout-secs
/// fires while the transfer is still in active[]. JSON consumers
/// rely on the stream having a terminal state line — exit code 3
/// is for shells; the JSON object is for the same stream that's
/// been seeing `state: "active"` rows.
fn print_watch_timeout_json(transfer_id: &str, timeout_secs: u64) {
    use serde_json::json;
    let body = json!({
        "state": "timeout",
        "transfer_id": transfer_id,
        "timeout_secs": timeout_secs,
    });
    if let Ok(line) = serde_json::to_string(&body) {
        outln!("{}", line);
    }
}

fn print_cancel_json(outcome: &CancelJobOutcome) {
    use serde_json::json;
    let body = match outcome {
        CancelJobOutcome::Cancelled { transfer_id } => json!({
            "outcome": "cancelled",
            "transfer_id": transfer_id,
        }),
        CancelJobOutcome::NotFound { transfer_id } => json!({
            "outcome": "not_found",
            "transfer_id": transfer_id,
        }),
        CancelJobOutcome::Unsupported {
            transfer_id,
            message,
        } => json!({
            "outcome": "unsupported",
            "transfer_id": transfer_id,
            "message": message,
        }),
        CancelJobOutcome::Refused { transfer_id } => json!({
            "outcome": "refused",
            "transfer_id": transfer_id,
            "message": CANCEL_REFUSED,
        }),
    };
    outln!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
}

fn print_cancel_human(remote: &RemoteEndpoint, outcome: &CancelJobOutcome) {
    let line = cancel_line(&remote.display(), outcome);
    match outcome {
        CancelJobOutcome::Cancelled { .. } => outln!("{line}"),
        _ => eprintln!("{line}"),
    }
}

/// names-raw-on-terminal, jobs-daemon-words-raw: what `jobs cancel` says of
/// each outcome — the host, the ID and a daemon's words shown as every text
/// for people is. Three of the four printed them as they were.
fn cancel_line(host: &str, outcome: &CancelJobOutcome) -> String {
    let host = shown_text(host);
    match outcome {
        CancelJobOutcome::Cancelled { transfer_id } => {
            format!("Cancelled transfer {} on {host}", shown_text(transfer_id))
        }
        CancelJobOutcome::NotFound { transfer_id } => format!(
            "No active transfer with id '{}' on {host}",
            shown_text(transfer_id)
        ),
        CancelJobOutcome::Unsupported {
            transfer_id,
            message,
        } => format!(
            "blit: cannot cancel transfer '{}': {}",
            shown_text(transfer_id),
            shown_text(message)
        ),
        CancelJobOutcome::Refused { transfer_id } => format!(
            "blit: {host} did not cancel transfer '{}': {CANCEL_REFUSED}",
            shown_text(transfer_id)
        ),
    }
}

/// jobs-daemon-words-raw: a transfer's failure as a watch says it when it
/// sees it happen — the daemon's ID and its words, which can hold a file's
/// name, shown as every text for people is.
fn watch_failed_line(transfer_id: &str, message: &str) -> String {
    format!(
        "blit: transfer '{}' failed: {}",
        shown_text(transfer_id),
        shown_text(message)
    )
}

/// cancel-refusal-wrong-exit: why a daemon refuses a cancel, in words.
const CANCEL_REFUSED: &str = "a transfer is cancelled only from the address that started it, or \
                              from a loopback address (127.0.0.1, ::1) of the daemon's machine";

fn print_json(state: &DaemonState) -> Result<()> {
    use serde_json::json;
    let active: Vec<_> = state
        .active
        .iter()
        .map(|a| {
            json!({
                "transfer_id": a.transfer_id,
                "kind": jobs::kind_label(a.kind),
                "peer": a.peer,
                "module": a.module,
                "path": a.path,
                "start_unix_ms": a.start_unix_ms,
                "bytes_completed": a.bytes_completed,
                "bytes_total": a.bytes_total,
                "files_completed": a.files_completed,
                "files_total": a.files_total,
            })
        })
        .collect();
    // jobs-list-json-order: newest first, as the text and the runs kept
    // here are — the wire is oldest first.
    let recent: Vec<_> = state
        .recent
        .iter()
        .rev()
        .map(|r| {
            json!({
                "transfer_id": r.transfer_id,
                "kind": jobs::kind_label(r.kind),
                "peer": r.peer,
                "module": r.module,
                "path": r.path,
                "start_unix_ms": r.start_unix_ms,
                "duration_ms": r.duration_ms,
                "bytes": r.bytes,
                "files": r.files,
                "tcp_fallback_used": r.tcp_fallback_used,
                "ok": r.ok,
                "error_message": r.error_message,
                "files_failed": r.files_failed,
                "run_id": r.run_id,
                // cancel-has-no-kind: said as a fact.
                "cancelled": r.cancelled,
                "files_deleted": r.entries_deleted,
                // TREE_FIDELITY D9 (slice 3): beside the files.
                "directories_made": r.directories_made,
                // TREE_FIDELITY D9 (slice 5): and the links made.
                "links_made": r.links_made,
                // TREE_FIDELITY D9 (slice 4): and what was not carried.
                "not_carried": not_carried_json(r),
            })
        })
        .collect();
    let counters = state.counters.as_ref().map(|c| {
        json!({
            "push_operations_total": c.push_operations_total,
            "pull_operations_total": c.pull_operations_total,
            "purge_operations_total": c.purge_operations_total,
            "active_transfers": c.active_transfers,
            "transfer_errors_total": c.transfer_errors_total,
        })
    });
    let modules: Vec<_> = state
        .modules
        .iter()
        .map(|m| {
            json!({
                "name": m.name,
                "path": m.path,
                "read_only": m.read_only,
            })
        })
        .collect();
    let body = json!({
        "version": state.version,
        "uptime_seconds": state.uptime_seconds,
        "delegation_enabled": state.delegation_enabled,
        "modules": modules,
        "active": active,
        "recent": recent,
        "counters": counters,
    });
    outln!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

/// `blit jobs list HOST`. jobs-list-raw-paths: every text the daemon
/// gives — a path, a peer, a reason, a name — shown on one line
/// (`shown_text`), so none can make a line that reads as another job.
fn print_human(remote: &RemoteEndpoint, state: &DaemonState) {
    let shown = shown_text;
    outln!(
        "Daemon: blit {} on {} — uptime {}",
        shown(&state.version),
        remote.display(),
        format_uptime(state.uptime_seconds),
    );
    outln!(
        "Delegation: {}",
        if state.delegation_enabled {
            "enabled"
        } else {
            "disabled"
        }
    );
    if state.modules.is_empty() {
        outln!("Modules: (none)");
    } else {
        let names: Vec<String> = state.modules.iter().map(|m| shown(&m.name)).collect();
        outln!("Modules: {}", names.join(", "));
    }

    outln!();
    if state.active.is_empty() {
        outln!("Active: (none)");
    } else {
        outln!("Active ({}):", state.active.len());
        for a in &state.active {
            // `<id> <kind> <module>/<path> peer=<peer> bytes=N/M files=N/M age=<ms>`
            let age_ms = age_ms_since(a.start_unix_ms);
            outln!(
                "  {}  {}  {}  peer={}  bytes={}  files={}  age={}",
                shown(&a.transfer_id),
                jobs::kind_label(a.kind),
                shown(&module_path(&a.module, &a.path)),
                shown(&a.peer),
                format_progress_pair(a.bytes_completed, a.bytes_total),
                format_progress_pair(a.files_completed, a.files_total),
                format_ms(age_ms),
            );
        }
    }

    outln!();
    if state.recent.is_empty() {
        outln!("Recent: (none)");
    } else {
        // Display newest-first for human eyes — the wire is
        // oldest-first, so iterate in reverse.
        outln!("Recent ({}):", state.recent.len());
        for r in state.recent.iter().rev() {
            let status = finished_status(r);
            outln!(
                "  {}  {}  {}  peer={}  duration={}  {}",
                shown(&r.transfer_id),
                jobs::kind_label(r.kind),
                shown(&module_path(&r.module, &r.path)),
                shown(&r.peer),
                format_ms(r.duration_ms),
                shown(&status),
            );
        }
    }

    if let Some(c) = &state.counters {
        outln!();
        outln!(
            "Counters: push={} pull={} purge={} active={} errors={}",
            c.push_operations_total,
            c.pull_operations_total,
            c.purge_operations_total,
            c.active_transfers,
            c.transfer_errors_total,
        );
    }
}

fn module_path(module: &str, path: &str) -> String {
    match (module.is_empty(), path.is_empty()) {
        (true, true) => "/".to_string(),
        (true, false) => path.to_string(),
        (false, true) => module.to_string(),
        (false, false) => format!("{module}/{path}"),
    }
}

fn format_uptime(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn format_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn age_ms_since(start_unix_ms: u64) -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now_ms.saturating_sub(start_unix_ms)
}

#[cfg(test)]
mod retry_name_tests {
    use super::*;

    /// TRANSFER_RULINGS T2 (a later retry): a retry of a copy sends each
    /// failed file with what its run found at its place — the record's word
    /// first, else the log's, else nothing known — and does not send a file
    /// whose place held another name's: that one is carried as the clash.
    #[test]
    fn a_retry_sends_no_clash_and_each_other_file_with_its_place() {
        use blit_core::claims::{EntryName, Place};
        use job_log::PlaceAtEnd;
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            blit_core::job_record::SpecOptions::default(),
            None,
        );
        let mut record = RunRecord::starting("0123456789abcdef0123456789abcdef", &spec);
        let failure = |path: &str, raw: Option<&str>, place: Option<PlaceAtEnd>| {
            blit_core::job_record::Failure {
                path: path.into(),
                reason: "denied".into(),
                raw: raw.map(str::to_string),
                place,
                directory: false,
            }
        };
        record.failures = vec![
            failure(
                "y.txt",
                None,
                Some(PlaceAtEnd::OtherName {
                    path: "x.txt".into(),
                    raw: None,
                }),
            ),
            failure("e.txt", None, Some(PlaceAtEnd::Empty)),
            failure("old.txt", None, None),
            failure("caf\u{fffd}", Some("caf\\xe9"), Some(PlaceAtEnd::Empty)),
        ];
        let mut logged = LoggedLeftovers::default();
        logged.places.insert(
            ("logged.txt".into(), None),
            PlaceAtEnd::Own {
                device: Some(1),
                file: Some(2),
            },
        );
        let failed: HashSet<(String, Option<String>)> = [
            ("y.txt".to_string(), None),
            ("e.txt".to_string(), None),
            ("old.txt".to_string(), None),
            ("logged.txt".to_string(), None),
            ("caf\u{fffd}".to_string(), Some("caf\\xe9".to_string())),
        ]
        .into();
        let (sent, places, clashes) = split_by_place(&record, &logged, &failed);
        assert_eq!(
            clashes,
            vec![blit_core::claims::SameFile {
                name: EntryName::of("y.txt", None),
                other: EntryName::of("x.txt", None),
            }],
            "the clash, not sent"
        );
        assert!(!sent.contains(&("y.txt".to_string(), None)));
        assert_eq!(sent.len(), 4);
        assert_eq!(places.get(&EntryName::of("y.txt", None)), None);
        assert_eq!(
            places.get(&EntryName::of("e.txt", None)),
            Some(Some(&Place::Empty))
        );
        assert_eq!(
            places.get(&EntryName::of("old.txt", None)),
            Some(None),
            "a record that says nothing of the place: nothing known"
        );
        assert_eq!(
            places.get(&EntryName::of("logged.txt", None)),
            Some(Some(&Place::Own(Some((1, 2))))),
            "the log's word where the record has none"
        );
        assert_eq!(
            places.get(&EntryName::of("caf\u{fffd}", Some(b"caf\xe9"))),
            Some(Some(&Place::Empty)),
            "by its bytes"
        );
    }

    /// EXCLUDE_CASE_MATCHING: a job run again from its spec gets the case
    /// mode the spec holds — `jobs run` and `jobs retry` read every pattern
    /// as the first run did.
    #[test]
    fn a_log_another_pass_wrote_is_not_the_one_asked_for() {
        // jobs-watch-other-pass: a daemon before this sent every log of a
        // job's run for the job's ID; each is told by its own run-start.
        let log = |run_id: &str, attempt: u32, job_id: Option<&str>| -> Vec<u8> {
            let start = job_log::Event {
                ts_ms: 1,
                seq: 0,
                body: job_log::EventBody::RunStart(Box::new(job_log::RunStart {
                    format: "blit-job-log".into(),
                    version: 1,
                    run_id: run_id.into(),
                    participant: "p".into(),
                    role: Role::Destination,
                    attempt,
                    host: String::new(),
                    build: String::new(),
                    run: job_log::RunInfo {
                        job_id: job_id.map(str::to_string),
                        ..Default::default()
                    },
                    rebuilt_from_name: Some(false),
                })),
            };
            let mut bytes = serde_json::to_vec(&start).unwrap();
            bytes.extend_from_slice(b"\n{\"ts_ms\":2,\"seq\":1,\"kind\":\"file-failed\",\"path\":\"a\",\"reason\":\"r\"}\n");
            bytes
        };
        let asked = |bytes: Vec<u8>, id: &str| {
            let (start, mut rest) =
                opened_with_start(Box::new(std::io::Cursor::new(bytes.clone()))).unwrap();
            let mut read = Vec::new();
            std::io::Read::read_to_end(&mut rest, &mut read).unwrap();
            assert_eq!(read, bytes, "every line is still to be read");
            is_asked_for(start.as_ref(), id)
        };
        assert!(asked(log("r1", 2, Some("t1-1")), "t1-1"), "the pass's own");
        assert!(!asked(log("r1", 1, Some("t1-0")), "t1-1"), "another pass's");
        assert!(asked(log("r1", 1, Some("t1-0")), "r1"), "asked by its run");
        assert!(
            asked(b"not a log line\n".to_vec(), "t1-1"),
            "cannot be told"
        );
    }

    #[test]
    fn a_spec_run_again_keeps_its_case_mode() {
        let dir = tempfile::tempdir().unwrap();
        for (match_case, ignore_case) in [(false, false), (true, false), (false, true)] {
            let spec = JobSpec::new(
                "m1",
                "mirror",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                blit_core::job_record::SpecOptions {
                    exclude: vec!["*cache".to_string()],
                    match_case,
                    ignore_case,
                    ..Default::default()
                },
                None,
            );
            let args = spec_args(dir.path(), &spec).unwrap();
            assert_eq!(
                (args.match_case, args.ignore_case),
                (match_case, ignore_case)
            );
            assert_eq!(args.exclude, ["*cache"]);
        }
    }

    /// cr-ecm1-4: every pair of options the command line refuses together
    /// is refused in a job's spec too, in the same words, and before the
    /// run's `--files-from` list is written. The pairs are READ from the
    /// command line's own declaration, so a pair added there and not to
    /// `SpecOptions::conflict` turns this red.
    #[test]
    fn a_spec_holding_two_options_the_command_line_refuses_together_is_refused() {
        use clap::Args as _;
        let command = crate::cli::TransferArgs::augment_args(clap::Command::new("transfer"));
        let mut pairs = std::collections::BTreeSet::new();
        for arg in command.get_arguments() {
            for other in command.get_arg_conflicts_with(arg) {
                let (one, other) = (arg.get_id().to_string(), other.get_id().to_string());
                pairs.insert(if one < other {
                    (one, other)
                } else {
                    (other, one)
                });
            }
        }
        for (one, other) in [("ignore_case", "match_case"), ("checksum", "size_only")] {
            assert!(
                pairs.contains(&(one.to_string(), other.to_string())),
                "the command line declares {one} against {other}: {pairs:?}"
            );
        }

        let spec_with = |set: &[&str]| {
            let fields: serde_json::Map<String, serde_json::Value> = set
                .iter()
                .map(|name| (name.to_string(), serde_json::Value::Bool(true)))
                .collect();
            let mut options: blit_core::job_record::SpecOptions =
                serde_json::from_value(serde_json::Value::Object(fields)).unwrap_or_else(|error| {
                    panic!("{set:?} are options a job's spec holds: {error}")
                });
            options.exclude = vec!["*cache".to_string()];
            JobSpec::new(
                "m1",
                "mirror",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                options,
                // LIST_JOBS rule 14: a spec of this blit keeps no list's
                // lines (one that does is refused as an earlier blit's).
                None,
            )
        };
        let typed = |id: &str| format!("--{}", id.replace('_', "-"));
        for (one, other) in &pairs {
            let dir = tempfile::tempdir().unwrap();
            let error = match spec_args(dir.path(), &spec_with(&[one, other])) {
                Ok(_) => panic!("a spec holding {one} and {other} is refused"),
                Err(error) => error.to_string(),
            };
            assert!(
                error.contains(&typed(one)) && error.contains(&typed(other)),
                "{error}"
            );
            assert!(
                !dir.path().join("jobs").exists(),
                "refused before the list is written"
            );
            for alone in [one, other] {
                assert!(
                    spec_args(dir.path(), &spec_with(&[alone])).is_ok(),
                    "{alone} alone runs"
                );
            }
        }
    }

    /// Reviews cr-jl4fix3-1, cr-jl4fix4-1: a record from before the raw list
    /// filed a raw-named leftover under its text; such a failure is
    /// ambiguous — settled by this machine's log, either way when the log
    /// is whole, refused when the log is absent or incomplete — while a
    /// record whose lists are exact classifies it by its bytes.
    #[test]
    fn an_old_records_raw_named_leftover_is_ambiguous() {
        let text = "dup\u{FFFD}".to_string();
        let raw = Some("dup\\xff".to_string());
        let mut record = RunRecord::starting(
            "0123456789abcdef0123456789abcdef",
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        record.left_in_place = vec![text.clone()];
        let failed: HashSet<(String, Option<String>)> =
            [(text.clone(), raw.clone()), ("other.txt".to_string(), None)].into();
        let none = LoggedLeftovers::default();
        // Old record, no log: refused.
        let error = own_leftovers(&record, &failed, &none)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot say whether"), "{error}");
        // Old record, the log names the identity: the run's own.
        let names_it = LoggedLeftovers {
            read: true,
            complete: false,
            left: [(text.clone(), raw.clone())].into(),
            left_unknown: HashSet::new(),
            settled: HashSet::new(),
            places: HashMap::new(),
            directories: HashSet::new(),
        };
        assert_eq!(
            own_leftovers(&record, &failed, &names_it).unwrap(),
            [(text.clone(), raw.clone())].into()
        );
        // A complete log that does not name it settles it the other way —
        // not the run's own, no refusal; an incomplete one cannot.
        let complete_without = LoggedLeftovers {
            read: true,
            complete: true,
            left: HashSet::new(),
            left_unknown: HashSet::new(),
            settled: HashSet::new(),
            places: HashMap::new(),
            directories: HashSet::new(),
        };
        assert!(own_leftovers(&record, &failed, &complete_without)
            .unwrap()
            .is_empty());
        let incomplete_without = LoggedLeftovers {
            read: true,
            complete: false,
            left: HashSet::new(),
            left_unknown: HashSet::new(),
            settled: HashSet::new(),
            places: HashMap::new(),
            directories: HashSet::new(),
        };
        assert!(own_leftovers(&record, &failed, &incomplete_without).is_err());
        // cr-ecm34-6: a complete log whose events do not say — written
        // before the field — cannot settle it either: refused, never read
        // as "nothing left".
        let complete_unsaid = LoggedLeftovers {
            read: true,
            complete: true,
            left: HashSet::new(),
            left_unknown: [(text.clone(), raw.clone())].into(),
            settled: HashSet::new(),
            places: HashMap::new(),
            directories: HashSet::new(),
        };
        assert!(own_leftovers(&record, &failed, &complete_unsaid).is_err());
        // cr-ecm35-5: an unknown is its own file's: one for another file
        // leaves this one settled by the complete log — not the run's own.
        let unsaid_elsewhere = LoggedLeftovers {
            read: true,
            complete: true,
            left: HashSet::new(),
            left_unknown: [("other.txt".to_string(), None)].into(),
            settled: HashSet::new(),
            places: HashMap::new(),
            directories: HashSet::new(),
        };
        assert!(own_leftovers(&record, &failed, &unsaid_elsewhere)
            .unwrap()
            .is_empty());
        // Old record, a raw-named failure whose text is not in the list:
        // not the run's own, no ambiguity.
        let other: HashSet<(String, Option<String>)> =
            [("elsewhere".to_string(), Some("else\\xff".to_string()))].into();
        assert!(own_leftovers(&record, &other, &none).unwrap().is_empty());
        // An exact record keeps identities apart: the text entry is a UTF-8
        // sibling's, and the raw-named failure is not the run's own.
        record.left_in_place_exact = true;
        assert!(own_leftovers(&record, &failed, &none).unwrap().is_empty());
    }

    /// Review cr-jl4fix4-1: an old record with a whole failure list still
    /// has this machine's log read for an ambiguous raw-named failure, and
    /// a finished log that names the identity makes the file the run's own.
    /// cr-ecm36-6: a whole log whose file's disposition is unknown, then failed
    /// again saying it left nothing — an attempt that never reached the
    /// destination — does not settle it: an older record's ambiguous leftover
    /// is still refused. Settled by that later word, a retry kept the
    /// earlier partial as a file.
    #[test]
    fn an_unknown_is_not_settled_by_a_failure_saying_nothing_left() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let run_id = "8d8d8d8d8d8d8d8d8d8d8d8d8d8d8d8d";
        let text = "dup\u{FFFD}".to_string();
        let raw = Some("dup\\xff".to_string());
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let writer = place
            .start(run_id, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: "write failed".into(),
            raw: raw.clone(),
            left_in_place: None,
            directory: false,
        });
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: "source: cannot open".into(),
            raw: raw.clone(),
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let mut record = RunRecord::starting(
            run_id,
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        record.files_failed = 1;
        record.failures = vec![blit_core::job_record::Failure {
            path: text.clone(),
            reason: "write failed".into(),
            raw: raw.clone(),
            place: None,
            directory: false,
        }];
        record.left_in_place = vec![text.clone()];
        record.left_in_place_exact = false;
        let (failed, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(
            logged.read && logged.complete,
            "the log was read, and is whole"
        );
        assert!(
            own_leftovers(&record, &failed, &logged).is_err(),
            "the earlier unknown stands"
        );
    }

    /// cr-ecm35-6: a record from before cr-ecm34-7 whose sole entry is
    /// named as the old synthetic count was is not retried as a file of
    /// that name without the run's whole log — it was retried, an unrelated
    /// file copied and the run's own failure left out; and a whole log that
    /// names such a file as failed settles it as one.
    #[test]
    fn an_old_records_count_entry_is_a_file_only_by_its_log() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            Default::default(),
            None,
        );
        let old = |run_id: &str| {
            let mut record = RunRecord::starting(run_id, &spec);
            record.failures_are_files = false;
            record.files_failed = 1;
            record.failures = vec![blit_core::job_record::Failure {
                path: "(not retried)".into(),
                reason: "1 file(s) were not retried".into(),
                raw: None,
                place: None,
                directory: false,
            }];
            record
        };
        let error =
            match failed_identities(dir.path(), &old("7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a"), false) {
                Ok((failed, _)) => panic!("retried as {failed:?}"),
                Err(error) => error.to_string(),
            };
        assert!(error.contains("earlier blit"), "{error}");

        let run_id = "7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b";
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let writer = place
            .start(run_id, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: "(not retried)".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let (failed, _) =
            failed_identities(dir.path(), &old(run_id), false).expect("settled by its log");
        assert_eq!(failed, [("(not retried)".to_string(), None)].into());

        // A whole log that names the run's real failure, and no file by the
        // entry's name: the entry was the count, and the file is retried.
        let counted = "7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c";
        let writer = place
            .start(counted, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: "real.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let (failed, _) =
            failed_identities(dir.path(), &old(counted), false).expect("settled by its log");
        assert_eq!(failed, [("real.txt".to_string(), None)].into());
    }

    /// cr-ecm39-3: a record from before cr-ecm38-3, its leftover account
    /// called whole, has its dispositions settled for an --ignore-existing
    /// retry only by the run's whole log: one that says a failure's is not
    /// known declines it, as does no log; one that knows them all lets it
    /// run. A record written so needs no log.
    #[test]
    fn an_older_records_dispositions_are_settled_from_a_whole_log() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            Default::default(),
            None,
        );
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let older = |run_id: &str| {
            let mut record = RunRecord::starting(run_id, &spec);
            record.files_failed = 1;
            record.failures = vec![blit_core::job_record::Failure {
                path: "p.bin".into(),
                reason: "source: read error".into(),
                raw: None,
                place: None,
                directory: false,
            }];
            record.left_in_place_exact = true;
            record.dispositions_exact = false;
            record
        };
        let logged = |run_id: &str, left: Option<bool>| {
            let writer = place
                .start(run_id, 1, Role::Initiator, RunInfo::default())
                .expect("a log");
            writer.record(EventBody::FileFailed {
                path: "p.bin".into(),
                reason: "source: read error".into(),
                raw: None,
                left_in_place: left,
                directory: false,
            });
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                all_events_logged: true,
                ..Default::default()
            }));
            assert!(writer.finish(Outcome::Failed, None).complete);
        };
        let settle = |record: &RunRecord| {
            let (failed, logged) = failed_identities(dir.path(), record, true).unwrap();
            dispositions_known(record, &failed, &logged)
        };
        let unknown = "9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a";
        logged(unknown, None);
        assert!(settle(&older(unknown)).is_err(), "not known: declined");
        let known = "9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b";
        logged(known, Some(false));
        assert!(settle(&older(known)).is_ok(), "known: retried");
        let unlogged = "9c9c9c9c9c9c9c9c9c9c9c9c9c9c9c9c";
        assert!(settle(&older(unlogged)).is_err(), "no log: declined");
        // cr-ecm40-2: a whole log that never mentions the failed file says
        // nothing of what it left — declined. Taken as known, the retry said
        // "Up to date" over the partial.
        let silent = "9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d";
        let writer = place
            .start(silent, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileCopied {
            path: "other.bin".into(),
            bytes: None,
            raw: None,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        assert!(settle(&older(silent)).is_err(), "never mentioned: declined");
        let mut written_so = older(unlogged);
        written_so.dispositions_exact = true;
        assert!(
            settle(&written_so).is_ok(),
            "a record written so needs no log"
        );
    }

    /// cr-ecm41-5: what settles a failure's disposition is kept for the
    /// files a failure is pending on, not for every file the run copied or
    /// removed: a log of one failure among many copies keeps one. Keeping
    /// every copied name, the reading grew with the run.
    #[test]
    fn disposition_evidence_is_kept_for_the_failed_files_only() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            Default::default(),
            None,
        );
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let run_id = "8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e";
        let writer = place
            .start(run_id, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        for n in 0..500 {
            writer.record(EventBody::FileCopied {
                path: format!("copied-{n}.bin"),
                bytes: None,
                raw: None,
            });
        }
        writer.record(EventBody::FileFailed {
            path: "b.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: None,
            directory: false,
        });
        writer.record(EventBody::FileCopied {
            path: "b.txt".into(),
            bytes: None,
            raw: None,
        });
        writer.record(EventBody::FileDeleted {
            path: "gone.bin".into(),
            raw: None,
        });
        writer.record(EventBody::FileFailed {
            path: "c.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let mut record = RunRecord::starting(run_id, &spec);
        record.files_failed = 1;
        let (_, logged) = failed_identities(dir.path(), &record, true).expect("read");
        assert!(logged.read);
        assert_eq!(
            logged.settled,
            [("b.txt".to_string(), None), ("c.txt".to_string(), None)].into(),
            "the failed files' evidence, and nothing else"
        );
    }

    /// cr-ecm39-2: a record whose list was cut is completed from its log
    /// only when that log is whole: one that lost events, naming a stale
    /// failure, matched the count with the wrong files. A whole log
    /// completes it.
    #[test]
    fn a_cut_list_is_completed_only_from_a_whole_log() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            Default::default(),
            None,
        );
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let cut = |run_id: &str| {
            let mut record = RunRecord::starting(run_id, &spec);
            record.files_failed = 2;
            record.failures_truncated = true;
            record.failures = vec![blit_core::job_record::Failure {
                path: "a.txt".into(),
                reason: "denied".into(),
                raw: None,
                place: None,
                directory: false,
            }];
            record
        };
        let logged = |run_id: &str, whole: bool| {
            let writer = place
                .start(run_id, 1, Role::Initiator, RunInfo::default())
                .expect("a log");
            writer.record(EventBody::FileFailed {
                path: "b.txt".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            });
            if !whole {
                writer.record(EventBody::LogIncomplete {
                    reason: "disk full".into(),
                });
            }
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                all_events_logged: true,
                ..Default::default()
            }));
            writer.finish(Outcome::Failed, None);
        };
        let lost = "8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a";
        logged(lost, false);
        assert!(failed_identities(dir.path(), &cut(lost), false).is_err());

        let whole = "8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b";
        logged(whole, true);
        let (failed, _) =
            failed_identities(dir.path(), &cut(whole), false).expect("completed by its log");
        assert_eq!(
            failed,
            [("a.txt".to_string(), None), ("b.txt".to_string(), None)].into()
        );

        // cr-ecm40-1: what a crash left, finished by recovery — `run-end`
        // appended, no summary of the run's own — completes nothing.
        let recovered = "8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c8c";
        let logs = dir.path().join("jobs").join("logs");
        let writer = place
            .start(recovered, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: "b.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        std::mem::forget(writer);
        // Made, and the event written, on the writer's thread.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let partial = loop {
            let found = std::fs::read_dir(&logs).ok().and_then(|entries| {
                entries.flatten().map(|entry| entry.path()).find(|path| {
                    let name = path.file_name().unwrap().to_string_lossy();
                    name.contains(recovered)
                        && name.ends_with(".partial.jsonl")
                        && std::fs::read_to_string(path)
                            .unwrap_or_default()
                            .contains("b.txt")
                })
            });
            if let Some(path) = found {
                break path;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the event was never written"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let crashed = dir.path().join("crashed");
        std::fs::create_dir_all(&crashed).unwrap();
        let left = crashed.join(partial.file_name().unwrap());
        std::fs::copy(&partial, &left).unwrap();
        let recovery = blit_core::job_log::recover(&crashed);
        assert_eq!(recovery.finished.len(), 1, "{:?}", recovery.problems);
        std::fs::remove_file(&partial).unwrap();
        std::fs::rename(
            &recovery.finished[0],
            logs.join(recovery.finished[0].file_name().unwrap()),
        )
        .unwrap();
        assert!(
            failed_identities(dir.path(), &cut(recovered), false).is_err(),
            "a recovered log completes nothing"
        );

        // cr-ecm41-1: nor one with no evidence that every event reached it —
        // an older blit's, whose relay was cut, said so in words only.
        let unmarked = "8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f";
        let writer = place
            .start(unmarked, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: "b.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Diagnostic {
            message: "the transfer still held its log lane open when the run ended; events it \
                      had not handed over are missing"
                .into(),
        });
        writer.record(EventBody::Summary(Default::default()));
        assert!(writer.finish(Outcome::Failed, None).complete);
        assert!(
            failed_identities(dir.path(), &cut(unmarked), false).is_err(),
            "a log with no evidence completes nothing"
        );

        // cr-ecm42-1: nor one with events written after its end, numbered on
        // — the reviewer's: a landed file and the missing one after `run-end`.
        let tailed = "8a9a8a9a8a9a8a9a8a9a8a9a8a9a8a9a";
        let writer = place
            .start(tailed, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: "b.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let at = blit_core::job_log::logs_for_run(&logs, tailed, None).unwrap()[0]
            .path
            .clone();
        let mut lines = String::new();
        std::io::Read::read_to_string(
            &mut blit_core::job_log::decode(std::fs::File::open(&at).unwrap()).unwrap(),
            &mut lines,
        )
        .unwrap();
        let last: blit_core::job_log::Event =
            serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        for (n, body) in [
            EventBody::FileCopied {
                path: "landed".into(),
                bytes: None,
                raw: None,
            },
            EventBody::FileFailed {
                path: "missing".into(),
                reason: "denied".into(),
                raw: None,
                left_in_place: Some(false),
                directory: false,
            },
        ]
        .into_iter()
        .enumerate()
        {
            let after = blit_core::job_log::Event {
                ts_ms: last.ts_ms,
                seq: last.seq + 1 + n as u64,
                body,
            };
            lines.push_str(&serde_json::to_string(&after).unwrap());
            lines.push('\n');
        }
        std::fs::write(&at, lines).unwrap();
        assert!(
            failed_identities(dir.path(), &cut(tailed), false).is_err(),
            "a log with events after its end completes nothing"
        );

        // cr-ecm40-1: nor one missing an event from its sequence.
        let gapped = "8d8d8d8d8d8d8d8d8d8d8d8d8d8d8d8d";
        let writer = place
            .start(gapped, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::Diagnostic {
            message: "the event lost".into(),
        });
        writer.record(EventBody::FileFailed {
            path: "b.txt".into(),
            reason: "denied".into(),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let at = blit_core::job_log::logs_for_run(&logs, gapped, None).unwrap()[0]
            .path
            .clone();
        let mut lines = String::new();
        std::io::Read::read_to_string(
            &mut blit_core::job_log::decode(std::fs::File::open(&at).unwrap()).unwrap(),
            &mut lines,
        )
        .unwrap();
        let kept: String = lines
            .lines()
            .filter(|line| !line.contains("the event lost"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_ne!(kept.len(), lines.len());
        std::fs::write(&at, kept).unwrap();
        assert!(
            failed_identities(dir.path(), &cut(gapped), false).is_err(),
            "a log with a gap completes nothing"
        );

        // cr-ecm43-2: nor another run's whole log under this run's name —
        // the reviewer's: it recopied what that run had failed and left out
        // this one's failure.
        let renamed = "8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e8e";
        let theirs = blit_core::job_log::logs_for_run(&logs, whole, None).unwrap()[0]
            .path
            .clone();
        let name = theirs.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(whole));
        std::fs::copy(&theirs, logs.join(name.replacen(whole, renamed, 1))).unwrap();
        assert_eq!(
            blit_core::job_log::logs_for_run(&logs, renamed, None)
                .unwrap()
                .len(),
            1
        );
        assert!(
            failed_identities(dir.path(), &cut(renamed), false).is_err(),
            "another run's log completes nothing"
        );
        // log-not-its-own: and gives a retry nothing where the record's own
        // list is whole — the file that run failed is not this one's to
        // retry, nor its evidence this one's.
        let mut own = cut(renamed);
        own.files_failed = 1;
        own.failures_truncated = false;
        let (failed, logged) =
            failed_identities(dir.path(), &own, true).expect("the record's own list");
        assert_eq!(failed, [("a.txt".to_string(), None)].into());
        assert!(logged.settled.is_empty(), "{:?}", logged.settled);
    }

    /// cr-jlr1-2: what follows the end of a run's own log gives a retry
    /// nothing — no failed file, and no word on what a failure left. Another
    /// run's whole log joined to this run's: the files it failed were added
    /// to the ones retried, and its word that a failure left its copy was
    /// taken for this run's.
    #[test]
    fn nothing_past_the_end_of_a_runs_own_log_is_retried() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let logged = |logs: std::path::PathBuf, run_id: &str, failures: &[(&str, bool)]| {
            let place = LogPlace {
                dir: logs,
                participant: "m1".into(),
                keep: 50,
                finished: None,
            };
            let writer = place
                .start(run_id, 1, Role::Initiator, RunInfo::default())
                .expect("a log");
            for (path, left) in failures {
                writer.record(EventBody::FileFailed {
                    path: path.to_string(),
                    reason: "denied".into(),
                    raw: None,
                    left_in_place: Some(*left),
                    directory: false,
                });
            }
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                files_failed: failures.len() as u64,
                all_events_logged: true,
                ..Default::default()
            }));
            let report = writer.finish(Outcome::Failed, None);
            assert!(report.complete, "{report:?}");
            report.path.expect("a log")
        };
        let run = "9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a";
        let own = logged(
            dir.path().join("jobs").join("logs"),
            run,
            &[("a.txt", false)],
        );
        let theirs = logged(
            dir.path().join("elsewhere"),
            "9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b",
            &[("a.txt", true), ("other.txt", false)],
        );
        let mut joined = std::fs::read(&own).unwrap();
        joined.extend(std::fs::read(&theirs).unwrap());
        std::fs::write(&own, joined).unwrap();
        let mut record = RunRecord::starting(
            run,
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        record.files_failed = 1;
        record.failures = vec![blit_core::job_record::Failure {
            path: "a.txt".into(),
            reason: "denied".into(),
            raw: None,
            place: None,
            directory: false,
        }];
        let (failed, logged) =
            failed_identities(dir.path(), &record, true).expect("the record's own list");
        assert_eq!(failed, [("a.txt".to_string(), None)].into());
        assert!(logged.left.is_empty(), "{:?}", logged.left);
        assert!(logged.read && !logged.complete);
    }

    /// cr-ecm38-7: a record whose list was cut, completed from a whole log
    /// that names a long file and a shortened rendering of it, names more
    /// files than it failed: nothing is retried. Retried, the rendering was
    /// asked for as a file.
    #[test]
    fn a_list_its_log_completes_names_no_more_files_than_it_failed() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let spec = JobSpec::new(
            "m1",
            "copy",
            "/".into(),
            blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
            blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
            Default::default(),
            None,
        );
        let long = format!("{}/name.bin", "d".repeat(4600));
        let rendering = format!("[truncated]…{}", &long[long.len() - 4000..]);
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let cut = |run_id: &str| {
            let mut record = RunRecord::starting(run_id, &spec);
            record.files_failed = 1;
            record.failures_truncated = true;
            record
        };
        let logged = |run_id: &str, names: &[&String]| {
            let writer = place
                .start(run_id, 1, Role::Initiator, RunInfo::default())
                .expect("a log");
            for name in names {
                writer.record(EventBody::FileFailed {
                    path: (*name).clone(),
                    reason: "source: missing".into(),
                    raw: None,
                    left_in_place: Some(false),
                    directory: false,
                });
            }
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                all_events_logged: true,
                ..Default::default()
            }));
            assert!(writer.finish(Outcome::Failed, None).complete);
        };
        let twice = "7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d7d";
        logged(twice, &[&long, &rendering]);
        assert!(failed_identities(dir.path(), &cut(twice), false).is_err());

        let once = "7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e";
        logged(once, &[&long]);
        let (failed, _) =
            failed_identities(dir.path(), &cut(once), false).expect("completed by its log");
        assert_eq!(failed, [(long, None)].into());
    }

    /// cr-ecm37-6: a record that names more files than it failed — an earlier
    /// blit's, which saved a long name twice, once by a shortened rendering
    /// of it — is not retried: which entry is the file cannot be told.
    /// Retried, the rendering was asked for as a file, and a second failure
    /// reported. One entry for its one failure is retried.
    #[test]
    fn a_record_naming_more_files_than_it_failed_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = RunRecord::starting(
            "6d6d6d6d6d6d6d6d6d6d6d6d6d6d6d6d",
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        let long = format!("{}/name.bin", "d".repeat(4600));
        record.files_failed = 1;
        record.failures = vec![
            blit_core::job_record::Failure {
                path: long.clone(),
                reason: "source: missing".into(),
                raw: None,
                place: None,
                directory: false,
            },
            blit_core::job_record::Failure {
                path: format!("[truncated]…{}", &long[long.len() - 4000..]),
                reason: "source: missing".into(),
                raw: None,
                place: None,
                directory: false,
            },
        ];
        assert!(failed_identities(dir.path(), &record, false).is_err());

        record.failures.truncate(1);
        let (failed, _) = failed_identities(dir.path(), &record, false).expect("a whole record");
        assert_eq!(failed, [(long, None)].into());
    }

    /// cr-ecm34-7: a file whose name is the old synthesized entry's,
    /// `(not retried)`, is a failed file like any other: the record that
    /// names it and counts it is whole, and its retry asks for it — no log
    /// needed. It was discarded as the placeholder, and the retry refused,
    /// knowing none of the one file that failed.
    #[test]
    fn a_failure_named_as_the_old_placeholder_is_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = RunRecord::starting(
            "6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c6c",
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        record.files_failed = 1;
        record.failures = vec![blit_core::job_record::Failure {
            path: "(not retried)".into(),
            reason: "denied".into(),
            raw: None,
            place: None,
            directory: false,
        }];
        let (failed, logged) =
            failed_identities(dir.path(), &record, false).expect("a whole record");
        assert_eq!(failed, [("(not retried)".to_string(), None)].into());
        assert!(!logged.read, "no log was needed");
    }

    /// D-2026-11-24-1 (cr-ecm33-5): a log marks a file left in place by its
    /// event's field, never by its words — a failure whose path and reason
    /// both hold the very sentence is not this run's leftover.
    #[test]
    fn a_logs_words_mark_nothing_left_in_place() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let run_id = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
        let sentence = blit_core::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE;
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let writer = place
            .start(run_id, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: format!("{sentence}.txt"),
            reason: format!("source: cannot open: {sentence}"),
            raw: None,
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::FileFailed {
            path: "left.txt".into(),
            reason: "write failed".into(),
            raw: None,
            left_in_place: Some(true),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let mut record = RunRecord::starting(
            run_id,
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        // Two failed, none named: the record is short, and the log is read.
        record.files_failed = 2;
        let (_, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(
            logged.read && logged.complete,
            "the log was read, and is whole"
        );
        assert_eq!(logged.left, [("left.txt".to_string(), None)].into());
    }

    #[test]
    fn an_old_records_ambiguity_is_settled_from_a_whole_log() {
        use blit_core::job_log::{EventBody, Outcome, Role, RunInfo};
        use blit_core::run_log::LogPlace;
        let dir = tempfile::tempdir().unwrap();
        let run_id = "0123456789abcdef0123456789abcdef";
        let text = "dup\u{FFFD}".to_string();
        let raw = Some("dup\\xff".to_string());
        let place = LogPlace {
            dir: dir.path().join("jobs").join("logs"),
            participant: "m1".into(),
            keep: 50,
            finished: None,
        };
        let writer = place
            .start(run_id, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: format!(
                "write failed: {}",
                blit_core::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
            ),
            raw: raw.clone(),
            left_in_place: Some(true),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        let report = writer.finish(Outcome::Failed, None);
        assert!(report.complete, "{report:?}");

        let mut record = RunRecord::starting(
            run_id,
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        // A whole list — one failure, counted once — from before identities.
        record.files_failed = 1;
        record.failures = vec![blit_core::job_record::Failure {
            path: text.clone(),
            reason: "write failed".into(),
            raw: raw.clone(),
            place: None,
            directory: false,
        }];
        record.left_in_place = vec![text.clone()];
        record.left_in_place_exact = false;
        let (failed, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(
            logged.read && logged.complete,
            "the log was read, and is whole"
        );
        assert_eq!(
            own_leftovers(&record, &failed, &logged).unwrap(),
            [(text.clone(), raw.clone())].into()
        );

        // A log that lost events cannot settle it: the failure is in the
        // log without the marker, but the log is not whole — refused.
        let other_run = "fedcba9876543210fedcba9876543210";
        let writer = place
            .start(other_run, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: "write failed".into(),
            raw: raw.clone(),
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::LogIncomplete {
            reason: "disk full".into(),
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).path.is_some());
        record.run_id = other_run.into();
        let (failed, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(logged.read && !logged.complete, "read, not whole");
        assert!(own_leftovers(&record, &failed, &logged).is_err());

        // Review cr-jl4fix5-1: a daemon sharing this folder keeps its
        // destination log of the run here too. Its marker stands although
        // the command's own log, folded after it, sent the file: a send is
        // not a landing, and one log's events clear nothing of another's.
        let two_roles = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";
        let writer = place
            .start(two_roles, 1, Role::Destination, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: format!(
                "write failed: {}",
                blit_core::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
            ),
            raw: raw.clone(),
            left_in_place: Some(true),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let writer = place
            .start(two_roles, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileSent {
            path: text.clone(),
            raw: raw.clone(),
        });
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: "write failed".into(),
            raw: raw.clone(),
            left_in_place: Some(false),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        record.run_id = two_roles.into();
        let (failed, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(logged.read && logged.complete);
        assert_eq!(
            own_leftovers(&record, &failed, &logged).unwrap(),
            [(text.clone(), raw.clone())].into()
        );

        // Within one log too, a send clears no leftover.
        let sent_after = "1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e";
        let writer = place
            .start(sent_after, 1, Role::Initiator, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: format!(
                "write failed: {}",
                blit_core::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
            ),
            raw: raw.clone(),
            left_in_place: Some(true),
            directory: false,
        });
        writer.record(EventBody::FileSent {
            path: text.clone(),
            raw: raw.clone(),
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        record.run_id = sent_after.into();
        let (_, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(logged.left.contains(&(text.clone(), raw.clone())));

        // And two logs that each landed the other's leftover keep both —
        // whichever is folded first, one log's copy clears nothing of the
        // other's.
        let crossed = "2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d";
        let other_text = "other\u{FFFD}".to_string();
        let other_raw = Some("other\\xff".to_string());
        let marker = format!(
            "write failed: {}",
            blit_core::remote::transfer::sink::INCOMPLETE_LEFT_IN_PLACE
        );
        for (role, mine, mine_raw, theirs, theirs_raw) in [
            (Role::Destination, &text, &raw, &other_text, &other_raw),
            (Role::Initiator, &other_text, &other_raw, &text, &raw),
        ] {
            let writer = place
                .start(crossed, 1, role, RunInfo::default())
                .expect("a log");
            writer.record(EventBody::FileFailed {
                path: mine.clone(),
                reason: marker.clone(),
                raw: mine_raw.clone(),
                left_in_place: Some(true),
                directory: false,
            });
            writer.record(EventBody::FileCopied {
                path: theirs.clone(),
                bytes: None,
                raw: theirs_raw.clone(),
            });
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                all_events_logged: true,
                ..Default::default()
            }));
            assert!(writer.finish(Outcome::Failed, None).complete);
        }
        // cr-ecm38-7: two files failed, one in each role's log, and the
        // record counts them both — a list its log completes names no more
        // than the record counts.
        record.run_id = crossed.into();
        record.files_failed = 2;
        let (_, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert_eq!(
            logged.left,
            [(text.clone(), raw.clone()), (other_text, other_raw)].into()
        );
        record.files_failed = 1;

        // Review cr-jl4fix6-1: one machine's sessions in one role are one
        // stream — attempt 1 leaves a copy, attempt 2 lands the file, a
        // later attempt fails it without one: the stale leftover is gone,
        // the file still failed.
        let attempts = "3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c";
        for (attempt, body) in [
            (
                1,
                EventBody::FileFailed {
                    path: text.clone(),
                    reason: marker.clone(),
                    raw: raw.clone(),
                    left_in_place: Some(true),
                    directory: false,
                },
            ),
            (
                2,
                EventBody::FileCopied {
                    path: text.clone(),
                    bytes: None,
                    raw: raw.clone(),
                },
            ),
            (
                3,
                EventBody::FileFailed {
                    path: text.clone(),
                    reason: "write failed".into(),
                    raw: raw.clone(),
                    left_in_place: Some(false),
                    directory: false,
                },
            ),
        ] {
            let writer = place
                .start(attempts, attempt, Role::Initiator, RunInfo::default())
                .expect("a log");
            writer.record(body);
            writer.record(EventBody::Summary(blit_core::job_log::Summary {
                all_events_logged: true,
                ..Default::default()
            }));
            assert!(writer.finish(Outcome::Failed, None).complete);
        }
        record.run_id = attempts.into();
        let (failed, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(logged.read && logged.complete);
        assert!(logged.left.is_empty(), "{:?}", logged.left);
        assert!(failed.contains(&(text.clone(), raw.clone())));

        // ...but another machine's log in the same role is another stream:
        // its copy clears nothing of this one's.
        let machines = "4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b";
        let writer = place
            .start(machines, 1, Role::Destination, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileFailed {
            path: text.clone(),
            reason: marker.clone(),
            raw: raw.clone(),
            left_in_place: Some(true),
            directory: false,
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        let elsewhere = LogPlace {
            participant: "m2".into(),
            ..place.clone()
        };
        let writer = elsewhere
            .start(machines, 1, Role::Destination, RunInfo::default())
            .expect("a log");
        writer.record(EventBody::FileCopied {
            path: text.clone(),
            bytes: None,
            raw: raw.clone(),
        });
        writer.record(EventBody::Summary(blit_core::job_log::Summary {
            all_events_logged: true,
            ..Default::default()
        }));
        assert!(writer.finish(Outcome::Failed, None).complete);
        record.run_id = machines.into();
        let (_, logged) = failed_identities(dir.path(), &record, false).unwrap();
        assert!(logged.left.contains(&(text.clone(), raw.clone())));
    }

    /// Review cr-jl4fix2-1: a left-in-place status is the entry's own —
    /// two names of one text, one of which left its copy and landed, the
    /// other still failed: the other is not the run's leftover.
    #[test]
    fn left_in_place_status_is_the_entrys_own() {
        let text = "dup\u{FFFD}".to_string();
        let mut record = RunRecord::starting(
            "0123456789abcdef0123456789abcdef",
            &JobSpec::new(
                "m1",
                "copy",
                "/".into(),
                blit_core::job_record::SpecEndpoint::Local { path: "/a/".into() },
                blit_core::job_record::SpecEndpoint::Local { path: "/b/".into() },
                Default::default(),
                None,
            ),
        );
        // The entry that left its copy (and later landed) had other bytes.
        record.left_in_place_raw = vec!["dup\\xfe".into()];
        record.left_in_place = vec!["text.txt".into()];
        let logged = HashSet::from([("logged.txt".to_string(), None)]);
        assert!(!is_left_in_place(&record, &logged, &text, Some("dup\\xff")));
        assert!(is_left_in_place(&record, &logged, &text, Some("dup\\xfe")));
        assert!(is_left_in_place(&record, &logged, "text.txt", None));
        assert!(!is_left_in_place(
            &record,
            &logged,
            "text.txt",
            Some("text\\xff")
        ));
        assert!(is_left_in_place(&record, &logged, "logged.txt", None));
    }

    /// Reviews cr-jl4-2, cr-jl4fix1-2: a failed non-UTF-8 name is retried
    /// by its own bytes on every host — kept as bytes, and on the wire sent
    /// as them, never as its lossy text.
    #[test]
    fn a_raw_named_failure_is_retried_by_its_bytes_on_any_host() {
        let failed = [
            (
                "dir/bad\u{FFFD}.txt".to_string(),
                Some("dir/bad\\xff.txt".to_string()),
            ),
            ("plain.txt".to_string(), None),
        ];
        let (names, raw_names) = retry_names(failed.iter());
        assert_eq!(names, HashSet::from([PathBuf::from("plain.txt")]));
        assert_eq!(raw_names, HashSet::from([b"dir/bad\xff.txt".to_vec()]));

        let spec =
            blit_core::transfers::filter::build_spec(&blit_core::transfers::filter::FilterInputs {
                include: &[],
                exclude: &[],
                files_from: None,
                retry_only: Some(&names),
                retry_left: false,
                retry_only_raw: Some(&raw_names),
                source_root: None,
                ignore_case: false,
                min_size: None,
                max_size: None,
                min_age: None,
                max_age: None,
                resolved: None,
                files_from_read: None,
                retry_unread: None,
                retry_unread_raw: None,
                retry_directories: None,
                retry_directories_raw: None,
            })
            .unwrap();
        assert_eq!(spec.files_from, ["plain.txt"]);
        assert_eq!(spec.files_from_raw, [b"dir/bad\xff.txt".to_vec()]);
    }
}

#[cfg(test)]
mod tests {

    /// LIST_JOBS rule 12: no character a note can hold reaches what is
    /// shown as a character that breaks the line, moves the terminal or
    /// reorders the text — every one of them, the whole of Unicode asked —
    /// and the rest are shown as typed, a Windows path's `\` included.
    #[test]
    fn a_shown_note_holds_no_character_that_moves_the_line() {
        let moving = |c: char| {
            c.is_control()
                || matches!(
                    c,
                    '\u{2028}'
                        | '\u{2029}'
                        | '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        };
        let mut escaped = 0;
        for c in (0..=0x10ffff).filter_map(char::from_u32) {
            let shown = super::shown_text(&format!("a{c}b"));
            if moving(c) {
                escaped += 1;
                assert!(
                    !shown.contains(c) && shown.starts_with("a\\") && shown.ends_with('b'),
                    "U+{:04X} is shown as {shown:?}",
                    u32::from(c)
                );
            } else {
                assert_eq!(shown, format!("a{c}b"), "U+{:04X}", u32::from(c));
            }
        }
        // C0, DEL, C1, and the 15 that move text.
        assert_eq!(escaped, 32 + 1 + 32 + 15);
        assert_eq!(
            super::shown_text("D:\\Photos\tto\nthe NAS\r\u{1b}[31m"),
            "D:\\Photos\\tto\\nthe NAS\\r\\u{1b}[31m"
        );
    }

    /// Review cr-jlfix1-2: a raw-byte name and a UTF-8 name that reads like
    /// its escape are two files, counted and shown apart; the same file
    /// named twice counts once.
    #[test]
    fn failed_names_are_told_apart_by_identity() {
        let mut named = FailedNames::default();
        named.add("caf\u{fffd}".into(), Some("caf\\xe9".into()), "a".into());
        named.add("caf\\xe9".into(), None, "b".into());
        // A UTF-8 name that reads like the label the raw one once had.
        named.add("raw:caf\\xe9".into(), None, "c".into());
        named.add(
            "caf\u{fffd}".into(),
            Some("caf\\xe9".into()),
            "a again".into(),
        );
        assert_eq!(named.distinct.len(), 3);
        assert_eq!(
            named.shown,
            [
                ("caf\\xe9".to_string(), "a".to_string()),
                ("caf\\\\xe9".to_string(), "b".to_string()),
                ("raw:caf\\\\xe9".to_string(), "c".to_string()),
            ]
        );
    }

    use super::*;

    #[test]
    fn format_uptime_renders_hours_minutes_seconds() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(45), "45s");
        assert_eq!(format_uptime(125), "2m 5s");
        assert_eq!(format_uptime(3661), "1h 1m");
    }

    #[test]
    fn format_ms_switches_to_seconds_above_1k() {
        assert_eq!(format_ms(0), "0ms");
        assert_eq!(format_ms(999), "999ms");
        assert_eq!(format_ms(1000), "1.0s");
        assert_eq!(format_ms(3500), "3.5s");
    }

    #[test]
    fn module_path_handles_each_empty_combination() {
        assert_eq!(module_path("", ""), "/");
        assert_eq!(module_path("", "p"), "p");
        assert_eq!(module_path("mod", ""), "mod");
        assert_eq!(module_path("mod", "sub/dir"), "mod/sub/dir");
    }

    #[test]
    fn progress_json_preserves_byte_and_file_denominators() {
        let value = watch_progress_json(
            &blit_core::generated::TransferProgress {
                transfer_id: "t1".into(),
                bytes_completed: 4096,
                bytes_total: 8192,
                files_completed: 2,
                files_total: 4,
                throughput_bps: 1024,
            },
            1024,
        );
        assert_eq!(value["bytes_completed"], 4096);
        assert_eq!(value["bytes_total"], 8192);
        assert_eq!(value["files_completed"], 2);
        assert_eq!(value["files_total"], 4);
        assert_eq!(
            human_progress_line(
                "t1",
                &blit_core::generated::TransferProgress {
                    transfer_id: "t1".into(),
                    bytes_completed: 4096,
                    bytes_total: 8192,
                    files_completed: 2,
                    files_total: 4,
                    throughput_bps: 1024,
                },
                1024,
            ),
            "[progress] t1 bytes=4096/8192 files=2/4 throughput=1.00 KiB/s"
        );
    }

    /// jobs-watch-counts-from-watch-start: a watch that began 4 s into a
    /// transfer showed its totals, then the daemon's replay of the events
    /// from its start — counting from nothing again — each with the rate
    /// of one tick. It shows the transfer's own totals, from where its first
    /// line had them, and the transfer's rate over its run.
    #[test]
    fn a_watch_shows_the_transfers_own_totals_and_rate() {
        let mut shown = sample_active_snapshot();
        shown.start_unix_ms = 10_000;
        shown.bytes_completed = 7_077_888;
        shown.files_completed = 1;
        let tick =
            |bytes: u64, files: u64, throughput_bps: u64| blit_core::generated::TransferProgress {
                transfer_id: "t1".into(),
                bytes_completed: bytes,
                bytes_total: 104_857_600,
                files_completed: files,
                files_total: 20,
                throughput_bps,
            };
        // Replayed from before the watch began.
        assert_eq!(shown.progress(&tick(0, 0, 0), 14_000), None);
        assert_eq!(shown.progress(&tick(786_432, 0, 7_864_320), 14_000), None);
        // Live: its own totals, its rate over the 4 s it has run.
        assert_eq!(
            shown.progress(&tick(8_126_464, 1, 0), 14_000),
            Some(8_126_464 / 4)
        );
        assert_eq!(shown.bytes_completed, 8_126_464);
        assert_eq!(shown.progress(&tick(7_077_888, 1, 0), 14_100), None);
    }

    /// `ExitCode` doesn't implement `PartialEq`, so we compare
    /// via the `Debug` repr — stable across releases of std
    /// and good enough to pin the contract.
    fn exit_code_repr(c: ExitCode) -> String {
        format!("{:?}", c)
    }

    fn sample_active_snapshot() -> ActiveSnapshot {
        ActiveSnapshot {
            kind: blit_core::generated::TransferKind::DelegatedPull as i32,
            peer: "10.0.0.5:443".to_string(),
            module: "mod-a".to_string(),
            path: "sub/dir".to_string(),
            start_unix_ms: 1_700_000_000_000,
            bytes_completed: 512,
            files_completed: 2,
        }
    }

    /// c-6 round 2 regression: terminal JSON shape on the
    /// stream-complete path must match the GetState-finished
    /// path. Pre-fix the stream path emitted only
    /// (state, transfer_id, bytes, files, duration_ms,
    /// tcp_fallback_used, ok), missing kind/peer/module/path/
    /// start_unix_ms that the snapshot path provides. Merging
    /// with the cached ActiveSnapshot restores parity.
    #[test]
    fn active_snapshot_to_finished_complete_carries_all_finished_fields() {
        let snap = sample_active_snapshot();
        let complete = blit_core::generated::TransferComplete {
            transfer_id: "t1-7".to_string(),
            bytes: 1024,
            files: 4,
            duration_ms: 1200,
            tcp_fallback_used: true,
            files_failed: 2,
            not_carried: vec![blit_core::generated::NotCarriedCount {
                kind: blit_core::generated::NotCarriedKind::Fifo as i32,
                count: 3,
            }],
            links_made: 0,
        };
        let merged = snap.to_finished_complete(&complete);
        assert_eq!(merged.files_failed, 2);
        // TREE_FIDELITY D9 (slice 4): and what its source did not carry.
        assert_eq!(merged.not_carried, complete.not_carried);
        assert_eq!(merged.transfer_id, "t1-7");
        assert_eq!(merged.kind, snap.kind);
        assert_eq!(merged.peer, snap.peer);
        assert_eq!(merged.module, snap.module);
        assert_eq!(merged.path, snap.path);
        assert_eq!(merged.start_unix_ms, snap.start_unix_ms);
        assert_eq!(merged.duration_ms, 1200);
        assert_eq!(merged.bytes, 1024);
        assert_eq!(merged.files, 4);
        assert!(merged.tcp_fallback_used);
        assert!(merged.ok);
        assert!(merged.error_message.is_empty());
        let json = watch_json(&WatchSnapshot::Finished(merged));
        assert_eq!(json["bytes"], 1024);
        assert_eq!(json["files"], 4);
        assert_eq!(json["tcp_fallback_used"], true);
    }

    /// Same parity check on the stream-error path.
    #[test]
    fn active_snapshot_to_finished_error_carries_all_finished_fields() {
        let snap = sample_active_snapshot();
        let err = blit_core::generated::TransferError {
            transfer_id: "t1-7".to_string(),
            message: "module not found".to_string(),
            ..Default::default()
        };
        let merged = snap.to_finished_error(&err);
        assert_eq!(merged.transfer_id, "t1-7");
        assert_eq!(merged.kind, snap.kind);
        assert_eq!(merged.peer, snap.peer);
        assert_eq!(merged.module, snap.module);
        assert_eq!(merged.path, snap.path);
        assert_eq!(merged.start_unix_ms, snap.start_unix_ms);
        // duration_ms is computed from now - start; just
        // sanity-check it's non-negative (saturating sub).
        let _ = merged.duration_ms;
        assert_eq!(merged.bytes, 512);
        assert_eq!(merged.files, 2);
        assert!(!merged.ok);
        assert_eq!(merged.error_message, "module not found");
    }

    /// jobs-daemon-words-raw: what a daemon sends — a transfer's ID, the
    /// words of its failure, which can hold a file's name — reaches no
    /// terminal as it is. `jobs cancel`'s four lines, a watch's line for a
    /// failure it sees happen, and a finished transfer's status in `jobs
    /// list HOST` and `jobs watch` show an escape sequence; they do not send
    /// it. All but the refusal's line printed it as it was.
    #[test]
    fn a_daemons_words_are_shown_not_obeyed() {
        let hostile = "t1\u{1b}[7m";
        let words = "cannot open a\u{1b}]0;owned\u{7}b\rc";
        let mut lines = vec![watch_failed_line(hostile, words)];
        for outcome in [
            CancelJobOutcome::Cancelled {
                transfer_id: hostile.to_string(),
            },
            CancelJobOutcome::NotFound {
                transfer_id: hostile.to_string(),
            },
            CancelJobOutcome::Unsupported {
                transfer_id: hostile.to_string(),
                message: words.to_string(),
            },
            CancelJobOutcome::Refused {
                transfer_id: hostile.to_string(),
            },
        ] {
            lines.push(cancel_line("host\u{1b}[7m:9031", &outcome));
        }
        let failed = blit_core::generated::TransferRecord {
            ok: false,
            error_message: words.to_string(),
            ..Default::default()
        };
        lines.push(finished_status(&failed));
        for line in &lines {
            assert!(
                !line.chars().any(char::is_control),
                "a control character reaches the terminal: {line:?}"
            );
            assert!(
                line.contains("\\u{1b}"),
                "the escape sequence is shown: {line:?}"
            );
        }
        assert_eq!(
            lines[0],
            "blit: transfer 't1\\u{1b}[7m' failed: cannot open a\\u{1b}]0;owned\\u{7}b\\rc"
        );
        assert_eq!(
            lines[2],
            "No active transfer with id 't1\\u{1b}[7m' on host\\u{1b}[7m:9031"
        );
        assert_eq!(lines[5], "FAILED: cannot open a\\u{1b}]0;owned\\u{7}b\\rc");
    }

    #[test]
    fn cancel_exit_code_maps_each_outcome_to_the_contract_code() {
        let cancelled = CancelJobOutcome::Cancelled {
            transfer_id: "t1".to_string(),
        };
        let not_found = CancelJobOutcome::NotFound {
            transfer_id: "t2".to_string(),
        };
        let unsupported = CancelJobOutcome::Unsupported {
            transfer_id: "t3".to_string(),
            message: "kind not cancellable".to_string(),
        };
        // cancel-refusal-wrong-exit: "the daemon cannot cancel it".
        let refused = CancelJobOutcome::Refused {
            transfer_id: "t4".to_string(),
        };
        assert_eq!(
            exit_code_repr(cancel_exit_code(&refused)),
            exit_code_repr(ExitCode::from(2)),
            "Refused must exit 2",
        );

        assert_eq!(
            exit_code_repr(cancel_exit_code(&cancelled)),
            exit_code_repr(ExitCode::SUCCESS),
            "Cancelled must exit 0",
        );
        assert_eq!(
            exit_code_repr(cancel_exit_code(&not_found)),
            exit_code_repr(ExitCode::from(1)),
            "NotFound must exit 1",
        );
        assert_eq!(
            exit_code_repr(cancel_exit_code(&unsupported)),
            exit_code_repr(ExitCode::from(2)),
            "Unsupported must exit 2",
        );
    }

    /// TREE_FIDELITY D9 (slice 5, item 12): a daemon's record says what did
    /// not land by what each entry is, from its count by kind; with none, as
    /// entries. It said `FAILED: N file(s)` of every one.
    #[test]
    fn a_records_failed_entries_are_said_by_their_kind() {
        let record = |by_kind: Option<(u64, u64)>| blit_core::generated::TransferRecord {
            ok: true,
            files_failed: 3,
            failed_by_kind: by_kind.map(|(directories, links)| {
                blit_core::generated::FailedByKind { directories, links }
            }),
            ..Default::default()
        };
        assert_eq!(
            finished_status(&record(Some((1, 1)))),
            "FAILED: 1 file(s), 1 directory and 1 link did not land"
        );
        assert_eq!(
            finished_status(&record(Some((0, 0)))),
            "FAILED: 3 file(s) did not land"
        );
        assert_eq!(
            finished_status(&record(None)),
            "FAILED: 3 entries did not land"
        );
    }
}
