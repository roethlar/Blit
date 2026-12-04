use crate::cli::TransferArgs;
use crate::context::AppContext;
use crate::style::{Palette, Role};
use blit_core::display::{format_bps, format_bytes};
use blit_core::endpoints::Endpoint;
use blit_core::remote::transfer::{
    ProgressEvent, ProgressTotals, RemoteTransferProgress, TransferLifecycleTrace,
};
use blit_core::run_log::End;
use blit_core::transfer_session::{LocalMirrorOptions, LocalMirrorSummary, TransferOutcome};
use eyre::Result;
use indicatif::{ProgressBar, ProgressStyle};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

/// ssc-6: the copy/mirror run with output deferred, so the orchestrator
/// can run retry passes before printing the one final summary. Same
/// compare mapping as [`run_local_transfer`] (not the move rule).
pub async fn run_local_transfer_quiet(
    ctx: &AppContext,
    args: &TransferArgs,
    src_path: &Path,
    dest_path: &Path,
    mirror: bool,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<LocalMirrorSummary> {
    // win-1: boxed so every caller (main pass and each retry pass) holds
    // a pointer to the session instead of the session itself.
    Box::pin(run_local_transfer_inner(
        ctx,
        args,
        src_path,
        dest_path,
        mirror,
        true,
        false,
        Some(lifecycle_trace),
    ))
    .await
}

/// Same as [`run_local_transfer`] but for the MOVE verb: the caller
/// takes ownership of when (and whether) to print the final summary
/// (a failure during source-delete can then surface without first
/// emitting a successful-looking JSON document on stdout — R49-F3),
/// and the compare maps through the move rule (review otp-10b-2 F3):
/// transfer unconditionally, or `--checksum` for the one skip that is
/// content-proven safe — a SizeMtime skip of a same-size same-mtime
/// changed file followed by the source-delete would destroy the only
/// copy, the same otp-10a F1 hazard the remote move verbs closed.
pub async fn run_local_transfer_deferred(
    ctx: &AppContext,
    args: &TransferArgs,
    src_path: &Path,
    dest_path: &Path,
    mirror: bool,
) -> Result<LocalMirrorSummary> {
    // win-1: boxed, as in `run_local_transfer_quiet`.
    Box::pin(run_local_transfer_inner(
        ctx, args, src_path, dest_path, mirror, true, true, None,
    ))
    .await
}

/// Print the standard summary block for a completed local
/// transfer. Exposed for `run_local_transfer_deferred` callers
/// (move) that need to emit output AFTER their own follow-up
/// (source-delete) succeeds. Mirrors the inline print in
/// `run_local_transfer_inner` so deferred + inline callers
/// produce byte-identical output.
pub fn print_local_transfer_summary(
    ctx: &AppContext,
    args: &TransferArgs,
    mirror: bool,
    summary: &LocalMirrorSummary,
    elapsed: Duration,
    src_path: &Path,
    dest_path: &Path,
    unretried: u64,
    // move-leftover-no-report: what a move adds to the document.
    move_fields: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<()> {
    // Only presentation fields are read here; the compare mode (and
    // thus the move_verb flag) is irrelevant to printing.
    let options = build_local_options(ctx, args, mirror, false)?;
    emit_summary(
        args.json,
        SummaryOptions::from_local(mirror, &options),
        summary,
        elapsed,
        src_path,
        dest_path,
        unretried,
        move_fields,
        super::retry::nothing_left_to_send(args),
        super::failed_files_log(args, None).as_deref(),
        args.list_and_job.as_deref(),
    );
    Ok(())
}

/// The whole end-of-operation output for a local run: the summary in the
/// caller's chosen format, then the per-file failure block (pfc-5).
///
/// One function so the inline (copy/mirror) and deferred (move) paths stay
/// byte-identical, and so the block cannot be attached to only one of
/// them. The failure block is emitted OUTSIDE [`summary_lines`]
/// deliberately: that renderer stops after one line for the up-to-date and
/// empty-source outcomes, and a run whose only planned file failed
/// classifies as up-to-date (zero copied files) — exactly the run that must
/// not report a clean summary and nothing else.
///
/// TRANSFER_RULINGS T2 (a later retry): a retry that `nothing_left` to send
/// — every file its run failed is another name's file at the destination —
/// says so in place of the summary of what it sent (it sent nothing, and
/// the source was never empty), in text and in `--json` alike.
#[allow(clippy::too_many_arguments)]
fn emit_summary(
    json_output: bool,
    options: SummaryOptions,
    summary: &LocalMirrorSummary,
    elapsed: Duration,
    src_path: &Path,
    dest_path: &Path,
    unretried: u64,
    move_fields: Option<&serde_json::Map<String, serde_json::Value>>,
    nothing_left: Option<usize>,
    // failure-block-names-no-log-command: the command that lists every
    // file the run failed.
    log: Option<&str>,
    // LIST_JOBS: under `--json --now`, the list and its job, put into the
    // run's one document.
    list_and_job: Option<&serde_json::Value>,
) {
    if json_output {
        print_summary_json(
            options.mirror,
            summary,
            elapsed,
            src_path,
            dest_path,
            unretried,
            move_fields,
            nothing_left.is_some(),
            list_and_job,
        );
    } else if let Some(clashes) = nothing_left {
        outln!("{}", super::retry::nothing_left_line(clashes));
        print_local_not_carried(options, summary, log);
        // LIST_JOBS "Running": and what became of a list's entries.
        print_local_selection(summary);
        crate::transfers::failures::print_failure_block_of(
            summary.dry_run,
            crate::transfers::failures::Failed::of(
                summary.files_failed,
                summary.failed_paths.len(),
                &summary.failed_paths_kind,
                summary.failed_paths_truncated,
            ),
            &summary.failures,
            unretried,
            crate::transfers::failures::Clashes::of(
                summary.clashes.len(),
                summary.clashes_truncated,
            ),
            log,
        );
    } else {
        print_summary(options, summary, elapsed);
        // TREE_FIDELITY D9 (slice 4): what was not carried, after the
        // summary — the same in a dry run.
        print_local_not_carried(options, summary, log);
        // LIST_JOBS "Running": and what became of a list's entries.
        print_local_selection(summary);
        // TRANSFER_RULINGS T2 (a dry run): said as what a run would do.
        crate::transfers::failures::print_failure_block_of(
            summary.dry_run,
            crate::transfers::failures::Failed::of(
                summary.files_failed,
                summary.failed_paths.len(),
                &summary.failed_paths_kind,
                summary.failed_paths_truncated,
            ),
            &summary.failures,
            unretried,
            crate::transfers::failures::Clashes::of(
                summary.clashes.len(),
                summary.clashes_truncated,
            ),
            log,
        );
    }
    // TRANSFER_RULINGS T2 (a dry run): and, once, that a clash at a place
    // where nothing stands is found only by a run — when it would make two
    // names that differ only in case.
    if let Some(clash) = &summary.unseen_clash {
        sayln!(
            "blit: {}",
            crate::transfers::failures::unseen_clash_note(clash)
        );
    }
}

/// LIST_JOBS "Running": what a list's job made of its entries, for `--json`
/// — how many it held, and each it skipped by its number, its names (bytes
/// where a name is not text), what it was and the kind of why; the list
/// kept bounded, and said so when cut.
pub(crate) fn selection_json(
    selection: &blit_core::transfer_session::local::SelectionRun,
) -> serde_json::Value {
    serde_json::json!({
        "entries": selection.entries,
        "entries_skipped": selection.skipped,
        "skipped": selection.skipped_named.iter().map(|skipped| {
            serde_json::json!({
                "number": skipped.number,
                "path": blit_core::list_jobs::shown_names(&skipped.names),
                "names": skipped.names.iter().map(|name| match name {
                    blit_core::list_jobs::Name::Text(text) => serde_json::json!(text),
                    blit_core::list_jobs::Name::Bytes(bytes) => serde_json::json!({ "bytes": bytes }),
                }).collect::<Vec<_>>(),
                "was": skipped.was.word(),
                "why": skipped.why.word(),
            })
        }).collect::<Vec<_>>(),
        "skipped_cut": selection.skipped > selection.skipped_named.len() as u64,
    })
}

/// LIST_JOBS "Running": what a list's job made of its entries, for people,
/// after the summary — each entry it skipped said (the first of them, and
/// how many more), and a job that held no entry said as one.
fn print_local_selection(summary: &LocalMirrorSummary) {
    let Some(selection) = &summary.selection else {
        return;
    };
    if selection.entries == 0 {
        outln!("The job's list resolved to no entry: nothing was copied, nothing deleted.");
        return;
    }
    if selection.skipped == 0 {
        return;
    }
    outln!(
        "{} of the job's {} listed entries skipped:",
        selection.skipped,
        selection.entries
    );
    for skipped in &selection.skipped_named {
        outln!("  {}", skipped.said());
    }
    let more = selection.skipped - selection.skipped_named.len() as u64;
    if more > 0 {
        outln!("  … and {more} more");
    }
}

/// TREE_FIDELITY D9 (slice 4): a local run's not-carried block, as every
/// route prints it.
fn print_local_not_carried(
    options: SummaryOptions,
    summary: &LocalMirrorSummary,
    log: Option<&str>,
) {
    super::not_carried::print_not_carried(
        super::not_carried::NotCarried::of(
            &summary.not_carried,
            &summary.not_carried_named,
            summary.not_carried_named_truncated,
        ),
        options.verbose,
        log,
    );
}

async fn run_local_transfer_inner(
    ctx: &AppContext,
    args: &TransferArgs,
    src_path: &Path,
    dest_path: &Path,
    mirror: bool,
    defer_output: bool,
    move_verb: bool,
    lifecycle_trace: Option<&TransferLifecycleTrace>,
) -> Result<LocalMirrorSummary> {
    // TREE_FIDELITY D3 (`tf-5e`): a link typed as itself is there, wherever
    // it leads.
    super::refuse_a_source_not_as_typed(src_path)?;

    let mut options = build_local_options(ctx, args, mirror, move_verb)?;
    // Snapshot the presentation fields before the options value is moved
    // into the session.
    let summary_options = SummaryOptions::from_local(mirror, &options);
    let json_output = args.json;
    let debug_mode = options.debug_mode;
    let workers = options.workers;
    if debug_mode {
        eprintln!(
            "blit: debug: worker limiter active – local apply pipeline capped to {workers} worker(s)."
        );
    }

    // `effective_progress` decides WHEN the display engages; what it shows
    // is the live lane. Per-file lines are a `-v` feature of the display,
    // and `-v` shows the display (remote-progress-not-fitted); under
    // `--json` it is JSON lines (json-progress-not-json) — as on every
    // route.
    let (sink, progress_row) = super::remote::ProgressDisplay::start(
        args,
        format!(
            "{} {} → {}",
            if mirror { "Mirroring" } else { "Copying" },
            blit_core::shown::path(src_path),
            blit_core::shown::path(dest_path)
        ),
        move_verb,
        super::one_file_name(&Endpoint::Local(src_path.to_path_buf())),
        Counted::Landed,
    );
    options.progress_events = sink;
    // JOB_LOGS jl-2: the run's log reads the same facts on its own bounded
    // lane, whether or not a live row draws them.
    if let Some(run) = &args.run {
        options.progress_events = run.with_log(options.progress_events.take(), End::Receiving);
    }

    let start = Instant::now();
    let result = blit_core::transfers::local::run(src_path, dest_path, options).await;

    // Clear the row BEFORE the result is propagated: a live steady-tick
    // row would otherwise redraw over the error the caller prints.
    progress_row.finish(result.is_ok()).await;
    let summary = result?;

    let elapsed = start.elapsed();
    if !defer_output {
        super::render_result(
            lifecycle_trace.expect("inline local output has a lifecycle trace"),
            || {
                emit_summary(
                    json_output,
                    summary_options,
                    &summary,
                    elapsed,
                    src_path,
                    dest_path,
                    0,
                    None,
                    None,
                    super::failed_files_log(args, None).as_deref(),
                    args.list_and_job.as_deref(),
                );
                Ok(())
            },
        )?;
    }

    Ok(summary)
}

/// How often the row re-renders. Events are drained continuously (the
/// pipeline must never block on the sink) but folded into one repaint
/// per interval, so a hot small-file run costs one format per tick
/// instead of one per file.
const ROW_REFRESH: Duration = Duration::from_millis(125);

/// Upper bound on waiting for the consumer after the session returned.
/// A blocking enumeration task cannot be aborted (`spawn_blocking`), so
/// a failed session can still hold a sink clone; the exit path must not
/// hang on the row.
const ROW_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// The row's own column budget. indicatif's `{wide_msg}` re-clips the
/// message against the live terminal width on every draw — that is what
/// guarantees the row never wraps — so this is only the width the row
/// lays itself out for. Chosen to fit the conventional 80-column
/// terminal: wider terminals simply leave the row short instead of
/// stretching a path across the screen, narrower ones are clipped by
/// indicatif with the counters (rendered first) intact.
const ROW_COLUMNS: usize = 80;

/// Below this the current-file segment is an ellipsis and a couple of
/// characters — noise rather than information, so the row drops it and
/// keeps the counters.
const MIN_FILE_SEGMENT: usize = 12;

/// Phase the event stream has reached. Ordered, and the row only ever
/// moves forward: a late enumeration event during the copy must not
/// relabel the row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum LivePhase {
    #[default]
    Enumerating,
    Comparing,
    Copying,
    Deleting,
}

impl LivePhase {
    /// clp-3: the palette role for this phase. Mapping lives here so the
    /// phase and its colour cannot drift apart, and so adding a phase
    /// without choosing a colour fails the match at build time.
    fn role(self) -> Role {
        match self {
            LivePhase::Enumerating => Role::PhaseEnumerating,
            LivePhase::Comparing => Role::PhaseComparing,
            LivePhase::Copying => Role::PhaseCopying,
            LivePhase::Deleting => Role::PhaseDeleting,
        }
    }
}

/// Everything the live row renders. Counters ride blit-core's shared
/// fold ([`ProgressTotals`], w6-1 — consumers must not re-derive the
/// folding rules); the phase, the diff-finished fact, and the current
/// file are local.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LiveRowState {
    phase: LivePhase,
    totals: ProgressTotals,
    /// The destination diffed the whole manifest: `manifest_files` is
    /// final. Not a phase — it can arrive while the copy already runs —
    /// but without it zero needed files is indistinguishable from a scan
    /// still running, and an up-to-date tree says "enumerating" for the
    /// whole run.
    diff_complete: bool,
    /// Most recent finished file, shown as the row's current-activity
    /// segment. The per-file lane is the only cheap signal the session
    /// already emits; there is no in-flight-file event to prefer.
    current_file: Option<String>,
    /// ssc-6: `(pass, of, files)` while an end-of-run retry pass runs, so
    /// the copy row says "retrying …" instead of "copying …".
    retry_pass: Option<(u32, u32, usize)>,
    /// remote-progress-not-fitted: the bytes a second the copy moved over
    /// the last measured second, once one has been measured ([`Pace`]).
    rate: Option<u64>,
    /// Nothing has moved for [`STALL_AFTER`] while files are still to come
    /// ([`Pace`]): the copy row says "stalled" in place of a rate.
    stalled: bool,
    /// remote-progress-counts-sent: what the counts are of.
    counted: Counted,
}

/// What a display's counts are of (remote-progress-counts-sent): what the
/// destination took — locally, on a pull, between two daemons, whose
/// destination says what landed — or what this end has handed over, on a
/// push, whose destination says what it took only in its closing summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Counted {
    #[default]
    Landed,
    Sent,
}

impl Counted {
    /// The copy row's phase word.
    fn verb(self) -> &'static str {
        match self {
            Counted::Landed => "copying",
            Counted::Sent => "sending",
        }
    }

    /// The JSON events' `counted`.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Counted::Landed => "landed",
            Counted::Sent => "sent",
        }
    }
}

impl LiveRowState {
    fn apply(&mut self, event: &ProgressEvent) {
        self.totals.apply(event);
        let phase = match event {
            // Source walk liveness.
            ProgressEvent::Enumerated { .. } => LivePhase::Enumerating,
            // The destination diff decided these files need transfer.
            ProgressEvent::ManifestBatch { .. } => LivePhase::Comparing,
            ProgressEvent::DiffComplete => {
                self.diff_complete = true;
                LivePhase::Comparing
            }
            // Bytes are landing.
            ProgressEvent::Payload { .. } => LivePhase::Copying,
            // names-raw-on-terminal: shown as every message shows a name,
            // by the exact bytes the event carries where it is not text.
            ProgressEvent::FileComplete { path, raw } => {
                self.current_file = Some(blit_core::shown::name(path, raw.as_deref()));
                LivePhase::Copying
            }
            // A file that did not land names nothing to show as
            // copying; the row keeps its phase, and a file's size is the
            // JSON lines' alone.
            ProgressEvent::FileFailed { .. }
            | ProgressEvent::FileSize { .. }
            | ProgressEvent::NotCarried { .. } => self.phase,
            // The mirror's delete pass — no longer "copying".
            ProgressEvent::DeleteBegin | ProgressEvent::Deleted { .. } => LivePhase::Deleting,
            // pfc-4: the summary reconciliation only corrects the
            // counters (`ProgressTotals::apply`, folded above) — it names
            // no file and starts no phase, so the row keeps whatever
            // phase it was in. pfc-5 owns rendering the failures
            // themselves.
            ProgressEvent::SummaryReconciled { .. } => self.phase,
        };
        self.phase = self.phase.max(phase);
    }
}

/// Render the row's message, laid out for `width` columns. Pure state →
/// string (the row's only other content is the spinner), so the format
/// and the truncation are unit-testable.
///
/// Columns are counted as a terminal shows them (remote-progress-not-fitted:
/// a wide character takes two), and the width is the terminal's own, read
/// at each repaint; indicatif's `{wide_msg}` cuts again against it.
/// Production always goes through the styled path — with a disabled palette
/// when colour is unwanted — so this plain form exists only as the reference
/// the clp-3 guards compare against.
#[cfg(test)]
fn render_live_row(state: &LiveRowState, width: usize) -> String {
    render_live_row_styled(state, width, Palette::disabled())
}

/// clp-3: the row, coloured. `render_live_row` above is this with a disabled
/// palette, so the plain form cannot drift from the coloured one.
fn render_live_row_styled(state: &LiveRowState, width: usize, palette: Palette) -> String {
    let (head, file, shown) = row_parts(state);
    lay_out_row(head, file, width).render(palette, shown)
}

/// The row as a plain line (remote-progress-not-fitted): what the row says,
/// but the file it last finished, unfitted and uncoloured — for a standard
/// error that is not a terminal, where nothing is redrawn.
fn plain_line(state: &LiveRowState) -> (String, LivePhase) {
    let (head, _, shown) = row_parts(state);
    (head, shown)
}

/// The row's pieces: its head (phase word and counters), the file it last
/// finished, and the phase it is showing.
fn row_parts(state: &LiveRowState) -> (String, Option<&str>, LivePhase) {
    let totals = &state.totals;
    // remote-progress-not-fitted: the rate of the last measured second, or
    // that nothing moves.
    let pace = if state.stalled {
        format!("{ROW_SEPARATOR}stalled")
    } else {
        state
            .rate
            .map(|rate| format!("{ROW_SEPARATOR}{}", format_bps(rate)))
            .unwrap_or_default()
    };
    let copy_row = || match state.retry_pass {
        // ssc-6: a retry pass is a copy over the failed set; the phase word
        // says which pass and how many files it is retrying.
        Some((pass, of, files)) => format!(
            "retrying {files} file(s) (pass {pass} of {of}) • {}/{} files • {}{pace}",
            totals.files,
            totals.manifest_files,
            format_bytes(totals.bytes)
        ),
        None => format!(
            "{} • {}/{} files • {}{pace}",
            state.counted.verb(),
            totals.files,
            totals.manifest_files,
            format_bytes(totals.bytes)
        ),
    };
    // The row, and the phase it is showing — which is not always
    // `state.phase`: an up-to-date tree renders the walk, and a
    // diff-complete tree renders the copy row before the first byte lands.
    // Decided here, with the words (D-2026-11-24-1), never read back from
    // them.
    let (head, file, shown) = match state.phase {
        // The pass deletes inside one blocking call, so there is no
        // count to move until it is over.
        LivePhase::Deleting => (
            "deleting • removing extraneous destination entries".to_string(),
            None,
            LivePhase::Deleting,
        ),
        LivePhase::Copying => (
            copy_row(),
            state.current_file.as_deref(),
            LivePhase::Copying,
        ),
        LivePhase::Enumerating | LivePhase::Comparing => {
            if !state.diff_complete {
                match state.phase {
                    LivePhase::Enumerating => (
                        format!("enumerating • {} files found", totals.enumerated_files),
                        None,
                        LivePhase::Enumerating,
                    ),
                    _ => (
                        format!(
                            "comparing • {} files found • {} to copy",
                            totals.enumerated_files, totals.manifest_files
                        ),
                        None,
                        LivePhase::Comparing,
                    ),
                }
            } else if totals.manifest_files == 0 {
                // The diff wanted nothing: the walk is the whole story.
                // (A mirror may still delete; that arrives as its own
                // phase.)
                (
                    format!("up to date • {} files checked", totals.enumerated_files),
                    None,
                    LivePhase::Enumerating,
                )
            } else {
                // Need list final, first byte not yet observed — the
                // apply pipeline is already running, so the copy row is
                // the honest one.
                (
                    copy_row(),
                    state.current_file.as_deref(),
                    LivePhase::Copying,
                )
            }
        }
    };
    (head, file, shown)
}

/// The row after truncation, still in pieces.
///
/// clp-3: layout happens on PLAIN text and colour is applied to the finished
/// pieces. Escape sequences are zero-width on screen but not zero-length in
/// a `String`, so styling before this point would corrupt every width
/// calculation above.
struct RowLayout {
    head: String,
    file: Option<String>,
}

impl RowLayout {
    /// Assemble. A disabled palette reproduces the pre-clp-3 bytes exactly,
    /// which is what `fit_row` and every existing row test rely on.
    fn render(&self, palette: Palette, phase: LivePhase) -> String {
        if !palette.is_enabled() {
            let mut row = self.head.clone();
            if let Some(file) = &self.file {
                row.push_str(ROW_SEPARATOR);
                row.push_str(file);
            }
            return row;
        }
        // The head is `<phase word> • <detail>`, joined a few lines above by
        // this same module, so splitting it back apart is reading our own
        // format rather than parsing someone else's. The
        // `styling_never_changes_the_visible_row` guard pins that: strip the
        // colour back off and the bytes must equal the plain row.
        let mut row = match self.head.split_once(ROW_SEPARATOR) {
            Some((phase_word, detail)) => {
                let mut head = palette.paint(phase.role(), phase_word);
                head.push_str(&palette.paint(Role::Muted, ROW_SEPARATOR));
                head.push_str(detail);
                head
            }
            None => palette.paint(phase.role(), &self.head),
        };
        if let Some(file) = &self.file {
            row.push_str(&palette.paint(Role::Muted, ROW_SEPARATOR));
            row.push_str(&palette.paint(Role::Muted, file));
        }
        row
    }
}

const ROW_SEPARATOR: &str = " • ";

fn lay_out_row(head: String, file: Option<&str>, width: usize) -> RowLayout {
    let head = fit_head(&head, width);
    let Some(file) = file else {
        return RowLayout { head, file: None };
    };
    let remaining = width
        .saturating_sub(columns(&head))
        .saturating_sub(columns(ROW_SEPARATOR));
    if remaining < MIN_FILE_SEGMENT {
        return RowLayout { head, file: None };
    }
    let file = truncate_path_head(file, remaining);
    RowLayout {
        head,
        file: Some(file),
    }
}

/// The columns `text` takes on a terminal: a wide character two.
fn columns(text: &str) -> usize {
    console::measure_text_width(text)
}

/// Shorten a path from the LEFT: the tail names the file, the leading
/// directories are the disposable part.
fn truncate_path_head(path: &str, width: usize) -> String {
    if columns(path) <= width {
        return path.to_string();
    }
    let keep = width.saturating_sub(columns("…"));
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0;
    for character in path.chars().rev() {
        let wide = columns(character.encode_utf8(&mut [0; 4]));
        if used + wide > keep {
            break;
        }
        used += wide;
        tail.push(character);
    }
    let mut out = String::from("…");
    out.extend(tail.into_iter().rev());
    out
}

/// Hard bound for text that must not push the row past `width`.
fn truncate_columns(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let wide = columns(character.encode_utf8(&mut [0; 4]));
        if used + wide > width {
            break;
        }
        used += wide;
        out.push(character);
    }
    out
}

/// The head, fitted to `width` (remote-progress-not-fitted): as many of its
/// ` • `-joined segments as fit whole — a segment is never cut, so no row
/// ends in a separator — and the first alone cut short where not even it
/// fits.
fn fit_head(head: &str, width: usize) -> String {
    let mut fitted = String::new();
    for segment in head.split(ROW_SEPARATOR) {
        let longer = if fitted.is_empty() {
            segment.to_string()
        } else {
            format!("{fitted}{ROW_SEPARATOR}{segment}")
        };
        if columns(&longer) <= width {
            fitted = longer;
        } else {
            if fitted.is_empty() {
                fitted = truncate_columns(segment, width);
            }
            break;
        }
    }
    fitted
}

/// How the one progress display shows itself (remote-progress-not-fitted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowMode {
    /// One row on standard error, redrawn in place and fitted to the
    /// terminal's width, cleared when the run ends.
    Live,
    /// Plain lines on standard error, never redrawn — where standard error
    /// is no terminal, or one that cannot redraw (`TERM=dumb`).
    Plain,
}

/// Which display a run shows, if any. The caller must have asked for one
/// (`-p`, the interactive-TTY default, or `-v`, whose names it lists); a
/// terminal that can redraw gets the row; anything else plain lines, when
/// the caller takes them (`plain`). (clp-2 residue c kept the redirected
/// stream silent but for blit-core's enumeration heartbeat; the plain lines
/// are now its liveness, the same on every route.)
fn display_mode(requested: bool, plain: bool, can_redraw: bool) -> Option<RowMode> {
    match (requested, can_redraw) {
        (false, _) => None,
        (true, true) => Some(RowMode::Live),
        (true, false) => plain.then_some(RowMode::Plain),
    }
}

/// Whether standard error can show a row redrawn in place: indicatif can
/// draw there (a terminal), and the terminal is not one that cannot move
/// the cursor (`TERM=dumb`).
fn stderr_can_redraw(bar_hidden: bool) -> bool {
    !bar_hidden && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

/// The row's output surface. `ProgressBar` in production; a test
/// substitutes a recorder so the drain loop runs without a terminal.
trait RowOutput: Send + Sync + 'static {
    fn set_message(&self, message: String);
    fn println(&self, line: &str);
    /// The columns the row may take: the terminal's own, read again at
    /// each repaint (remote-progress-not-fitted).
    fn columns(&self) -> usize {
        ROW_COLUMNS
    }
}

/// The columns of standard error's terminal less the spinner's two and the
/// last column — a terminal that wraps on writing it would otherwise take
/// the row to a second line — or [`ROW_COLUMNS`] where it says none.
fn stderr_row_columns() -> usize {
    console::Term::stderr()
        .size_checked()
        .map_or(ROW_COLUMNS, |(_, cols)| {
            usize::from(cols).saturating_sub(SPINNER_COLUMNS + 1)
        })
}

/// The spinner and the space after it, before the row's message.
const SPINNER_COLUMNS: usize = 2;

/// remote-progress-not-fitted: a copy in which nothing has moved for this
/// long, with files still to come, is said to be stalled — once.
const STALL_AFTER: Duration = Duration::from_secs(5);

/// How often a plain line may be written while the copy moves.
const PLAIN_EVERY: Duration = Duration::from_secs(1);

/// The rate and the stall the row shows, measured on the drain loop's own
/// clock from the totals it folds.
struct Pace {
    since: tokio::time::Instant,
    bytes_then: u64,
    moved_at: tokio::time::Instant,
    seen: (u64, u64),
}

impl Pace {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            since: now,
            bytes_then: 0,
            moved_at: now,
            seen: (0, 0),
        }
    }

    /// Measure at `now`: the rate of the last whole second, and whether
    /// the copy stalls — something moved before, files are still to come,
    /// it is not deleting, and nothing has moved for [`STALL_AFTER`].
    fn measure(&mut self, state: &mut LiveRowState, now: tokio::time::Instant) {
        let totals = state.totals;
        let seen = (totals.files, totals.bytes);
        if seen != self.seen {
            self.seen = seen;
            self.moved_at = now;
            if state.stalled {
                // Moving again: the idle seconds' rate is no rate of this.
                state.rate = None;
            }
        }
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed >= Duration::from_secs(1) {
            let moved = totals.bytes.saturating_sub(self.bytes_then);
            state.rate = Some((moved as f64 / elapsed.as_secs_f64()) as u64);
            self.since = now;
            self.bytes_then = totals.bytes;
        }
        state.stalled = totals.started()
            && state.phase == LivePhase::Copying
            && totals.files < totals.manifest_files
            && now.saturating_duration_since(self.moved_at) >= STALL_AFTER;
    }
}

/// What the plain lines last said, so each is written once — a stall, whose
/// line does not change while it lasts, among them: at once when the phase
/// shown changes or a stall begins or ends, and otherwise at most every
/// [`PLAIN_EVERY`] while what it says changes.
#[derive(Default)]
struct PlainSaid {
    line: Option<String>,
    phase: Option<LivePhase>,
    stalled: bool,
    at: Option<tokio::time::Instant>,
}

impl PlainSaid {
    /// The line to write for `state` at `now`, if one is due.
    fn due(&mut self, state: &LiveRowState, now: tokio::time::Instant) -> Option<String> {
        let (line, phase) = plain_line(state);
        if self.line.as_deref() == Some(line.as_str()) {
            return None;
        }
        let turned = self.phase != Some(phase) || self.stalled != state.stalled;
        let waited = self
            .at
            .is_none_or(|at| now.saturating_duration_since(at) >= PLAIN_EVERY);
        if !(turned || waited) {
            return None;
        }
        self.phase = Some(phase);
        self.stalled = state.stalled;
        self.at = Some(now);
        self.line = Some(line.clone());
        Some(line)
    }

    /// The last line, at the end, when it says something not yet said.
    fn last(&mut self, state: &LiveRowState) -> Option<String> {
        let (line, _) = plain_line(state);
        (self.line.as_deref() != Some(line.as_str())).then_some(line)
    }
}

/// The sink the `log` backend routes through while a row is live — a
/// named seam so the CLI half of the redirect wiring is provable
/// without a terminal (the backend half is guarded in `stderr_log`).
/// Backend lines interpolate wire filenames (an unreadable entry's
/// warn), so they are shown as every text for people is
/// (`blit_core::shown`, names-raw-on-terminal): nothing in them reaches the
/// terminal as a control byte.
fn row_line_sink<O: RowOutput>(output: O) -> blit_core::stderr_log::LineSink {
    std::sync::Arc::new(move |line: &str| output.println(&blit_core::shown::text(line)))
}

/// What the writer thread applies to the terminal. One ordered channel
/// carries both kinds so `-v` lines and repaints interleave exactly as
/// produced.
enum RowWrite {
    Message(String),
    Line(String),
}

/// Non-blocking handle the async side holds (cr-clp2-2): terminal I/O
/// — indicatif's internal lock plus the stderr write — lives on the
/// dedicated writer thread, so the drain task and the log-redirect
/// closure only ever perform an unbounded channel send.
#[derive(Clone)]
struct ThreadedRowOutput(std::sync::mpsc::Sender<RowWrite>);

impl RowOutput for ThreadedRowOutput {
    fn set_message(&self, message: String) {
        // A send after the writer exited has nowhere to draw; dropping
        // it is the degraded path, never a panic on shutdown races.
        let _ = self.0.send(RowWrite::Message(message));
    }

    fn println(&self, line: &str) {
        let _ = self.0.send(RowWrite::Line(line.to_string()));
    }

    fn columns(&self) -> usize {
        stderr_row_columns()
    }
}

/// The writer thread's body: apply queued writes until every sender is
/// gone. Generic over the output so the ordering contract is testable
/// on a recorder.
fn row_writer_loop<O: RowOutput>(rx: std::sync::mpsc::Receiver<RowWrite>, output: O) {
    for write in rx {
        match write {
            RowWrite::Message(message) => output.set_message(message),
            RowWrite::Line(line) => output.println(&line),
        }
    }
}

/// The writer thread's whole life (cr-clp2-2 r1): drain, clear, THEN
/// signal — strictly in that order, because `finish()` waits on the
/// signal instead of joining the thread or touching the bar. Extracted
/// so the ordering contract is testable on a recorder.
fn run_row_writer<O: RowOutput>(
    rx: std::sync::mpsc::Receiver<RowWrite>,
    output: O,
    clear: impl FnOnce(),
    done: tokio::sync::oneshot::Sender<()>,
) {
    row_writer_loop(rx, output);
    clear();
    let _ = done.send(());
}

impl RowOutput for ProgressBar {
    fn set_message(&self, message: String) {
        ProgressBar::set_message(self, message);
    }

    fn println(&self, line: &str) {
        ProgressBar::println(self, line);
    }
}

/// Plain lines on standard error (remote-progress-not-fitted): nothing is
/// drawn, every line is written once.
struct PlainStderr;

impl RowOutput for PlainStderr {
    fn set_message(&self, _message: String) {}

    fn println(&self, line: &str) {
        eprintln!("{line}");
    }
}

/// Consume the progress lane into one row until the channel closes.
///
/// Extracted from the spawn so the event → state → repaint decision is
/// testable end to end (feed a channel, assert the rendered row).
/// Events are drained continuously — the pipeline must never wait on
/// the renderer — and folded into one repaint per tick.
#[cfg(test)]
async fn drain_progress_lane(
    rx: mpsc::UnboundedReceiver<ProgressEvent>,
    output: impl RowOutput,
    verbose: bool,
    palette: Palette,
) {
    drain_progress_lane_with(
        rx,
        output,
        verbose,
        palette,
        None,
        None,
        RowMode::Live,
        Counted::Landed,
    )
    .await
}

/// ssc-6: the drainer with the retry-pass label the row shows while an
/// end-of-run retry pass runs (`None` for the main pass). `one_file` is the
/// name a source that is one file is listed and shown under
/// ([`super::one_file_name`]).
async fn drain_progress_lane_with(
    mut rx: mpsc::UnboundedReceiver<ProgressEvent>,
    output: impl RowOutput,
    verbose: bool,
    palette: Palette,
    retry_pass: Option<(u32, u32, usize)>,
    one_file: Option<String>,
    mode: RowMode,
    counted: Counted,
) {
    let mut state = LiveRowState {
        retry_pass,
        counted,
        ..LiveRowState::default()
    };
    let mut pending_repaint = false;
    let mut ticker = interval(ROW_REFRESH);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pace = Pace::new(tokio::time::Instant::now());
    let mut said = PlainSaid::default();
    // Plain lines say nothing before the transfer has said something.
    let mut heard = false;
    loop {
        // Unbiased: the lane is unbounded so a producer never blocks on
        // the renderer regardless of poll order, and fair polling keeps
        // a hot event stream from starving the tick-arm repaint.
        tokio::select! {
            event = rx.recv() => match event {
                Some(event) => {
                    heard = true;
                    // pull-v-single-file-empty-name: a source that is one
                    // file lands under no name; it is listed, and shown on
                    // the row, by its own.
                    let event = match event {
                        ProgressEvent::FileComplete { path, raw } => ProgressEvent::FileComplete {
                            path: super::listed_name(&path, one_file.as_deref()).to_string(),
                            raw,
                        },
                        other => other,
                    };
                    state.apply(&event);
                    if verbose {
                        if let ProgressEvent::FileComplete { path, raw } = &event {
                            // Through the row's handle, never raw
                            // stderr: the line scrolls above the row and
                            // the row is redrawn intact underneath it.
                            // names-raw-on-terminal: as every message shows
                            // a name.
                            output.println(&blit_core::shown::name(path, raw.as_deref()));
                        }
                    }
                    pending_repaint = true;
                }
                None => break,
            },
            _ = ticker.tick() => {
                let now = tokio::time::Instant::now();
                let (rate, stalled) = (state.rate, state.stalled);
                pace.measure(&mut state, now);
                pending_repaint |= state.rate != rate || state.stalled != stalled;
                match mode {
                    RowMode::Live => {
                        if pending_repaint {
                            output.set_message(render_live_row_styled(
                                &state,
                                output.columns(),
                                palette,
                            ));
                        }
                    }
                    RowMode::Plain if heard => {
                        if let Some(line) = said.due(&state, now) {
                            output.println(&line);
                        }
                    }
                    RowMode::Plain => {}
                }
                pending_repaint = false;
            }
        }
    }
    match mode {
        RowMode::Live => {
            if pending_repaint {
                output.set_message(render_live_row_styled(&state, output.columns(), palette));
            }
        }
        RowMode::Plain if heard => {
            if let Some(line) = said.last(&state) {
                output.println(&line);
            }
        }
        RowMode::Plain => {}
    }
}

/// Wait for the consumer to finish draining, bounded by `grace`.
/// Returns false when the grace expired and the consumer was aborted: a
/// blocking enumeration task cannot be aborted (`spawn_blocking`), so a
/// failed session can still hold a sink clone and keep the lane open —
/// the exit path must not hang on the row.
async fn join_drained(consumer: JoinHandle<()>, grace: Duration) -> bool {
    let abort = consumer.abort_handle();
    if tokio::time::timeout(grace, consumer).await.is_err() {
        abort.abort();
        return false;
    }
    true
}

/// The one progress display of every route (remote-progress-not-fitted):
/// the live status row — one `ProgressBar` on stderr — or, where stderr
/// cannot redraw it, plain lines ([`RowMode`]), and the task that drains
/// the transfer's progress lane into it. While the row is alive it is the
/// only writer of transfer-time stderr — anything that must print goes
/// through [`ProgressBar::println`] / `suspend`, never raw `eprintln!`
/// (that is what scrolled the pre-clp spinner off-row). That includes the
/// `log` facade: `_log_redirect` routes every backend line through the
/// same handle for the row's lifetime.
pub(crate) struct LiveProgressRow {
    consumer: JoinHandle<()>,
    writer_done: tokio::sync::oneshot::Receiver<()>,
    _log_redirect: Option<blit_core::stderr_log::LineRedirect>,
}

impl LiveProgressRow {
    /// Build the display and the sink the session reports into, or `None`
    /// when none is shown ([`display_mode`]: `requested`, and `plain` where
    /// standard error cannot redraw a row). `starting` is what the row says
    /// until the first event lands; `one_file` the name a source that is one
    /// file is listed and shown under ([`super::one_file_name`]). A local
    /// session runs both roles in this process, so this ONE sink covers
    /// enumeration, diff, apply, and delete events, and this ONE task
    /// consumes them; a remote route's sink is its own end's.
    pub(crate) fn start(
        requested: bool,
        plain: bool,
        verbose: bool,
        starting: String,
        retry_pass: Option<(u32, u32, usize)>,
        one_file: Option<String>,
        counted: Counted,
    ) -> Option<(RemoteTransferProgress, Self)> {
        if !requested {
            // Probe nothing: constructing a bar on a terminal and
            // dropping it writes to stderr, and a run that asked for no
            // progress must touch stderr exactly as it did before.
            return None;
        }
        // Whether indicatif can draw is a property of the draw target it
        // picks for stderr, so the bar has to exist to answer it. A
        // hidden bar draws nothing on drop.
        let bar = ProgressBar::new_spinner();
        let mode = display_mode(requested, plain, stderr_can_redraw(bar.is_hidden()));
        if mode != Some(RowMode::Live) {
            // Never drawn, and never to draw on its drop.
            bar.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
        match mode {
            None => None,
            Some(RowMode::Plain) => Some(Self::plain(verbose, retry_pass, one_file, counted)),
            Some(RowMode::Live) => Some(Self::live(
                bar, verbose, starting, retry_pass, one_file, counted,
            )),
        }
    }

    /// Plain lines on stderr, through the same writer thread.
    fn plain(
        verbose: bool,
        retry_pass: Option<(u32, u32, usize)>,
        one_file: Option<String>,
        counted: Counted,
    ) -> (RemoteTransferProgress, Self) {
        let (write_tx, write_rx) = std::sync::mpsc::channel::<RowWrite>();
        let (done_tx, writer_done) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || run_row_writer(write_rx, PlainStderr, || {}, done_tx));
        let (tx, rx) = mpsc::unbounded_channel::<ProgressEvent>();
        let consumer = tokio::spawn(drain_progress_lane_with(
            rx,
            ThreadedRowOutput(write_tx),
            verbose,
            Palette::disabled(),
            retry_pass,
            one_file,
            RowMode::Plain,
            counted,
        ));
        (
            RemoteTransferProgress::new(tx),
            Self {
                consumer,
                writer_done,
                _log_redirect: None,
            },
        )
    }

    /// The row, redrawn in place.
    fn live(
        bar: ProgressBar,
        verbose: bool,
        starting: String,
        retry_pass: Option<(u32, u32, usize)>,
        one_file: Option<String>,
        counted: Counted,
    ) -> (RemoteTransferProgress, Self) {
        bar.set_style(
            // `{wide_msg}` truncates the message to the live terminal
            // width on every draw — the row cannot wrap, whatever the
            // renderer produced or however the terminal is resized.
            ProgressStyle::with_template("{spinner} {wide_msg}")
                .unwrap()
                .tick_strings(&["-", "\\", "|", "/"]),
        );
        bar.enable_steady_tick(Duration::from_millis(120));

        // clp-2 residue (a): the `log` backend writes raw stderr, and a
        // library warn (an unreadable source entry, a contained write
        // failure) scrolls the row exactly as the old enumeration line
        // did. Route it through the row for as long as the row lives;
        // the guard restores the raw backend even on the error path.
        // cr-clp2-2: terminal I/O rides a dedicated writer thread; the
        // async side (drain task, log-redirect closure) only performs
        // unbounded channel sends. One channel keeps `-v` lines and
        // repaints in production order.
        let (write_tx, write_rx) = std::sync::mpsc::channel::<RowWrite>();
        let (done_tx, writer_done) = tokio::sync::oneshot::channel::<()>();
        // A plain DETACHED std thread on purpose (cr-clp2-2 r1): the
        // blocking pool is waited on at runtime shutdown, so a wedged
        // terminal write there would hang CLI exit, while a std thread
        // dies with the process. From here on this thread owns ALL bar
        // access — including the final clear — so the async side never
        // takes indicatif's lock again.
        std::thread::spawn({
            let bar = bar.clone();
            move || {
                let clear_bar = bar.clone();
                run_row_writer(write_rx, bar, move || clear_bar.finish_and_clear(), done_tx)
            }
        });
        let threaded = ThreadedRowOutput(write_tx);
        // Until the first event lands the row still says what is running.
        threaded.set_message(truncate_columns(&starting, threaded.columns()));
        let log_redirect = blit_core::stderr_log::redirect_lines(row_line_sink(threaded.clone()));

        let (tx, rx) = mpsc::unbounded_channel::<ProgressEvent>();
        // clp-3: the row owns stderr, so its palette is resolved against
        // stderr. Reaching here already means the bar can draw — a hidden
        // bar returns None above — so the terminal question is settled and
        // `detect` only adds the colour-specific conventions.
        let palette = Palette::for_stderr();
        let consumer = tokio::spawn(drain_progress_lane_with(
            rx,
            threaded,
            verbose,
            palette,
            retry_pass,
            one_file,
            RowMode::Live,
            counted,
        ));

        (
            RemoteTransferProgress::new(tx),
            Self {
                consumer,
                writer_done,
                _log_redirect: Some(log_redirect),
            },
        )
    }

    /// Let the consumer drain, then clear the row so the summary owns
    /// the terminal (the pre-clp `finish_and_clear`, unchanged). The log
    /// redirect is restored when `self` drops here.
    ///
    /// cr-clp2-3: a SUCCESSFUL session has dropped every sink clone, so
    /// the lane provably closes and the consumer ends on its own —
    /// waiting unbounded loses nothing and never discards queued `-v`
    /// lines. The bounded grace + abort exists only for the FAILED
    /// path, where a blocking enumeration task can survive holding a
    /// sink clone that keeps the lane open.
    pub(crate) async fn finish(self, session_succeeded: bool) {
        let Self {
            consumer,
            writer_done,
            _log_redirect: log_redirect,
        } = self;
        drain_for_outcome(consumer, session_succeeded, ROW_DRAIN_GRACE).await;
        // Restore the backend now: its sender must drop for the writer
        // thread to see the channel close.
        drop(log_redirect);
        // The writer applies what is queued, clears the bar, then
        // signals (cr-clp2-2 r1). Bounded wait on the SIGNAL only: no
        // blocking-pool join the runtime would wait for at shutdown,
        // and no bar access from this side — a wedged terminal leaves
        // a detached thread that process exit reaps.
        let _ = tokio::time::timeout(ROW_DRAIN_GRACE, writer_done).await;
    }
}

/// The finish-path drain decision (cr-clp2-3), extracted so the
/// success/failure split is testable: success ⇒ unbounded await of a
/// provably closing lane; failure ⇒ bounded grace + abort.
async fn drain_for_outcome(
    consumer: JoinHandle<()>,
    session_succeeded: bool,
    grace: Duration,
) -> bool {
    if session_succeeded {
        consumer.await.is_ok()
    } else {
        join_drained(consumer, grace).await
    }
}

fn build_local_options(
    ctx: &AppContext,
    args: &TransferArgs,
    mirror: bool,
    move_verb: bool,
) -> Result<LocalMirrorOptions> {
    use blit_core::transfer_session::{LocalCompareMode, LocalMirrorDeleteScope};

    // R58-F7: translate the per-flag CLI args into the unified
    // LocalCompareMode enum. The session then resolves it onto the
    // proper ComparisonMode for the diff_planner. Pre-fix only
    // --checksum was honored; --size-only / --ignore-times /
    // --force were silently dropped.
    //
    // Priority follows the pull-side ordering at
    // pull.rs:538-547: ignore_times > force > size_only >
    // checksum > default. This keeps local and pull behaviorally
    // identical when given the same flag combination.
    //
    // review otp-10b-2 F3: a MOVE maps through the move rule instead
    // (IgnoreTimes, or Checksum when asked) — the local twin of
    // `blit_core::transfers::compare::move_comparison_mode`. Today the
    // non-mirror local path copies unconditionally regardless of the
    // compare mode (probed live at the F3 adjudication), so this is
    // defense-in-depth; it becomes load-bearing at otp-11, when local
    // transfers ride the session and its diff WOULD skip a same-size
    // same-mtime changed file — which move's source-delete then turns
    // into data loss. Pinned by
    // `local_move_lands_source_bytes_over_same_size_same_mtime_destination`.
    // The metadata flags are rejected on move upstream (R54-F2 gates).
    let compare_mode = if move_verb {
        if args.checksum {
            LocalCompareMode::Checksum
        } else {
            LocalCompareMode::IgnoreTimes
        }
    } else if args.ignore_times {
        LocalCompareMode::IgnoreTimes
    } else if args.force {
        LocalCompareMode::Force
    } else if args.size_only {
        LocalCompareMode::SizeOnly
    } else if args.checksum {
        LocalCompareMode::Checksum
    } else {
        LocalCompareMode::SizeMtime
    };

    // R58-F6: --delete-scope is now plumbed through to local
    // mirror. The CLI exposes `subset` (default — filter scope)
    // and `all`. Pre-fix LocalMirrorOptions had no field for
    // this and apply_mirror_deletions always operated through
    // the user's filter, then failed with ENOTEMPTY on dirs
    // containing excluded contents.
    let delete_scope = if args.delete_scope_all() {
        LocalMirrorDeleteScope::All
    } else {
        LocalMirrorDeleteScope::FilteredSubset
    };

    let mut options = LocalMirrorOptions {
        mirror,
        dry_run: args.dry_run,
        verbose: args.verbose,
        progress: args.effective_progress(),
        perf_history: ctx.perf_history_enabled,
        checksum: args.checksum,
        ignore_existing: args.ignore_existing,
        drop_windows_metadata: args.drop_windows_metadata,
        compare_mode,
        delete_scope,
        resume: args.resume,
        null_sink: args.null,
        // 0 (the default, and what every real run uses) discovers the
        // comparison concurrency at runtime. Non-zero comes only from the
        // hidden diagnostic pin.
        checkers: args.checkers,
        // local-move-loses-uncarried: a move removes what this session
        // sent, by the account its source end keeps of it.
        source_removed_after: move_verb,
        filter: super::build_filter(args)?,
        // TRANSFER_RULINGS T2: the claims are the run's — every pass of
        // this command meets those its earlier passes made.
        claims: Some(run_claims()),
        // TRANSFER_RULINGS T2 (a later retry): what the run this one retries
        // left of each retried entry's place, for the destination to obey.
        retry_places: args.retry_places.clone(),
        // LIST_JOBS "Running": a list's job gives the session its entries as
        // the manifest.
        selection: selection_of(args)?,
        ..LocalMirrorOptions::default()
    };
    if let Some(workers) = args.workers {
        options.workers = workers.max(1);
        options.debug_mode = true;
    }
    Ok(options)
}

/// LIST_JOBS "Running": the entries of the job's selection, as the session
/// takes them — none for a command with no list.
fn selection_of(
    args: &TransferArgs,
) -> Result<Option<std::sync::Arc<Vec<blit_core::list_jobs::RunEntry>>>> {
    let Some(selection) = &args.selection else {
        return Ok(None);
    };
    // LIST_JOBS "Running": a retry — a pass of this run, or `blit jobs
    // retry` — sends exactly the files that failed (one file of a listed
    // folder, not the folder), as a retry is made: its list of exact paths
    // replaces the selection, as it replaces any list it retries from.
    if args.retry_only.is_some() || args.retry_only_raw.is_some() {
        return Ok(None);
    }
    let entries = selection
        .run_entries()
        .map_err(|refused| eyre::eyre!("{refused}"))?;
    Ok(Some(std::sync::Arc::new(entries)))
}

/// TRANSFER_RULINGS T2: the claims of the one run this process is — its main
/// pass and the retry passes after it share them, so a name that failed for
/// another reason is not then written over the file another name won.
fn run_claims() -> std::sync::Arc<blit_core::claims::DestinationClaims> {
    static RUN: std::sync::OnceLock<std::sync::Arc<blit_core::claims::DestinationClaims>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(RUN.get_or_init(Default::default))
}

/// Threshold below which the `• Throughput / Workers used` line is noise:
/// short transfers (startup-dominated) or single-file copies produce
/// misleading numbers (e.g. "184 B/s" on an NVMe). Keep it for bulk
/// transfers where it's meaningful.
const THROUGHPUT_LINE_MIN_BYTES: u64 = 1024 * 1024; // 1 MiB

/// The presentation-only inputs of the end-of-run summary block, grouped
/// so [`summary_lines`] is a pure function of one value a test can hold
/// rather than of a flag list only the print site can assemble.
#[derive(Clone, Copy, Debug)]
struct SummaryOptions {
    mirror: bool,
    dry_run: bool,
    null_sink: bool,
    verbose: bool,
    debug_mode: bool,
    workers: usize,
}

impl SummaryOptions {
    /// Every other field of `LocalMirrorOptions` decides what the session
    /// DOES, not what the summary says, so it is not carried here.
    fn from_local(mirror: bool, options: &LocalMirrorOptions) -> Self {
        Self {
            mirror,
            dry_run: options.dry_run,
            null_sink: options.null_sink,
            verbose: options.verbose,
            debug_mode: options.debug_mode,
            workers: options.workers,
        }
    }
}

/// clp-3b: the summary is the output that SURVIVES. The live row is
/// repainted several times a second and then cleared; the `-v` lines
/// scroll away. This block is what an operator is still looking at when
/// the command is done, and it was the one thing clp-3 left plain —
/// colour spent on the transient and withheld from the permanent.
/// The palette is resolved against stdout, which is where it prints.
fn print_summary(options: SummaryOptions, summary: &LocalMirrorSummary, elapsed: Duration) {
    let palette = Palette::for_stdout();
    for line in summary_lines(options, summary, elapsed, palette) {
        outln!("{line}");
    }
}

/// Every line of the summary block, in print order, already painted.
///
/// Pure inputs → strings so each line's palette ROLE is observable without
/// a terminal (review clp-3 F1): while the roles were bound inline at the
/// `println!` sites, any of them could be swapped — or the palette dropped
/// entirely — with the whole suite still green. The print site prints;
/// every decision about content and colour is here.
fn summary_lines(
    options: SummaryOptions,
    summary: &LocalMirrorSummary,
    elapsed: Duration,
    palette: Palette,
) -> Vec<String> {
    let mut lines = outcome_lines(options, summary, elapsed, palette);
    // pfc-6, appended after the outcome block rather than inside it: a run
    // whose only work was an in-place attribute repair copies nothing and
    // classifies up-to-date, and that outcome renders one line and stops.
    // ls-0: phrased as a sibling of the "• Copied:" line and explicitly
    // "separate files", because the owner's reading of the old output
    // was that a byte total and "no bytes re-sent" contradicted each
    // other. They never did — the two sets are disjoint — but nothing
    // on screen said so.
    if summary.files_repaired > 0 {
        // clp-3b: cyan, not the copied-count colour. Repair is a
        // different KIND of result from a copy — work done that moved no
        // bytes — and the owner's original complaint was precisely that
        // these two populations read as one thing.
        lines.push(palette.paint(
            Role::Repaired,
            &format!(
                "• Repaired: {} separate file(s) — metadata only, no bytes re-sent",
                summary.files_repaired
            ),
        ));
    }
    lines
}

/// The outcome half of the block: one line for a run that moved nothing,
/// the header plus counters for one that did.
fn outcome_lines(
    options: SummaryOptions,
    summary: &LocalMirrorSummary,
    elapsed: Duration,
    palette: Palette,
) -> Vec<String> {
    let operation = if options.mirror { "Mirror" } else { "Copy" };
    let suffix = if options.dry_run {
        " (dry run)"
    } else if options.null_sink {
        " (null sink — writes discarded)"
    } else {
        ""
    };
    let duration = if summary.duration.is_zero() {
        elapsed
    } else {
        summary.duration
    };

    // Distinguish the three legitimate zero-files cases from the normal
    // "transferred N files" case. Previously all four printed identically,
    // which masked two classes of bugs (rsync-semantics, single-file noop).
    match summary.outcome {
        TransferOutcome::UpToDate => {
            // The single most-seen line in the product: a converged mirror
            // prints this and nothing else.
            return vec![palette.paint(
                Role::Outcome,
                &format!(
                    "Up to date: {} files examined, 0 changed{} (in {:.2?})",
                    summary.scanned_files, suffix, duration
                ),
            )];
        }
        TransferOutcome::SourceEmpty => {
            return vec![palette.paint(
                Role::Outcome,
                &format!(
                    "Source is empty: 0 files copied{} (in {:.2?})",
                    suffix, duration
                ),
            )];
        }
        TransferOutcome::Transferred => {}
    }

    // ls-0: the header carries the DURATION only. It used to read
    // "<op> complete: N files, B in T" directly above "Repaired metadata on
    // M file(s) — no bytes re-sent", which the owner read as
    // self-contradictory: two DISJOINT populations printed as if they were
    // one. Copied and repaired files share no members (a repaired file is
    // never planned and never copied — `local_session.rs` pins that), so
    // each gets its own line and the header commits to neither count.
    let mut lines = vec![
        palette.paint(
            Role::Outcome,
            &format!("{}{} complete in {:.2?}", operation, suffix, duration),
        ),
        palette.paint(
            Role::Count,
            &format!(
                "• Copied: {} file(s), {}",
                summary.copied_files,
                format_bytes(summary.total_bytes)
            ),
        ),
    ];

    // TREE_FIDELITY D9 (slice 3): the directories made, beside the files
    // copied — the same count in a dry run, of those it would make.
    if summary.directories_made > 0 {
        lines.push(palette.paint(
            Role::Count,
            &format!("• Directories made: {}", summary.directories_made),
        ));
    }
    // TREE_FIDELITY D9 (slice 5): and the links made.
    if summary.links_made > 0 {
        lines.push(palette.paint(
            Role::Count,
            &format!("• Links made: {}", summary.links_made),
        ));
    }

    if summary.deleted_files > 0 || summary.deleted_dirs > 0 {
        // Orange, matching the row's deleting phase — the same work, named
        // the same colour whether it is happening or finished.
        lines.push(palette.paint(
            Role::PhaseDeleting,
            &format!(
                "• Deleted: {} file(s), {} dir(s)",
                summary.deleted_files, summary.deleted_dirs
            ),
        ));
    }

    // Suppress throughput/workers noise on small transfers where startup
    // dominates wall time and the numbers are meaningless. Keep it for
    // bulk transfers where it's actually informative.
    let show_throughput = options.verbose
        || summary.total_bytes >= THROUGHPUT_LINE_MIN_BYTES
        || summary.copied_files > 1;
    if show_throughput {
        let throughput = if duration.as_secs_f64() > 0.0 {
            summary.total_bytes as f64 / duration.as_secs_f64()
        } else {
            0.0
        };
        // ls-0: this rate is COPIED BYTES over TOTAL wall time, so scanning,
        // comparing and metadata repair all sit in the divisor while
        // contributing no bytes. On the owner's field run it printed
        // "1.11 MiB/s" for a transfer whose actual copy window was a small
        // fraction of the 355 s — the number was not wrong, it was
        // unlabelled. It now states what it averages over instead of
        // implying a copy rate.
        // Muted: this and the worker count are CONTEXT, not result. Dimming
        // them is what makes the counts above legible at a glance — the
        // summary earns emphasis by having quiet neighbours, not by shouting.
        lines.push(palette.paint(
            Role::Muted,
            &format!(
                "• Average: {} over the whole run (includes scan and compare)",
                format_bps(throughput as u64)
            ),
        ));
        // review otp-11b B4: print the EFFECTIVE apply-worker count, not the
        // options default (num_cpus). ls-4 raised the normal-run value from
        // 1 to `DEFAULT_SINK_WORKERS`; this line must track the constant
        // rather than restate a literal, or it goes back to reporting a
        // number the session did not use — which is the exact defect B4
        // caught in the first place.
        lines.push(palette.paint(
            Role::Muted,
            &format!(
                "• Workers used: {}",
                if options.debug_mode {
                    options.workers
                } else {
                    blit_core::transfer_session::DEFAULT_SINK_WORKERS
                }
            ),
        ));
    }
    if options.debug_mode {
        lines.push(palette.paint(
            Role::Muted,
            &format!(
                "• Debug limiter active – worker cap {} worker(s)",
                options.workers
            ),
        ));
    }

    // clp-3b: the `-v` planner lines are context in exactly the sense
    // `• Average:` and `• Workers used:` are — they describe HOW the work was
    // shaped, not what the run achieved — so they mute with them. Missed on
    // the first pass because they sit behind `verbose` and the sample run
    // used to check the summary did not pass `-v`; the owner's screenshot
    // showed them still white among muted neighbours.
    if options.verbose {
        lines.push(palette.paint(
            Role::Muted,
            &format!(
                "• Planned {} file(s), total bytes {}",
                summary.planned_files,
                format_bytes(summary.total_bytes)
            ),
        ));
        if summary.tar_shard_tasks > 0 || summary.raw_bundle_tasks > 0 || summary.large_tasks > 0 {
            lines.push(palette.paint(
                Role::Muted,
                &format!(
                    "• Planner mix: {} tar shard(s) [{} file(s), {}], {} bundle(s) [{} file(s), {}], {} large task(s) [{}]",
                    summary.tar_shard_tasks,
                    summary.tar_shard_files,
                    format_bytes(summary.tar_shard_bytes),
                    summary.raw_bundle_tasks,
                    summary.raw_bundle_files,
                    format_bytes(summary.raw_bundle_bytes),
                    summary.large_tasks,
                    format_bytes(summary.large_bytes),
                ),
            ));
        }
    }
    lines
}

/// The `--json` document's `outcome`. TRANSFER_RULINGS T2 (a later retry): a
/// retry with `nothing_left` to send sent nothing, and its source was never
/// said to be empty.
fn outcome_word(outcome: &TransferOutcome, nothing_left: bool) -> &'static str {
    match outcome {
        _ if nothing_left => "nothing_to_send",
        TransferOutcome::Transferred => "transferred",
        TransferOutcome::UpToDate => "up_to_date",
        TransferOutcome::SourceEmpty => "source_empty",
    }
}

#[allow(clippy::too_many_arguments)]
fn print_summary_json(
    mirror: bool,
    summary: &LocalMirrorSummary,
    elapsed: Duration,
    src: &Path,
    dst: &Path,
    unretried: u64,
    move_fields: Option<&serde_json::Map<String, serde_json::Value>>,
    nothing_left: bool,
    list_and_job: Option<&serde_json::Value>,
) {
    use serde_json::json;
    let duration = if summary.duration.is_zero() {
        elapsed
    } else {
        summary.duration
    };
    let outcome = outcome_word(&summary.outcome, nothing_left);
    // pfc-5: the machine half of the human failure block, in the one shape
    // every route emits. The process still exits with the partial-failure
    // status, so a consumer that only checks the status is not misled by a
    // document that otherwise looks like a clean run.
    let output = json!({
        "operation": if mirror { "mirror" } else { "copy" },
        "not_carried": super::not_carried::not_carried_json(super::not_carried::NotCarried::of(
            &summary.not_carried,
            &summary.not_carried_named,
            summary.not_carried_named_truncated,
        )),
        "source": src.to_string_lossy(),
        "destination": dst.to_string_lossy(),
        "files_transferred": summary.copied_files,
        "files_examined": summary.scanned_files,
        "directories_made": summary.directories_made,
        "links_made": summary.links_made,
        "total_bytes": summary.total_bytes,
        "deleted_files": summary.deleted_files,
        "deleted_dirs": summary.deleted_dirs,
        "duration_ms": duration.as_millis() as u64,
        "dry_run": summary.dry_run,
        "outcome": outcome,
        "files_failed": summary.files_failed,
        "failures": crate::transfers::failures::failures_json(&summary.failures),
        "clashes": crate::transfers::failures::clashes_json(&summary.clashes, summary.clashes_truncated),
        "files_not_retried": unretried,
        "files_repaired": summary.files_repaired,
    });
    let mut output = super::left_at_source::with_move_fields(output, move_fields);
    // LIST_JOBS "Running": a list's job says what became of its entries.
    if let (Some(selection), Some(document)) = (&summary.selection, output.as_object_mut()) {
        document.insert("selection".into(), selection_json(selection));
    }
    // LIST_JOBS rule 11: and, run by `--now`, what the list became and the
    // job it was saved as — one document, never two.
    crate::list_command::into_the_runs_document(&mut output, list_and_job);
    outln!("{}", serde_json::to_string_pretty(&output).unwrap());
}

/// Review clp-3 F1: the summary block's colour roles, pinned on the exact
/// bytes [`summary_lines`] returns. Before the extraction the roles were
/// bound inline at ten `println!` sites, where nothing could observe them —
/// any role could be swapped for any other, and the whole palette could be
/// dropped, with the suite still green.
#[cfg(test)]
mod summary_tests {
    use super::*;

    /// TRANSFER_RULINGS T2 (a later retry): `--json` says a retry with
    /// nothing left to send sent nothing — never that its source is empty.
    #[test]
    fn a_retry_with_nothing_left_to_send_is_not_said_to_have_an_empty_source() {
        assert_eq!(
            outcome_word(&TransferOutcome::SourceEmpty, true),
            "nothing_to_send"
        );
        assert_eq!(
            outcome_word(&TransferOutcome::SourceEmpty, false),
            "source_empty"
        );
        assert_eq!(
            outcome_word(&TransferOutcome::Transferred, false),
            "transferred"
        );
    }
    use crate::style::ColorDepth;
    use blit_core::transfer_session::DEFAULT_SINK_WORKERS;

    /// Dracula as the terminal receives it. Spelled out literally rather
    /// than obtained from `Palette`, so a palette edit cannot rewrite the
    /// expectation it is supposed to be checked against.
    const GREEN: &str = "\u{1b}[38;2;80;250;123m";
    const CYAN: &str = "\u{1b}[38;2;139;233;253m";
    const ORANGE: &str = "\u{1b}[38;2;255;184;108m";
    const COMMENT: &str = "\u{1b}[38;2;98;114;164m";
    const RED: &str = "\u{1b}[38;2;255;85;85m";
    const RESET: &str = "\u{1b}[0m";

    /// The `elapsed` every case below passes. Distinct from the durations
    /// the summaries carry, so a case that reads the wrong one shows it.
    const ELAPSED: Duration = Duration::from_secs(3);

    fn strip_sgr(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                out.push(ch);
                continue;
            }
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
        }
        out
    }

    /// A plain copy: no mirror, no deletes, no `-v`, no diagnostic pin.
    fn quiet_options() -> SummaryOptions {
        SummaryOptions {
            mirror: false,
            dry_run: false,
            null_sink: false,
            verbose: false,
            debug_mode: false,
            workers: 8,
        }
    }

    /// A mirror that reaches every optional line in one run.
    fn loud_options() -> SummaryOptions {
        SummaryOptions {
            mirror: true,
            dry_run: false,
            null_sink: false,
            verbose: true,
            debug_mode: true,
            workers: 3,
        }
    }

    fn loud_summary() -> LocalMirrorSummary {
        LocalMirrorSummary {
            planned_files: 12,
            copied_files: 9,
            total_bytes: 4 * 1024 * 1024,
            scanned_files: 40,
            deleted_files: 3,
            deleted_dirs: 2,
            duration: Duration::from_secs(2),
            tar_shard_tasks: 2,
            tar_shard_files: 7,
            tar_shard_bytes: 2048,
            raw_bundle_tasks: 1,
            raw_bundle_files: 2,
            raw_bundle_bytes: 1024,
            large_tasks: 1,
            large_bytes: 3 * 1024 * 1024,
            outcome: TransferOutcome::Transferred,
            files_repaired: 5,
            ..Default::default()
        }
    }

    fn quiet_summary() -> LocalMirrorSummary {
        LocalMirrorSummary {
            planned_files: 2,
            copied_files: 2,
            total_bytes: 1024,
            scanned_files: 5,
            duration: Duration::from_millis(1500),
            outcome: TransferOutcome::Transferred,
            ..Default::default()
        }
    }

    fn plain(options: SummaryOptions, summary: &LocalMirrorSummary) -> Vec<String> {
        summary_lines(options, summary, ELAPSED, Palette::disabled())
    }

    fn painted(options: SummaryOptions, summary: &LocalMirrorSummary) -> Vec<String> {
        summary_lines(
            options,
            summary,
            ELAPSED,
            Palette::with_depth(ColorDepth::TrueColor),
        )
    }

    /// The refactor's own guard: the production bytes are the pre-extraction
    /// strings, spelled out here rather than recomputed from the code under
    /// test. Every optional line is present in the loud case.
    #[test]
    fn the_plain_summary_text_is_unchanged() {
        assert_eq!(
            plain(loud_options(), &loud_summary()),
            vec![
                "Mirror complete in 2.00s",
                "• Copied: 9 file(s), 4.00 MiB",
                "• Deleted: 3 file(s), 2 dir(s)",
                "• Average: 2.00 MiB/s over the whole run (includes scan and compare)",
                "• Workers used: 3",
                "• Debug limiter active – worker cap 3 worker(s)",
                "• Planned 12 file(s), total bytes 4.00 MiB",
                "• Planner mix: 2 tar shard(s) [7 file(s), 2.00 KiB], 1 bundle(s) [2 file(s), 1.00 KiB], 1 large task(s) [3.00 MiB]",
                "• Repaired: 5 separate file(s) — metadata only, no bytes re-sent",
            ]
        );
        assert_eq!(
            plain(quiet_options(), &quiet_summary()),
            vec![
                "Copy complete in 1.50s".to_string(),
                "• Copied: 2 file(s), 1.00 KiB".to_string(),
                "• Average: 682 B/s over the whole run (includes scan and compare)".to_string(),
                format!("• Workers used: {DEFAULT_SINK_WORKERS}"),
            ]
        );
    }

    /// The three outcomes and the two run-mode suffixes, plus the
    /// `elapsed` fallback a session that reported no duration of its own
    /// takes.
    #[test]
    fn the_zero_file_outcomes_and_the_suffixes_are_unchanged() {
        let mut options = quiet_options();
        options.dry_run = true;
        let summary = LocalMirrorSummary {
            scanned_files: 40,
            duration: Duration::from_secs(2),
            outcome: TransferOutcome::UpToDate,
            ..Default::default()
        };
        assert_eq!(
            plain(options, &summary),
            vec!["Up to date: 40 files examined, 0 changed (dry run) (in 2.00s)"]
        );

        let mut options = quiet_options();
        options.null_sink = true;
        let summary = LocalMirrorSummary {
            outcome: TransferOutcome::SourceEmpty,
            ..Default::default()
        };
        // Zero carried duration: the block falls back to the caller's
        // measured `elapsed`.
        assert_eq!(
            plain(options, &summary),
            vec!["Source is empty: 0 files copied (null sink — writes discarded) (in 3.00s)"]
        );
    }

    /// The load-bearing guard: every role binding in the block, as bytes.
    /// A role swapped for another role, or a line that stopped going
    /// through the palette at all, changes this vector.
    #[test]
    fn every_summary_line_binds_its_own_role() {
        assert_eq!(
            painted(loud_options(), &loud_summary()),
            vec![
                // Outcome — green, the same colour the copy phase uses.
                format!("{GREEN}Mirror complete in 2.00s{RESET}"),
                // Count — the one role that deliberately paints nothing.
                "• Copied: 9 file(s), 4.00 MiB".to_string(),
                // PhaseDeleting — orange, matching the live row's delete pass.
                format!("{ORANGE}• Deleted: 3 file(s), 2 dir(s){RESET}"),
                // Muted — advisory context, four lines of it.
                format!(
                    "{COMMENT}• Average: 2.00 MiB/s over the whole run (includes scan and compare){RESET}"
                ),
                format!("{COMMENT}• Workers used: 3{RESET}"),
                format!("{COMMENT}• Debug limiter active – worker cap 3 worker(s){RESET}"),
                format!("{COMMENT}• Planned 12 file(s), total bytes 4.00 MiB{RESET}"),
                format!(
                    "{COMMENT}• Planner mix: 2 tar shard(s) [7 file(s), 2.00 KiB], 1 bundle(s) [2 file(s), 1.00 KiB], 1 large task(s) [3.00 MiB]{RESET}"
                ),
                // Repaired — cyan, a different KIND of result from a copy.
                format!("{CYAN}• Repaired: 5 separate file(s) — metadata only, no bytes re-sent{RESET}"),
            ]
        );
    }

    /// Both zero-file outcomes are the same green as a finished transfer:
    /// "nothing to do" is a clean result, not a warning.
    #[test]
    fn both_zero_file_outcomes_are_outcome_green() {
        let up_to_date = LocalMirrorSummary {
            scanned_files: 40,
            duration: Duration::from_secs(2),
            outcome: TransferOutcome::UpToDate,
            ..Default::default()
        };
        assert_eq!(
            painted(quiet_options(), &up_to_date),
            vec![format!(
                "{GREEN}Up to date: 40 files examined, 0 changed (in 2.00s){RESET}"
            )]
        );
        let source_empty = LocalMirrorSummary {
            duration: Duration::from_secs(2),
            outcome: TransferOutcome::SourceEmpty,
            ..Default::default()
        };
        assert_eq!(
            painted(quiet_options(), &source_empty),
            vec![format!(
                "{GREEN}Source is empty: 0 files copied (in 2.00s){RESET}"
            )]
        );
    }

    /// The repaired line reaches the block from the zero-file outcomes too
    /// — a run whose only work was an in-place attribute repair copies
    /// nothing and classifies up-to-date (pfc-6).
    #[test]
    fn a_repair_only_run_still_reports_the_repair() {
        let summary = LocalMirrorSummary {
            scanned_files: 40,
            duration: Duration::from_secs(2),
            outcome: TransferOutcome::UpToDate,
            files_repaired: 4,
            ..Default::default()
        };
        assert_eq!(
            painted(quiet_options(), &summary),
            vec![
                format!("{GREEN}Up to date: 40 files examined, 0 changed (in 2.00s){RESET}"),
                format!(
                    "{CYAN}• Repaired: 4 separate file(s) — metadata only, no bytes re-sent{RESET}"
                ),
            ]
        );
    }

    /// The palette's one semantic invariant, asserted where it is spent:
    /// an expected destructive pass must not look like an error.
    #[test]
    fn the_deleted_line_is_never_failure_red() {
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let deleted = summary_lines(
                loud_options(),
                &loud_summary(),
                ELAPSED,
                Palette::with_depth(depth),
            )
            .into_iter()
            .find(|line| strip_sgr(line).starts_with("• Deleted:"))
            .expect("a mirror that deleted reports it");
            assert!(
                !deleted.contains(RED)
                    && !deleted.contains("\u{1b}[38;5;203m")
                    && deleted.contains('\u{1b}'),
                "{depth:?}: the delete line must be coloured, and not red: {deleted:?}"
            );
        }
    }

    /// Colour is purely additive: strip the SGR sequences and every line is
    /// byte-identical to the plain form, at both depths.
    #[test]
    fn colour_never_changes_the_summary_text() {
        let cases = [
            (loud_options(), loud_summary()),
            (quiet_options(), quiet_summary()),
        ];
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let palette = Palette::with_depth(depth);
            for (options, summary) in &cases {
                let expected = plain(*options, summary);
                let styled = summary_lines(*options, summary, ELAPSED, palette);
                assert_ne!(styled, expected, "{depth:?}: nothing was coloured at all");
                let stripped: Vec<String> = styled.iter().map(|line| strip_sgr(line)).collect();
                assert_eq!(stripped, expected, "{depth:?}: colour changed the text");
            }
        }
    }

    /// A disabled palette emits no escapes anywhere, so piped output and
    /// every pre-clp-3 expectation are byte-identical.
    #[test]
    fn a_disabled_palette_emits_no_escapes() {
        for line in plain(loud_options(), &loud_summary()) {
            assert!(!line.contains('\u{1b}'), "{line:?}");
        }
    }
}

#[cfg(test)]
mod live_row_tests {
    use super::*;
    use crate::style::ColorDepth;

    fn fold(events: &[ProgressEvent]) -> LiveRowState {
        let mut state = LiveRowState::default();
        for event in events {
            state.apply(event);
        }
        state
    }

    /// Remove SGR sequences. Only used by the clp-3 guards below.
    fn strip_sgr(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                out.push(ch);
                continue;
            }
            // ESC [ ... m
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
        }
        out
    }

    /// clp-3, the load-bearing guard: colour must be PURELY additive.
    ///
    /// Strip the SGR sequences back off a coloured row and the bytes must
    /// equal the plain row exactly, across every phase and a range of
    /// widths including ones that force head truncation and drop the file
    /// segment. This is what proves styling cannot disturb the width
    /// arithmetic — the specific hazard of colouring before layout — and it
    /// fails for any mis-split of the head, not just for a wrong colour.
    #[test]
    fn styling_never_changes_the_visible_row() {
        let states = [
            fold(&[ProgressEvent::Enumerated { files: 900 }]),
            fold(&[
                ProgressEvent::Enumerated { files: 900 },
                ProgressEvent::ManifestBatch {
                    files: 12,
                    bytes: 4096,
                },
            ]),
            fold(&[
                ProgressEvent::ManifestBatch {
                    files: 12,
                    bytes: 4096,
                },
                ProgressEvent::Payload {
                    files: 3,
                    bytes: 900,
                },
                ProgressEvent::FileComplete {
                    path: "deep/nested/directory/name/payload.bin".to_string(),
                    raw: None,
                },
            ]),
            fold(&[
                ProgressEvent::DiffComplete,
                ProgressEvent::Enumerated { files: 40 },
            ]),
            fold(&[ProgressEvent::DeleteBegin]),
        ];
        for depth in [ColorDepth::TrueColor, ColorDepth::Ansi256] {
            let palette = Palette::with_depth(depth);
            for state in &states {
                for width in [0usize, 1, 8, 20, 40, 80, 200] {
                    let plain = render_live_row(state, width);
                    let styled = render_live_row_styled(state, width, palette);
                    assert_eq!(
                        strip_sgr(&styled),
                        plain,
                        "{depth:?} at width {width}: colour changed the visible row"
                    );
                }
            }
        }
    }

    /// A disabled palette must emit no escapes at all, so piped output and
    /// every pre-clp-3 expectation are byte-identical.
    #[test]
    fn a_disabled_palette_emits_no_escapes() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 4,
                bytes: 10,
            },
            ProgressEvent::FileComplete {
                path: "a/b.txt".to_string(),
                raw: None,
            },
        ]);
        let row = render_live_row_styled(&state, 80, Palette::disabled());
        assert!(!row.contains('\u{1b}'), "{row}");
        assert_eq!(row, render_live_row(&state, 80));
    }

    /// The phase word carries the colour, and each phase carries its own.
    /// Asserted on the actual rendered row, not on the palette helper.
    #[test]
    fn each_phase_colours_its_own_word() {
        let palette = Palette::with_depth(ColorDepth::TrueColor);
        let copying = render_live_row_styled(
            &fold(&[
                ProgressEvent::ManifestBatch {
                    files: 4,
                    bytes: 10,
                },
                // A Payload is what moves the phase to Copying; a manifest
                // batch alone still renders the comparing row.
                ProgressEvent::Payload {
                    files: 1,
                    bytes: 10,
                },
            ]),
            80,
            palette,
        );
        assert!(
            copying.starts_with("\u{1b}[38;2;80;250;123mcopying\u{1b}[0m"),
            "copying must lead with Dracula green: {copying:?}"
        );

        let comparing = render_live_row_styled(
            &fold(&[ProgressEvent::ManifestBatch {
                files: 4,
                bytes: 10,
            }]),
            80,
            palette,
        );
        assert!(
            comparing.starts_with("\u{1b}[38;2;139;233;253mcomparing\u{1b}[0m"),
            "comparing must lead with Dracula cyan: {comparing:?}"
        );

        let deleting = render_live_row_styled(&fold(&[ProgressEvent::DeleteBegin]), 80, palette);
        assert!(
            deleting.starts_with("\u{1b}[38;2;255;184;108mdeleting\u{1b}[0m"),
            "deleting must lead with Dracula orange, not red: {deleting:?}"
        );

        let enumerating = render_live_row_styled(
            &fold(&[ProgressEvent::Enumerated { files: 5 }]),
            80,
            palette,
        );
        assert!(
            enumerating.starts_with("\u{1b}[38;2;189;147;249menumerating\u{1b}[0m"),
            "enumerating must lead with Dracula purple: {enumerating:?}"
        );
    }

    /// Before the diff has decided anything, the row reports the source
    /// walk — the count that used to arrive as a raw stderr line.
    #[test]
    fn enumerating_row_reports_the_walk_count() {
        let state = fold(&[
            ProgressEvent::Enumerated { files: 900 },
            ProgressEvent::Enumerated { files: 100 },
        ]);
        assert_eq!(state.phase, LivePhase::Enumerating);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "enumerating • 1000 files found"
        );
    }

    /// Once the destination diff reports needed files, the row shows the
    /// walk count and the transfer denominator side by side — the walk
    /// lane must not inflate the denominator.
    #[test]
    fn comparing_row_reports_walk_and_needed_counts() {
        let state = fold(&[
            ProgressEvent::Enumerated { files: 1000 },
            ProgressEvent::ManifestBatch {
                files: 12,
                bytes: 4096,
            },
        ]);
        assert_eq!(state.phase, LivePhase::Comparing);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "comparing • 1000 files found • 12 to copy"
        );
    }

    /// The copy row: files completed over files needed, plus bytes
    /// written. Bytes ride `Payload` only (the w6-1 contract), so the
    /// pair below counts one file and its bytes exactly once.
    /// (clp-2 adapted the expected string: the row now ends with the
    /// current-file segment, here the most recent completion.)
    /// ssc-6: while an end-of-run retry pass runs, the copy row's phase word
    /// says so — which pass, of how many, over how many files — and keeps
    /// the copy phase's colour.
    #[test]
    fn a_retry_pass_relabels_the_copy_row() {
        let mut state = fold(&[
            ProgressEvent::Enumerated { files: 1 },
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 512,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 512,
            },
        ]);
        state.retry_pass = Some((2, 3, 4));
        let row = render_live_row(&state, 120);
        assert!(
            row.starts_with("retrying 4 file(s) (pass 2 of 3) • 0/1 files • "),
            "{row}"
        );
        let palette = Palette::with_depth(ColorDepth::TrueColor);
        let styled = render_live_row_styled(&state, 120, palette);
        assert!(
            styled.starts_with(
                &palette.paint(Role::PhaseCopying, "retrying 4 file(s) (pass 2 of 3)")
            ),
            "the retry word carries the copy phase colour: {styled:?}"
        );
        state.retry_pass = None;
        assert!(render_live_row(&state, 120).starts_with("copying • 0/1 files"));
    }

    #[test]
    fn copying_row_reports_completed_of_needed_and_bytes() {
        let state = fold(&[
            ProgressEvent::Enumerated { files: 3 },
            ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 2048,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 1024,
            },
            ProgressEvent::FileComplete {
                path: "a.txt".into(),
                raw: None,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 1024,
            },
            ProgressEvent::FileComplete {
                path: "b.txt".into(),
                raw: None,
            },
        ]);
        assert_eq!(state.phase, LivePhase::Copying);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "copying • 2/2 files • 2.00 KiB • b.txt"
        );
    }

    /// pfc-2 (D-2026-07-30-1): a file whose write failed is contained
    /// and never reports a completion, while its bytes were already
    /// reported. The row shows the honest completed count — and, since
    /// clp-2, the last file that did complete (the expected string grew
    /// that segment; the counts are unchanged).
    #[test]
    fn contained_file_failure_is_not_counted_complete() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 200,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 100,
            },
            ProgressEvent::FileComplete {
                path: "ok.txt".into(),
                raw: None,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 100,
            },
        ]);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "copying • 1/2 files • 200 B • ok.txt"
        );
    }

    /// The phase never regresses: a local session interleaves the source
    /// walk with the destination's diff and applies, so enumeration
    /// events keep arriving after the first byte lands.
    #[test]
    fn phase_never_moves_backwards() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 10,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            },
            ProgressEvent::FileComplete {
                path: "a.txt".into(),
                raw: None,
            },
            ProgressEvent::Enumerated { files: 5 },
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 10,
            },
        ]);
        assert_eq!(state.phase, LivePhase::Copying);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "copying • 1/2 files • 10 B • a.txt"
        );
    }

    /// clp-2: an up-to-date tree used to say "enumerating" for the whole
    /// run — the diff needed nothing, so no event ever moved the phase.
    /// The diff-complete signal is what distinguishes "nothing to do"
    /// from "still scanning".
    #[test]
    fn diff_complete_with_nothing_needed_reports_up_to_date() {
        let state = fold(&[
            ProgressEvent::Enumerated { files: 1000 },
            ProgressEvent::DiffComplete,
        ]);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "up to date • 1000 files checked"
        );
        // D-2026-11-24-1: the walk's phase, as decided with the words.
        let palette = Palette::with_depth(ColorDepth::TrueColor);
        let styled = render_live_row_styled(&state, ROW_COLUMNS, palette);
        assert!(
            styled.starts_with(&palette.paint(Role::PhaseEnumerating, "up to date")),
            "{styled:?}"
        );
    }

    /// With the need list final and files to move, the row is the copy
    /// row from the first tick — the apply pipeline is already running,
    /// so "comparing" would be stale.
    #[test]
    fn diff_complete_with_work_pending_shows_the_copy_row() {
        let state = fold(&[
            ProgressEvent::Enumerated { files: 10 },
            ProgressEvent::ManifestBatch {
                files: 4,
                bytes: 4096,
            },
            ProgressEvent::DiffComplete,
        ]);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "copying • 0/4 files • 0 B"
        );
        // D-2026-11-24-1: the copy phase, as decided with the words.
        let palette = Palette::with_depth(ColorDepth::TrueColor);
        let styled = render_live_row_styled(&state, ROW_COLUMNS, palette);
        assert!(
            styled.starts_with(&palette.paint(Role::PhaseCopying, "copying")),
            "{styled:?}"
        );
    }

    /// clp-2: the mirror-delete pass used to render as "copying" — the
    /// copy was over and the row still claimed to be moving bytes.
    #[test]
    fn delete_pass_reports_deleting_and_outranks_the_copy_phase() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 10,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            },
            ProgressEvent::FileComplete {
                path: "a.txt".into(),
                raw: None,
            },
            ProgressEvent::DiffComplete,
            ProgressEvent::DeleteBegin,
        ]);
        assert_eq!(state.phase, LivePhase::Deleting);
        assert_eq!(
            render_live_row(&state, ROW_COLUMNS),
            "deleting • removing extraneous destination entries"
        );
    }

    /// The current-file segment is the row's last field and the only one
    /// that may be shortened: the counters always survive, and the file
    /// name keeps its tail (the leading directories are disposable).
    #[test]
    fn a_long_current_file_is_truncated_from_the_left() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 10,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            },
            ProgressEvent::FileComplete {
                path: "deeply/nested/directory/tree/with/a/long/path/report.pdf".into(),
                raw: None,
            },
        ]);
        let row = render_live_row(&state, ROW_COLUMNS);
        assert!(
            row.chars().count() <= ROW_COLUMNS,
            "the row must fit its budget: {row:?}"
        );
        assert!(
            row.starts_with("copying • 1/1 files • 10 B • "),
            "the counters survive intact: {row:?}"
        );
        assert!(
            row.ends_with("report.pdf"),
            "the name's tail identifies the file: {row:?}"
        );
        assert!(row.contains('…'), "the cut is marked: {row:?}");
    }

    /// No width, no wrap: even a pathological name on a narrow terminal
    /// stays inside the budget, and a budget too small for a useful
    /// segment drops it rather than rendering an ellipsis and a letter.
    #[test]
    fn no_width_lets_the_current_file_push_the_row_over() {
        let state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 10,
            },
            ProgressEvent::FileComplete {
                path: "x".repeat(500),
                raw: None,
            },
        ]);
        for width in [0usize, 1, 8, 20, 40, 80, 200] {
            let row = render_live_row(&state, width);
            assert!(
                row.chars().count() <= width,
                "width {width} exceeded by {row:?}"
            );
        }
        assert_eq!(
            render_live_row(&state, 30),
            "copying • 1/1 files • 0 B",
            "no room for a useful segment: the counters stand alone"
        );
    }

    /// Multi-byte names are cut on character boundaries, never mid-byte
    /// (a byte slice here would panic) — and (remote-progress-not-fitted)
    /// by the columns a terminal gives them: a wide character takes two.
    #[test]
    fn truncation_respects_character_boundaries() {
        let name = "报告/".repeat(40);
        let cut = truncate_path_head(&name, 10);
        assert!(columns(&cut) <= 10 && columns(&cut) >= 9, "{cut:?}");
        assert!(cut.starts_with('…'));
        assert!(name.ends_with(cut.trim_start_matches('…')));
    }

    /// remote-progress-not-fitted: at every width the row fits the columns
    /// a terminal gives it — wide names counted as they show — and a cut
    /// never leaves a separator at its end (the stray "•" at 40 columns).
    #[test]
    fn the_row_fits_its_columns_and_never_ends_in_a_separator() {
        let mut state = fold(&[
            ProgressEvent::ManifestBatch {
                files: 60000,
                bytes: 10,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 123_456_789,
            },
            ProgressEvent::FileComplete {
                path: format!("{}/{}N0001.txt", "D".repeat(200), "中".repeat(60)),
                raw: None,
            },
        ]);
        state.rate = Some(41_234_567);
        for width in 0..=200 {
            let row = render_live_row(&state, width);
            assert!(columns(&row) <= width, "{width}: {row:?}");
            assert!(
                !row.ends_with('•') && !row.ends_with("• "),
                "{width}: {row:?}"
            );
        }
        assert_eq!(
            render_live_row(&state, 37),
            "copying • 1/60000 files • 117.74 MiB"
        );
        assert!(render_live_row(&state, 200).contains("39.32 MiB/s • …"));
    }

    /// remote-progress-not-fitted: the copy row says the rate of the last
    /// measured second, or that nothing moves.
    #[test]
    fn the_copy_row_says_its_rate_or_that_it_stalls() {
        let mut state = fold(&[
            ProgressEvent::ManifestBatch { files: 2, bytes: 8 },
            ProgressEvent::Payload { files: 0, bytes: 4 },
        ]);
        assert_eq!(render_live_row(&state, 80), "copying • 0/2 files • 4 B");
        state.rate = Some(2 * 1024 * 1024);
        assert_eq!(
            render_live_row(&state, 80),
            "copying • 0/2 files • 4 B • 2.00 MiB/s"
        );
        state.stalled = true;
        assert_eq!(
            render_live_row(&state, 80),
            "copying • 0/2 files • 4 B • stalled"
        );
        // remote-progress-counts-sent: a push's counts are what it sent.
        state.counted = Counted::Sent;
        assert_eq!(
            render_live_row(&state, 80),
            "sending • 0/2 files • 4 B • stalled"
        );
    }
}

/// The drain loop and the row-attachment rule — the parts of the row
/// that are decisions rather than formatting.
#[cfg(test)]
mod live_row_loop_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorded {
        messages: Vec<String>,
        lines: Vec<String>,
    }

    /// Stands in for the `ProgressBar`, so the consumer task runs
    /// exactly as it does in production without a terminal.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Recorded>>);

    impl Recorder {
        fn last_message(&self) -> String {
            self.0
                .lock()
                .expect("recorder poisoned")
                .messages
                .last()
                .cloned()
                .unwrap_or_default()
        }

        fn lines(&self) -> Vec<String> {
            self.0.lock().expect("recorder poisoned").lines.clone()
        }

        fn messages(&self) -> Vec<String> {
            self.0.lock().expect("recorder poisoned").messages.clone()
        }
    }

    impl RowOutput for Recorder {
        fn set_message(&self, message: String) {
            self.0
                .lock()
                .expect("recorder poisoned")
                .messages
                .push(message);
        }

        fn println(&self, line: &str) {
            self.0
                .lock()
                .expect("recorder poisoned")
                .lines
                .push(line.to_string());
        }
    }

    /// clp-2 residue (a), CLI half: the named seam the row installs into
    /// the log backend delivers a formatted line to the row's handle.
    #[test]
    fn a_backend_line_routes_to_the_row_handle() {
        let recorder = Recorder::default();
        let sink = row_line_sink(recorder.clone());
        sink("blit: warn: scan skipping 'x' (denied)");
        assert_eq!(
            recorder.lines(),
            vec!["blit: warn: scan skipping 'x' (denied)".to_string()],
            "the redirect sink must hand backend lines to the row output"
        );
    }

    /// cr-clp2-2: the writer thread applies every queued write, both
    /// kinds, in production order, and ends when the senders drop.
    #[test]
    fn the_writer_loop_applies_queued_writes_in_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let recorder = Recorder::default();
        let out = ThreadedRowOutput(tx);
        out.set_message("m1".into());
        out.println("l1");
        out.set_message("m2".into());
        drop(out);
        row_writer_loop(rx, recorder.clone());
        assert_eq!(
            recorder.messages(),
            vec!["m1".to_string(), "m2".to_string()],
            "messages arrive in order"
        );
        assert_eq!(recorder.lines(), vec!["l1".to_string()], "lines arrive");
    }

    /// cr-clp2-2 r1: the writer drains, clears, and only THEN signals —
    /// `finish()` waits on the signal, so a signal that outruns the
    /// clear would let the summary race a live bar. The clear blocks
    /// long enough that a premature signal is deterministically caught.
    #[tokio::test]
    async fn the_writer_clears_and_only_then_signals_done() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let recorder = Recorder::default();
        let cleared = Arc::new(AtomicBool::new(false));
        let out = ThreadedRowOutput(tx);
        out.println("l1");
        std::thread::spawn({
            let recorder = recorder.clone();
            let cleared = Arc::clone(&cleared);
            move || {
                run_row_writer(
                    rx,
                    recorder,
                    move || {
                        std::thread::sleep(Duration::from_millis(100));
                        cleared.store(true, Ordering::SeqCst);
                    },
                    done_tx,
                )
            }
        });
        drop(out);
        tokio::time::timeout(Duration::from_secs(5), done_rx)
            .await
            .expect("the writer must signal once the senders are gone")
            .expect("the done sender must not drop unsent");
        assert!(
            cleared.load(Ordering::SeqCst),
            "the clear must complete before the done signal"
        );
        assert_eq!(
            recorder.lines(),
            vec!["l1".to_string()],
            "queued writes are applied before the signal"
        );
    }

    /// cr-clp2-1: a routed warn interpolating a control-byte filename
    /// must not break the row or smuggle escapes to the terminal.
    #[test]
    fn a_backend_line_with_control_bytes_is_sanitized() {
        let recorder = Recorder::default();
        let sink = row_line_sink(recorder.clone());
        sink("blit: warn: scan skipping 'evil\ndir/\x1b[31mx' (denied)");
        let lines = recorder.lines();
        assert!(
            lines.len() == 1 && !lines[0].contains('\n') && !lines[0].contains('\x1b'),
            "routed backend lines must be sanitized: {lines:?}"
        );
    }

    /// remote-progress-not-fitted: where standard error is no terminal the
    /// display writes plain lines, never redrawn — none the same as the
    /// one before it, a stall said once, and once more, at once, when it
    /// ends.
    #[tokio::test(start_paused = true)]
    async fn plain_lines_say_a_stall_once_and_once_more_when_it_ends() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        let consumer = tokio::spawn(drain_progress_lane_with(
            rx,
            recorder.clone(),
            false,
            Palette::disabled(),
            None,
            None,
            RowMode::Plain,
            Counted::Landed,
        ));
        tx.send(ProgressEvent::ManifestBatch {
            files: 3,
            bytes: 30,
        })
        .expect("send");
        for name in ["a", "b"] {
            tx.send(ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            })
            .expect("send");
            tx.send(ProgressEvent::FileComplete {
                path: name.into(),
                raw: None,
            })
            .expect("send");
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        // Nothing moves for twenty seconds, then the last file lands.
        tokio::time::sleep(Duration::from_secs(20)).await;
        tx.send(ProgressEvent::Payload {
            files: 0,
            bytes: 10,
        })
        .expect("send");
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(tx);
        consumer.await.expect("consumer");
        let lines = recorder.lines();
        assert!(
            lines
                .iter()
                .all(|line| line.starts_with("copying • ") || line.starts_with("comparing • ")),
            "{lines:#?}"
        );
        assert!(
            lines.windows(2).all(|pair| pair[0] != pair[1]),
            "a line said twice: {lines:#?}"
        );
        let stalls: Vec<usize> = (0..lines.len())
            .filter(|at| lines[*at].ends_with("stalled"))
            .collect();
        assert_eq!(stalls.len(), 1, "a stall is said once: {lines:#?}");
        assert_eq!(lines[stalls[0]], "copying • 2/3 files • 20 B • stalled");
        assert!(
            lines
                .get(stalls[0] + 1)
                .is_some_and(|line| line.contains("• 30 B") && !line.ends_with(" 0 B/s")),
            "and once more when it ends, with no rate of the idle seconds: {lines:#?}"
        );
        assert!(
            lines.len() <= 8,
            "a line a second at most while it moves: {lines:#?}"
        );
    }

    /// The mid-transfer repaint: while the lane stays open, the tick arm
    /// (not the post-loop flush) must render pending state.
    #[tokio::test(start_paused = true)]
    async fn the_ticker_repaints_while_the_lane_stays_open() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        let consumer = tokio::spawn(drain_progress_lane(
            rx,
            recorder.clone(),
            false,
            Palette::disabled(),
        ));
        tx.send(ProgressEvent::Enumerated { files: 7 })
            .expect("send");
        // Paused clock: sleeping past the refresh interval fires the
        // ticker while the sender is still alive.
        tokio::time::sleep(3 * ROW_REFRESH).await;
        assert!(
            recorder.last_message().contains("enumerating"),
            "the tick arm must repaint mid-lane, got {:?}",
            recorder.last_message()
        );
        drop(tx);
        consumer.await.expect("consumer");
    }

    /// A newline-bearing filename must not break the one-row invariant
    /// on the row message or the -v line.
    #[tokio::test]
    async fn control_bytes_in_a_path_cannot_break_the_row() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        let consumer = tokio::spawn(drain_progress_lane(
            rx,
            recorder.clone(),
            true,
            Palette::disabled(),
        ));
        tx.send(ProgressEvent::ManifestBatch { files: 1, bytes: 4 })
            .expect("send");
        tx.send(ProgressEvent::FileComplete {
            path: "evil\ndir/\x1b[31mname.txt".to_string(),
            raw: None,
        })
        .expect("send");
        drop(tx);
        consumer.await.expect("consumer");
        assert!(
            !recorder.last_message().contains('\n') && !recorder.last_message().contains('\x1b'),
            "control bytes must be sanitized out of the row: {:?}",
            recorder.last_message()
        );
        let lines = recorder.lines();
        assert!(
            lines.len() == 1 && !lines[0].contains('\n') && !lines[0].contains('\x1b'),
            "control bytes must be sanitized out of -v lines: {lines:?}"
        );
        // names-raw-on-terminal: shown as every message shows a name —
        // nothing lost, two names never one text.
        assert_eq!(lines[0], r"evil\ndir/\u{1b}[31mname.txt");
    }

    /// clp-2 residue (b): drive the whole consumer through a channel and
    /// assert what the terminal would show. The closed lane ends the
    /// loop, which repaints the state it drained.
    #[tokio::test]
    async fn the_drain_loop_renders_the_final_state_of_the_lane() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        for event in [
            ProgressEvent::Enumerated { files: 3 },
            ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 2048,
            },
            ProgressEvent::DiffComplete,
            ProgressEvent::Payload {
                files: 0,
                bytes: 1024,
            },
            ProgressEvent::FileComplete {
                path: "one.txt".into(),
                raw: None,
            },
            ProgressEvent::Payload {
                files: 0,
                bytes: 1024,
            },
            ProgressEvent::FileComplete {
                path: "two.txt".into(),
                raw: None,
            },
        ] {
            tx.send(event).expect("the consumer is alive");
        }
        drop(tx);

        drain_progress_lane(rx, recorder.clone(), false, Palette::disabled()).await;

        assert_eq!(
            recorder.last_message(),
            "copying • 2/2 files • 2.00 KiB • two.txt"
        );
        assert!(
            recorder.lines().is_empty(),
            "no per-file lines without -v: {:?}",
            recorder.lines()
        );
    }

    /// `-v` with a live row: each completion prints through the row's
    /// handle (never raw stderr) and the row keeps rendering underneath.
    #[tokio::test]
    async fn verbose_prints_each_completion_through_the_row() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        for event in [
            ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 20,
            },
            ProgressEvent::FileComplete {
                path: "one.txt".into(),
                raw: None,
            },
            ProgressEvent::FileComplete {
                path: "dir/two.txt".into(),
                raw: None,
            },
        ] {
            tx.send(event).expect("the consumer is alive");
        }
        drop(tx);

        drain_progress_lane(rx, recorder.clone(), true, Palette::disabled()).await;

        assert_eq!(recorder.lines(), vec!["one.txt", "dir/two.txt"]);
        assert_eq!(
            recorder.last_message(),
            "copying • 2/2 files • 0 B • dir/two.txt"
        );
    }

    /// pull-v-single-file-empty-name: a source that is one file lands
    /// under no name (its path below the source is empty); `-v` lists it,
    /// and the row shows it, by its own name. An empty line was printed.
    /// A file with a path is listed by it.
    #[tokio::test]
    async fn verbose_lists_a_source_that_is_one_file_by_its_own_name() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        for event in [
            ProgressEvent::ManifestBatch { files: 1, bytes: 6 },
            ProgressEvent::FileComplete {
                path: "".into(),
                raw: None,
            },
        ] {
            tx.send(event).expect("the consumer is alive");
        }
        drop(tx);
        drain_progress_lane_with(
            rx,
            recorder.clone(),
            true,
            Palette::disabled(),
            None,
            Some("a.txt".into()),
            RowMode::Live,
            Counted::Landed,
        )
        .await;
        assert_eq!(recorder.lines(), vec!["a.txt"]);
        assert_eq!(recorder.last_message(), "copying • 1/1 files • 0 B • a.txt");
    }

    /// The name a source that is one file is listed under is its own —
    /// local or remote, the module's for a module that is one file — and
    /// stands for the empty path alone.
    #[test]
    fn a_source_that_is_one_file_is_listed_by_its_own_name() {
        use super::super::{listed_name, one_file_name};
        use blit_core::endpoints::parse_transfer_endpoint;
        for (source, name) in [
            ("./src/a.txt", Some("a.txt")),
            ("/abs/dir/b.bin", Some("b.bin")),
            ("srv:/m/p1/a.txt", Some("a.txt")),
            ("[::1]:9031:/m/p1/a.txt", Some("a.txt")),
            ("srv:/m/", Some("m")),
            ("srv://", None),
        ] {
            let source = parse_transfer_endpoint(source).unwrap();
            assert_eq!(one_file_name(&source).as_deref(), name, "{source:?}");
        }
        assert_eq!(listed_name("", Some("a.txt")), "a.txt");
        assert_eq!(listed_name("sub/b.txt", Some("a.txt")), "sub/b.txt");
        assert_eq!(listed_name("", None), "");
    }

    /// The mirror-delete phase survives the whole loop, not just the
    /// fold: the last thing the terminal shows before the summary is the
    /// delete pass, not a stale copy row.
    #[tokio::test]
    async fn the_drain_loop_ends_on_the_delete_phase() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        for event in [
            ProgressEvent::Enumerated { files: 4 },
            ProgressEvent::DiffComplete,
            ProgressEvent::DeleteBegin,
        ] {
            tx.send(event).expect("the consumer is alive");
        }
        drop(tx);

        drain_progress_lane(rx, recorder.clone(), false, Palette::disabled()).await;

        assert_eq!(
            recorder.last_message(),
            "deleting • removing extraneous destination entries"
        );
    }

    /// The finish path waits for the consumer when the lane closes.
    #[tokio::test]
    async fn finish_waits_for_a_consumer_that_ends() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        tx.send(ProgressEvent::Enumerated { files: 1 })
            .expect("the consumer is alive");
        drop(tx);
        let consumer = tokio::spawn(drain_progress_lane(
            rx,
            recorder.clone(),
            false,
            Palette::disabled(),
        ));

        assert!(join_drained(consumer, ROW_DRAIN_GRACE).await);
        assert_eq!(recorder.last_message(), "enumerating • 1 files found");
    }

    /// A slow output stands in for a backpressured terminal: `println`
    /// costs real time, so a queued backlog takes longer than any
    /// grace to drain.
    #[derive(Clone)]
    struct SlowRecorder(Recorder, Duration);

    impl RowOutput for SlowRecorder {
        fn set_message(&self, message: String) {
            self.0.set_message(message);
        }

        fn println(&self, line: &str) {
            std::thread::sleep(self.1);
            self.0.println(line);
        }
    }

    /// cr-clp2-3: a SUCCESSFUL session drains the whole closed lane —
    /// queued `-v` lines are never discarded by the failure-path grace,
    /// however long the terminal takes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_session_drains_every_queued_line_past_the_grace() {
        let (tx, rx) = mpsc::unbounded_channel();
        let slow = SlowRecorder(Recorder::default(), Duration::from_millis(2));
        for i in 0..100 {
            tx.send(ProgressEvent::FileComplete {
                path: format!("f{i}"),
                raw: None,
            })
            .expect("send");
        }
        drop(tx);
        let consumer = tokio::spawn(drain_progress_lane(
            rx,
            slow.clone(),
            true,
            Palette::disabled(),
        ));
        // 100 × 2 ms of output far exceeds this grace; only the
        // success branch (unbounded await) can deliver every line.
        assert!(drain_for_outcome(consumer, true, Duration::from_millis(50)).await);
        assert_eq!(
            slow.0.lines().len(),
            100,
            "no queued -v line may be dropped on a successful session"
        );
    }

    /// A sink clone that outlived the session keeps the lane open
    /// forever. The bounded drain gives up and aborts instead of
    /// hanging the process exit. (The grace is a parameter so the test
    /// does not spend the production half-second waiting.)
    #[tokio::test]
    async fn finish_gives_up_on_a_lane_that_never_closes() {
        let (tx, rx) = mpsc::unbounded_channel();
        let recorder = Recorder::default();
        tx.send(ProgressEvent::Enumerated { files: 1 })
            .expect("the consumer is alive");
        let consumer = tokio::spawn(drain_progress_lane(
            rx,
            recorder.clone(),
            false,
            Palette::disabled(),
        ));

        let started = Instant::now();
        let grace = Duration::from_millis(50);
        assert!(
            !join_drained(consumer, grace).await,
            "an open lane must hit the grace, not drain"
        );
        assert!(started.elapsed() >= grace);
        drop(tx);
    }

    /// clp-2 residue (c): the row attaches only when it can actually
    /// draw. With stderr redirected indicatif hides the bar, and a
    /// hidden row would gate blit-core's enumeration heartbeat while
    /// showing nothing — the log would lose its only liveness signal.
    #[test]
    fn the_display_is_a_row_where_it_can_redraw_and_plain_lines_elsewhere() {
        assert_eq!(display_mode(true, true, true), Some(RowMode::Live));
        assert_eq!(
            display_mode(true, true, false),
            Some(RowMode::Plain),
            "redirected stderr, or TERM=dumb, gets plain lines"
        );
        assert_eq!(
            display_mode(true, false, false),
            None,
            "--json draws no lines"
        );
        assert_eq!(display_mode(false, true, true), None);
        assert_eq!(display_mode(false, true, false), None);
    }

    /// The gate the row is built on: with no row requested nothing is
    /// constructed and no sink is handed to the session.
    #[test]
    fn no_row_is_built_when_progress_was_not_requested() {
        assert!(LiveProgressRow::start(
            false,
            true,
            false,
            "Copying".into(),
            None,
            None,
            Counted::Landed
        )
        .is_none());
    }
}
