// closed-output-endings: a command's answer is written through
// `crate::output`, under its one rule for an output nobody reads, and
// nowhere else (`std::io::stdout` is refused by `clippy.toml`).
#![deny(clippy::print_stdout)]

#[macro_use]
mod output;

mod check;
mod cli;
mod completions;
mod confirm;
mod context;
mod df;
mod diagnostics;
mod du;
mod find;
mod jobs;
mod list_command;
mod list_modules;
mod ls;
mod profile;
mod report;
mod rm;
mod run_log;
mod scan;
mod style;
mod transfers;

use crate::check::run_check;
use crate::cli::{Cli, Commands, DiagnosticsCommand, JobsCommand, TransferArgs};
use crate::context::AppContext;
use crate::diagnostics::{run_diagnostics_dump, run_diagnostics_perf};
use crate::jobs::run_jobs;
use crate::run_log::RunOrigin;
use crate::transfers::{run_move, run_transfer};
use blit_core::config;
use blit_core::remote::transfer::{
    outcome_for_report, TransferLifecycleOutcome, TransferLifecycleTrace,
};
use blit_core::transfers::dispatch::TransferKind;
use blit_core::transfers::retry::run_with_retries;
use clap::Parser;
use eyre::Result;
use std::future::Future;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let lifecycle_trace = TransferLifecycleTrace::from_env();
    lifecycle_trace.record("async_main_enter", None);
    // win-1: the command future lives on the heap, not in the main
    // thread's frames. `#[tokio::main]` polls this body on the process's
    // MAIN thread, whose stack is 1 MiB on Windows, and a debug build's
    // poll frames hold every nested future inline — the destination
    // routes overflowed it (see `docs/plan/SOURCE_SIDE_CONTAINMENT.md`,
    // "Windows fixes"). `tests/main_thread_stack_budget.rs` holds the
    // budget on every platform.
    let result = Box::pin(run_cli(&lifecycle_trace)).await;
    // closed-output-endings: what is held is written, and a command whose
    // output nobody read ends as every command does then.
    let result = output::settle(result);
    match finish_command_lifecycle(&lifecycle_trace, result).await {
        // TRANSFER_RULINGS T2: a move that kept its source because a name was
        // the same file as another at the destination exits 2 — said as every
        // error is, and known by its type.
        Err(error) if blit_core::transfers::failures::source_kept(&error) => {
            eprintln!("Error: {error:?}");
            Ok(ExitCode::from(2))
        }
        // cancel-has-no-kind: a transfer cancelled on its daemon — said in
        // plain words as its run ended (`CommandRun::finish`), with no error
        // chain and no source location; the status stays 1, as for any
        // transfer that stopped.
        Err(error) if blit_core::transfers::failures::cancelled(&error) => Ok(ExitCode::from(1)),
        // question-eof-words: the question got no answer — said in its own
        // words, with no source location; the status stays 1.
        Err(error) if confirm::no_answer(&error).is_some() => {
            if let Some(no_answer) = confirm::no_answer(&error) {
                eprintln!("blit: {no_answer}");
            }
            Ok(ExitCode::from(1))
        }
        other => other,
    }
}

async fn run_cli(lifecycle_trace: &TransferLifecycleTrace) -> Result<ExitCode> {
    // w5-1: without a backend every log::warn!/error! in blit-core is
    // silently discarded. Stderr, warn level, `blit: <level>: <msg>` —
    // shown as every text for people is (names-raw-on-terminal).
    blit_core::stderr_log::init_for_people("blit");
    report::install()?;
    // `--help` and `--version` are the command's answer, written as every
    // answer is (closed-output-endings); clap would exit 0 behind a closed
    // output.
    let Cli {
        config_dir,
        diagnostics_counter_file,
        diagnostics_scan_failure_name_cap,
        command,
    } = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(ended) => return Ok(output::parse_ended(ended)),
    };
    lifecycle_trace.record(
        "argument_parse_end",
        Some(TransferLifecycleOutcome::Success),
    );

    if let Some(dir) = config_dir.as_ref() {
        config::set_config_dir(dir);
    }

    // audit-l39: pre-0.1.1 this was BLIT_TEST_COUNTER_FILE. Env vars
    // are out for app + diagnostic config; install via the CLI flag.
    if let Some(path) = diagnostics_counter_file {
        blit_core::remote::instrumentation::set_counter_path(path);
    }
    if let Some(cap) = diagnostics_scan_failure_name_cap {
        blit_core::remote::instrumentation::set_scan_failure_name_cap(cap);
    }

    lifecycle_trace.record("context_load_begin", None);
    let mut ctx = AppContext::load();
    lifecycle_trace.record("context_load_end", Some(TransferLifecycleOutcome::Success));

    let exit_code = match command {
        // pfc-5: the transfer verbs' status carries the destination's
        // per-file failure verdict — 0 when every file landed, 2 when the
        // operation completed with files that did not. Propagated directly,
        // like `check` and `jobs` below.
        // win-1: `run_with_retries` boxes each attempt, and `run_transfer`
        // / `run_move` box their route dispatch, so this frame holds
        // pointers rather than sessions.
        Commands::Copy(args) => {
            Box::pin(run_command(
                &ctx,
                Verb::Copy,
                args,
                lifecycle_trace,
                RunOrigin::default(),
            ))
            .await?
        }
        Commands::Mirror(args) => {
            Box::pin(run_command(
                &ctx,
                Verb::Mirror,
                args,
                lifecycle_trace,
                RunOrigin::default(),
            ))
            .await?
        }
        Commands::Move(args) => {
            Box::pin(run_command(
                &ctx,
                Verb::Move,
                args,
                lifecycle_trace,
                RunOrigin::default(),
            ))
            .await?
        }
        Commands::Scan(args) => {
            scan::run_scan(args).await?;
            ExitCode::SUCCESS
        }
        Commands::ListModules(args) => {
            list_modules::run_list_modules(args).await?;
            ExitCode::SUCCESS
        }
        Commands::Ls(args) => ls::run_ls(args).await?,
        Commands::Du(args) => du::run_du(args).await?,
        Commands::Df(args) => df::run_df(args).await?,
        Commands::Rm(args) => rm::run_rm(args).await?,
        Commands::Find(args) => find::run_find(args).await?,
        Commands::Completions(args) => {
            completions::run_completions(args).await?;
            ExitCode::SUCCESS
        }
        Commands::Profile(args) => {
            profile::run_profile(args)?;
            ExitCode::SUCCESS
        }
        // `check`'s exit code carries semantic info (0 identical /
        // 1 differences / 2 errors), so we propagate it directly — as do
        // the transfer verbs above and `jobs` below. The remaining
        // commands return Ok(()) and use the default 0.
        Commands::Check(args) => run_check(&args).await?,
        Commands::Diagnostics { command } => match command {
            DiagnosticsCommand::Perf(args) => {
                run_diagnostics_perf(&mut ctx, &args)?;
                ExitCode::SUCCESS
            }
            DiagnosticsCommand::Dump(args) => {
                run_diagnostics_dump(&args)?;
                ExitCode::SUCCESS
            }
        },
        // `jobs cancel` exits 0/1/2 (Cancelled / NotFound /
        // Unsupported) per the §6.5 contract; `jobs list`
        // always exits 0. The runner returns the right
        // `ExitCode` for both; propagate it directly like
        // `check`.
        // JOB_LOGS jl-3b: a saved job runs as the command it was.
        Commands::Jobs {
            command: JobsCommand::Run(args),
        } => {
            let job = jobs::job_to_run(&args.job).await?;
            let verb = Verb::from_word(&job.verb)
                .ok_or_else(|| eyre::eyre!("a job of an unknown kind ({})", job.verb))?;
            let jobs::JobToRun { args, origin, .. } = job;
            Box::pin(run_command(&ctx, verb, args, lifecycle_trace, origin)).await?
        }
        // JOB_LOGS jl-4: a retry runs as the command that re-sends what
        // failed — or, with nothing failed, says so.
        Commands::Jobs {
            command: JobsCommand::Retry(args),
        } => match jobs::job_to_retry(&args.job).await? {
            None => ExitCode::SUCCESS,
            Some(job) => {
                let verb = Verb::from_word(&job.verb)
                    .ok_or_else(|| eyre::eyre!("a job of an unknown kind ({})", job.verb))?;
                let jobs::JobToRun { args, origin, .. } = job;
                Box::pin(run_command(&ctx, verb, args, lifecycle_trace, origin)).await?
            }
        },
        Commands::Jobs { command } => run_jobs(command).await?,
    };

    Ok(exit_code)
}

/// The transfer verbs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verb {
    Copy,
    Mirror,
    Move,
}

impl Verb {
    fn word(self) -> &'static str {
        match self {
            Verb::Copy => "copy",
            Verb::Mirror => "mirror",
            Verb::Move => "move",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [Verb::Copy, Verb::Mirror, Verb::Move]
            .into_iter()
            .find(|verb| verb.word() == word)
    }
}

/// One copy, mirror or move command — or a saved job run again — as one run
/// (JOB_LOGS jl-2, jl-3): one ID, its own log and job record, around every
/// pass and `--retry` rerun; `--save` keeps the job first, `--export`
/// writes it, with how the run went, after.
///
/// pfc-5: the status carries the destination's per-file failure verdict —
/// 0 when every file landed, 2 when the operation completed with files
/// that did not. win-1: `run_with_retries` boxes each attempt, and
/// `run_transfer` / `run_move` box their route dispatch, so this frame
/// holds pointers rather than sessions.
async fn run_command(
    ctx: &AppContext,
    verb: Verb,
    mut args: TransferArgs,
    lifecycle_trace: &TransferLifecycleTrace,
    origin: RunOrigin,
) -> Result<ExitCode> {
    // LIST_JOBS rule 12: a note is a saved job's — refused first on a
    // command that saves none, before anything is read, kept or sent.
    crate::jobs::refuse_unkept_note(&args)?;
    // LIST_JOBS rule 8: and `--now` is a list's — refused on a command that
    // gives none.
    crate::jobs::refuse_now_without_a_list(&args)?;
    // EXCLUDE_CASE_MATCHING slice 3b: a pattern file becomes patterns
    // before anything else reads the command — its record included.
    // `move` takes no filter and no pattern file: refused here, files
    // unread and BEFORE a job is saved (cr-ecm3-2 — a saved job holds
    // patterns, never a file, so one saved from a refused `move
    // --exclude-from` ran again with no filter at all).
    if matches!(verb, Verb::Move) {
        crate::transfers::reject_move_filters(&args)?;
    } else {
        // mirror-list-deletes-unlisted: `mirror` takes no list — refused
        // first, as `move`'s filters are, before anything is read or kept.
        if matches!(verb, Verb::Mirror) {
            crate::transfers::reject_mirror_list(&args, TransferKind::Mirror)?;
        }
        crate::transfers::absorb_pattern_files(&mut args).await?;
        // cr-ecm5-3: and the excludes are resolved against the source
        // once, here — what is validated, warned about, shown in the
        // question and run is this one resolution.
        crate::transfers::resolve_excludes_once(&mut args);
    }
    // retry-pull-lands-deeper: where the command writes is settled here,
    // once, before anything can make the destination — and every attempt
    // `--retry` makes, every part, writes there.
    crate::transfers::settle_destination(&mut args);
    // cr-ecm4-4: and a command refused for what it says is refused HERE,
    // before a run is recorded, a job saved or a job exported. Saving
    // came first, so `move --ignore-case --save nightly`, or a mirror
    // whose pattern file held a class no name can match, replaced a
    // working `nightly` with a job that can never run.
    let kind = match verb {
        Verb::Mirror => TransferKind::Mirror,
        Verb::Copy | Verb::Move => TransferKind::Copy,
    };
    crate::transfers::refuse_unrunnable(&args, kind, matches!(verb, Verb::Move))?;
    // LIST_JOBS rule 8: a command with a list resolves it, saves a job of
    // what it resolved to, and runs it only with `--now` — as the saved job
    // it is. It is no run of its own: none is recorded for it.
    if args.files_from.is_some() {
        return Box::pin(run_list(ctx, verb, args, lifecycle_trace)).await;
    }
    args.run = crate::run_log::CommandRun::start(verb.word(), &args, origin);
    let run = args.run.clone();
    if let Some(name) = &args.save {
        let run = run.as_ref().ok_or_else(|| {
            eyre::eyre!("this command cannot be saved as a job: it has no run ID")
        })?;
        let note = blit_core::job_record::NoteChange::given(args.note.as_deref());
        if let Err(error) = run.save_as(name, note, args.json).await {
            run.finish(&Err(eyre::eyre!("{error:#}"))).await;
            return Err(error);
        }
    }
    // retry-asks-again: what the command says before it starts — its
    // warnings, and the question before a deletion — is said here, once,
    // and its answer serves every attempt `--retry` makes and every part:
    // each attempt asked again, and a second read the end of a piped-in
    // answer and stopped the command. No: nothing is done, as before.
    let go_ahead =
        crate::transfers::say_before_starting(&mut args, kind, matches!(verb, Verb::Move));
    let wait = Duration::from_secs(args.wait);
    let parts = retry_parts(&args);
    if parts.len() > 1 {
        if let Some(run) = &run {
            run.add_up_parts();
        }
    }
    let mut result: Result<ExitCode> = Ok(ExitCode::SUCCESS);
    let parts: &[TransferArgs] = match go_ahead {
        Ok(true) => &parts,
        Ok(false) => &[],
        Err(error) => {
            result = Err(error);
            &[]
        }
    };
    for part in parts {
        let part_result = run_with_retries(
            part.retry,
            wait,
            |_n| -> Pin<Box<dyn Future<Output = Result<ExitCode>> + '_>> {
                match verb {
                    Verb::Copy => {
                        Box::pin(run_transfer(ctx, part, TransferKind::Copy, lifecycle_trace))
                    }
                    Verb::Mirror => Box::pin(run_transfer(
                        ctx,
                        part,
                        TransferKind::Mirror,
                        lifecycle_trace,
                    )),
                    Verb::Move => Box::pin(run_move(ctx, part, lifecycle_trace)),
                }
            },
        )
        .await;
        // The first part that did not succeed says how the run went.
        match part_result {
            Err(error) => {
                result = Err(error);
                break;
            }
            Ok(next) => {
                if matches!(result, Ok(code) if code == ExitCode::SUCCESS) {
                    result = Ok(next);
                }
            }
        }
    }
    if let Some(run) = &run {
        run.finish(&result).await;
        if let Some(file) = &args.export {
            if let Err(error) = run.export_to(file, args.json).await {
                // The transfer's own error comes first; this one is said.
                match &result {
                    Ok(_) => return Err(error),
                    Err(_) => sayln!("blit: {error:#}"),
                }
            }
        }
    } else if args.export.is_some() {
        eyre::bail!("this command's job cannot be exported: it has no run ID");
    }
    // closed-output-endings: the run's record is written; now its summary,
    // held since it was made (`transfers::render_result`). A run whose
    // summary has been seen is listed, and can be retried.
    output::release();
    // cancel-has-no-kind: the run says a cancel in its own words as it ends
    // (`CommandRun::finish`); a command that keeps no run says them here.
    // `main` ends it (its arm beside `source_kept`'s and `NoAnswer`'s).
    if run.is_none() {
        if let Err(error) = &result {
            if blit_core::transfers::failures::cancelled(error) {
                sayln!("blit: {}", crate::run_log::CANCELLED_LINE);
            }
        }
    }
    result
}

/// LIST_JOBS rules 8, 10, 11 (`list_command`): a command given a list, between
/// two local paths. The list is resolved on this machine and the job saved —
/// under `--save NAME`, which replaces the job of that name only now that
/// every line is accounted for, or under the verb and the time — and nothing
/// is copied unless `--now`: then the job is run as `blit jobs run NAME`
/// runs it, after the question of rule 10 when a line was skipped. What is
/// said, in this order: what the list became; what happened; what to do
/// next. The status is 2 wherever a line was skipped (rule 5), also when
/// nothing was run; 1 with nobody to answer the question.
async fn run_list(
    ctx: &AppContext,
    verb: Verb,
    args: TransferArgs,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<ExitCode> {
    let list = args.files_from.clone().expect("a command with a list");
    let (src, _dst, within) = list_command::local_ends(&args)?;
    let resolution = list_command::resolved(&list, &src, within).await?;
    let skipped = resolution.report.skipped;
    let asking = args.now && skipped > 0 && !args.yes;
    if !args.json {
        for line in list_command::became(&resolution, asking, args.verbose) {
            outln!("{line}");
        }
    }
    // The job: the command as typed, its list's entries in place of the
    // list.
    let selection = blit_core::list_jobs::Selection::of(&resolution);
    let mut job = args.clone();
    job.files_from = None;
    job.selection = Some(std::sync::Arc::new(selection));
    let (spec, config_dir) = crate::run_log::list_job_spec(verb.word(), &job).await?;
    let note = blit_core::job_record::NoteChange::given(args.note.as_deref());
    let (name, saved) =
        list_command::save(&config_dir, args.save.as_deref(), verb.word(), spec, note).await?;
    if let Some(file) = &args.export {
        list_command::export(&config_dir, &name, file).await?;
    }
    let next = |name: &str| {
        if !args.json {
            outln!("Run it: blit jobs run {name}");
            outln!("Saved jobs: blit jobs list");
        }
    };
    let said_saved = |what: &str| {
        if args.json {
            return;
        }
        outln!("Saved as job {name}. {what}");
        if saved.replaced {
            outln!("It replaces the job saved as {name} before.");
        }
        for line in crate::jobs::saved_note_lines(&name, &saved, args.note.is_some()) {
            outln!("{line}");
        }
    };
    let skipped_status = || {
        if skipped > 0 {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        }
    };
    if !args.now {
        if args.json {
            outln!(
                "{}",
                serde_json::to_string_pretty(&list_command::document(
                    &resolution,
                    &name,
                    saved.replaced,
                    false
                ))?
            );
        }
        said_saved("Nothing has been copied yet.");
        next(&name);
        return Ok(skipped_status());
    }
    let go_ahead = if asking {
        crate::confirm::ask_skipped(
            skipped,
            || {
                for line in list_command::skipped(&resolution.report) {
                    eprintln!("{line}");
                }
            },
            args.yes,
        )
    } else {
        Ok(true)
    };
    // `--json`: ONE document on standard output. Not run, it is the list's
    // and the job's; run, the run's own, which carries them.
    let not_run_document = || -> Result<()> {
        if args.json {
            outln!(
                "{}",
                serde_json::to_string_pretty(&list_command::document(
                    &resolution,
                    &name,
                    saved.replaced,
                    false
                ))?
            );
        }
        Ok(())
    };
    let go_ahead = match go_ahead {
        Ok(go_ahead) => go_ahead,
        Err(no_answer) => {
            not_run_document()?;
            said_saved("Not run.");
            next(&name);
            return Err(no_answer);
        }
    };
    if !go_ahead {
        not_run_document()?;
        said_saved("Not run.");
        next(&name);
        return Ok(skipped_status());
    }
    said_saved("Running it now:");
    // As `blit jobs run NAME` runs it — read back from where it was saved —
    // shown as the command asked to be shown.
    let jobs::JobToRun {
        args: mut run_args,
        origin,
        ..
    } = jobs::job_to_run(&name).await?;
    run_args.json = args.json;
    run_args.verbose = args.verbose;
    run_args.progress = args.progress;
    run_args.diagnostics_no_retry_wait = args.diagnostics_no_retry_wait;
    run_args.workers = args.workers;
    run_args.checkers = args.checkers;
    if args.json {
        run_args.list_and_job = Some(std::sync::Arc::new(list_command::document(
            &resolution,
            &name,
            saved.replaced,
            true,
        )));
    }
    let result = Box::pin(run_command(ctx, verb, run_args, lifecycle_trace, origin)).await;
    next(&name);
    match result {
        Ok(code) if skipped > 0 && code == ExitCode::SUCCESS => Ok(ExitCode::from(2)),
        other => other,
    }
}

/// The parts a command runs as: itself, or — a `jobs retry` of an
/// `--ignore-existing` job whose failed writes left this run's own
/// incomplete copies (review cr-jl4-1) — those paths apart, as such
/// (cr-ecm12-2), then the rest, as the in-command retry passes split them.
fn retry_parts(args: &TransferArgs) -> Vec<TransferArgs> {
    use std::collections::HashSet;
    let (Some(left), Some(all)) = (&args.retry_left_in_place, &args.retry_only) else {
        return vec![args.clone()];
    };
    let empty = HashSet::new();
    let left_raw = args.retry_left_in_place_raw.as_ref().unwrap_or(&empty);
    let all_raw = args.retry_only_raw.as_ref().unwrap_or(&empty);
    if !args.ignore_existing || (left.is_empty() && left_raw.is_empty()) {
        return vec![args.clone()];
    }
    let mut own = args.clone();
    own.retry_only = Some(left.clone());
    own.retry_only_raw = Some(left_raw.clone());
    // cr-ecm12-2: said to be this run's own copies, with the option on.
    own.retry_left = true;
    own.retry_left_in_place = None;
    own.retry_left_in_place_raw = None;
    // TREE_FIDELITY D7 (slice 3): a directory leaves no copy of its own, so
    // the directories go with the rest.
    own.retry_directories = None;
    own.retry_directories_raw = None;
    let rest: HashSet<std::path::PathBuf> = all.difference(left).cloned().collect();
    let rest_raw: HashSet<Vec<u8>> = all_raw.difference(left_raw).cloned().collect();
    if rest.is_empty() && rest_raw.is_empty() {
        return vec![own];
    }
    let mut others = args.clone();
    others.retry_only = Some(rest);
    others.retry_only_raw = Some(rest_raw);
    others.retry_left_in_place = None;
    others.retry_left_in_place_raw = None;
    // TRANSFER_RULINGS T2 (a later retry): the clashes the run recorded are
    // the retry's failures once — carried by its first part, whose account
    // the parts add up to.
    others.retry_clashes = None;
    vec![own, others]
}

fn lifecycle_result_outcome<T>(result: &Result<T>) -> TransferLifecycleOutcome {
    match result {
        Ok(_) => TransferLifecycleOutcome::Success,
        Err(err) => outcome_for_report(err),
    }
}

async fn finish_command_lifecycle<T>(
    lifecycle_trace: &TransferLifecycleTrace,
    result: Result<T>,
) -> Result<T> {
    lifecycle_trace.record("command_terminal", Some(lifecycle_result_outcome(&result)));
    lifecycle_trace.flush_async().await;
    result
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use blit_core::generated::session_error::Code;
    use blit_core::transfer_session::SessionFault;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    async fn terminal_for(
        result: Result<()>,
    ) -> (
        Result<()>,
        Vec<blit_core::remote::transfer::TransferLifecycleEvent>,
        usize,
    ) {
        let events: Arc<Mutex<Vec<_>>> = Arc::default();
        let captured = Arc::clone(&events);
        let flushes = Arc::new(AtomicUsize::new(0));
        let captured_flushes = Arc::clone(&flushes);
        let trace = TransferLifecycleTrace::capture_with_flush(
            "cli-terminal",
            move |event| captured.lock().unwrap().push(event),
            move || {
                captured_flushes.fetch_add(1, Ordering::Relaxed);
            },
        );

        let returned = finish_command_lifecycle(&trace, result).await;
        let captured = events.lock().unwrap().clone();
        (returned, captured, flushes.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn command_terminal_is_once_outcome_aware_and_flushed() {
        let (success, events, flushes) = terminal_for(Ok(())).await;
        assert!(success.is_ok());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "command_terminal");
        assert_eq!(events[0].outcome, Some(TransferLifecycleOutcome::Success));
        assert_eq!(flushes, 1);

        let refusal = eyre::Report::new(SessionFault::refusal(
            Code::ReadOnly,
            "presentation does not classify this",
        ));
        let (returned, events, flushes) = terminal_for(Err(refusal)).await;
        assert!(returned.is_err());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].outcome, Some(TransferLifecycleOutcome::Refused));
        assert_eq!(flushes, 1);

        let (returned, events, flushes) = terminal_for(Err(eyre::eyre!("ordinary error"))).await;
        assert!(returned.is_err());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].outcome, Some(TransferLifecycleOutcome::Error));
        assert_eq!(flushes, 1);
    }
}

#[cfg(test)]
mod retry_parts_tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;

    /// Reviews cr-jl4-1, cr-jl4fix1-2: an `--ignore-existing` retry splits
    /// its text and raw names alike — the run's own leftovers with the
    /// flag off, the rest with it on.
    #[test]
    fn an_ignore_existing_retry_splits_text_and_raw_names() {
        let args = TransferArgs {
            ignore_existing: true,
            retry_only: Some(HashSet::from([
                PathBuf::from("own.txt"),
                PathBuf::from("rest.txt"),
            ])),
            retry_left: false,
            retry_places: None,
            retry_clashes: None,
            retry_only_raw: Some(HashSet::from([b"own\xff".to_vec(), b"rest\xff".to_vec()])),
            retry_left_in_place: Some(HashSet::from([PathBuf::from("own.txt")])),
            retry_left_in_place_raw: Some(HashSet::from([b"own\xff".to_vec()])),
            ..TransferArgs::default()
        };
        let parts = retry_parts(&args);
        assert_eq!(parts.len(), 2);
        // cr-ecm12-2: the option stays on; the part says what its paths are.
        assert!(parts[0].ignore_existing && parts[0].retry_left);
        assert_eq!(
            parts[0].retry_only,
            Some(HashSet::from([PathBuf::from("own.txt")]))
        );
        assert_eq!(
            parts[0].retry_only_raw,
            Some(HashSet::from([b"own\xff".to_vec()]))
        );
        assert!(parts[1].ignore_existing && !parts[1].retry_left);
        assert_eq!(
            parts[1].retry_only,
            Some(HashSet::from([PathBuf::from("rest.txt")]))
        );
        assert_eq!(
            parts[1].retry_only_raw,
            Some(HashSet::from([b"rest\xff".to_vec()]))
        );
    }

    /// TRANSFER_RULINGS T2 (a later retry): a retry run in two parts carries
    /// the clashes its run recorded once — in its first part — for the parts'
    /// accounts add up to the run's.
    #[test]
    fn a_retry_in_two_parts_carries_its_clashes_once() {
        let clash = blit_core::claims::SameFile {
            name: blit_core::claims::EntryName::of("y.txt", None),
            other: blit_core::claims::EntryName::of("x.txt", None),
        };
        let args = TransferArgs {
            ignore_existing: true,
            retry_only: Some(HashSet::from([
                PathBuf::from("own.txt"),
                PathBuf::from("rest.txt"),
            ])),
            retry_clashes: Some(vec![clash.clone()]),
            retry_left_in_place: Some(HashSet::from([PathBuf::from("own.txt")])),
            ..TransferArgs::default()
        };
        let parts = retry_parts(&args);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].retry_clashes, Some(vec![clash]));
        assert_eq!(parts[1].retry_clashes, None);
    }
}
