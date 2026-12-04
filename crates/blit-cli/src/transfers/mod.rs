mod endpoints;
pub(crate) mod failures;
mod left_at_source;
mod local;
pub(crate) mod not_carried;
mod remote;
mod remote_remote_direct;
pub(crate) mod retry;

/// pull-v-single-file-empty-name: the name a source that is one file is
/// listed under by `-v` — its own, the one a destination ending in `/`
/// puts it under (a module that is one file: the module's). Such a source
/// is recorded under no name: below the source, its path is empty.
pub(crate) fn one_file_name(source: &Endpoint) -> Option<String> {
    blit_core::transfers::resolution::source_basename(source)
        .map(|name| name.to_string_lossy().into_owned())
        .or_else(|| match source {
            Endpoint::Remote(remote) => match &remote.path {
                blit_core::remote::RemotePath::Module { module, .. } => Some(module.clone()),
                _ => None,
            },
            Endpoint::Local(_) => None,
        })
}

/// What `-v` lists for a file that landed at `path` below the source: the
/// path, or — for a source that is one file, whose path is empty — the
/// file's own name ([`one_file_name`]). An empty line was printed where it
/// goes.
pub(crate) fn listed_name<'a>(path: &'a str, one_file: Option<&'a str>) -> &'a str {
    match one_file {
        Some(name) if path.is_empty() => name,
        _ => path,
    }
}

/// cr-ssc6-2: fold the retry passes into a local summary. Files and bytes
/// the retries landed are added once, the failure report becomes the
/// final state, a file that landed on a retry makes the outcome a
/// transfer whatever the main pass alone concluded, and the duration is
/// the whole operation — every pass and the waits between them.
fn fold_local_retry(
    summary: &mut blit_core::transfer_session::local::LocalMirrorSummary,
    retry: &retry::RetryOutcome,
    operation_started: std::time::Instant,
) {
    if retry.passes_run == 0 && !retry.carried {
        return;
    }
    summary.copied_files = summary
        .copied_files
        .saturating_add(retry.added_files as usize);
    summary.total_bytes = summary.total_bytes.saturating_add(retry.added_bytes);
    summary.directories_made = summary
        .directories_made
        .saturating_add(retry.added_directories);
    summary.links_made = summary.links_made.saturating_add(retry.added_links);
    // TREE_FIDELITY D9 (slice 4, mend 1): what a retry pass found it could
    // not carry — a file that failed and became a FIFO before its retry —
    // is the run's too: counted, its names in the log (the sample here is
    // the first pass's).
    if !retry.added_not_carried.is_empty() {
        summary.not_carried.add_all(&retry.added_not_carried);
        summary.not_carried_named_truncated = true;
    }
    retry.final_failures.apply_to_local(summary);
    if retry.added_files > 0 || retry.added_directories > 0 {
        summary.outcome = blit_core::transfer_session::local::TransferOutcome::Transferred;
    }
    summary.duration = operation_started.elapsed();
}

// Endpoint types come from `blit_core::endpoints` directly. The
// `transfers/endpoints.rs` shim now contains only the two
// clap-arg adapter wrappers (`ensure_remote_pull_supported` /
// `ensure_remote_push_supported`) — every other consumer
// imports from `blit_core::endpoints` directly.
use blit_core::endpoints::{format_remote_endpoint, parse_transfer_endpoint, Endpoint};

use crate::cli::TransferArgs;
use crate::context::AppContext;
use eyre::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use failures::{exit_for_outcome, refuse_source_delete_on_failures};
use left_at_source::SourceOutcome;

use crate::rm::delete_remote_path;
use blit_core::fs_enum::FileFilter;
use blit_core::remote::transfer::{
    SessionPhaseRole, TransferLifecycleOutcome, TransferLifecycleTrace,
};
use blit_core::transfers::dispatch::{select_transfer_route, TransferKind, TransferRoute};
use blit_core::transfers::filter::{self, FilterInputs};

/// Build a `FilterInputs` view over a `TransferArgs`. Lives here
/// because the orphan rule prevents `impl From<&TransferArgs>` on
/// `FilterInputs` (the struct lives in `blit_core::transfers::filter`,
/// `TransferArgs` stays in `blit-cli`). Inlined wrapper keeps the
/// `build_filter` / `build_filter_spec` call sites readable.
fn filter_inputs<'a>(args: &'a TransferArgs, source_root: Option<&'a Path>) -> FilterInputs<'a> {
    FilterInputs {
        include: &args.include,
        exclude: &args.exclude,
        retry_only: args.retry_only.as_ref(),
        retry_left: args.retry_left,
        retry_only_raw: args.retry_only_raw.as_ref(),
        retry_unread: args.retry_unread.as_ref(),
        retry_unread_raw: args.retry_unread_raw.as_ref(),
        retry_directories: args.retry_directories.as_ref(),
        retry_directories_raw: args.retry_directories_raw.as_ref(),
        source_root,
        ignore_case: args.ignore_case,
        min_size: args.min_size.as_deref(),
        max_size: args.max_size.as_deref(),
        min_age: args.min_age.as_deref(),
        max_age: args.max_age.as_deref(),
        // cr-ecm5-3: the one resolution the command began with.
        resolved: args.resolved_excludes.as_deref(),
    }
}
use blit_core::endpoints::{ensure_remote_destination_supported, ensure_remote_source_supported};
use endpoints::{ensure_remote_pull_supported, ensure_remote_push_supported};

/// Render an endpoint for human-facing log lines, collapsing any runs of
/// `/` into a single `/` in the local-path portion. Filesystems already
/// ignore `//+`, but users stare at it — our own banner printed
/// `src//foo` when a script appended `/` to an already-trailing-slash
/// `$SRC`. This is display-only; the actual path handling is unchanged
/// so rsync trailing-slash semantics still apply.
/// failure-block-names-no-log-command: the command that lists every file
/// a run failed — this machine's log of it (`blit jobs log RUN_ID`), or,
/// where the destination is the daemon `daemon` and keeps the files' own
/// account, that daemon's (`blit jobs log HOST RUN_ID`). `None` for a run
/// that keeps no record.
pub(crate) fn failed_files_log(args: &TransferArgs, daemon: Option<&str>) -> Option<String> {
    let run = args.run.as_ref()?;
    Some(match daemon {
        Some(daemon) => format!("blit jobs log {daemon} {}", run.run_id()),
        None => format!("blit jobs log {}", run.run_id()),
    })
}

fn display_endpoint(e: &Endpoint) -> String {
    // names-raw-on-terminal: for people — the banner, the question, the
    // notes — and so shown as every message shows a name.
    match e {
        Endpoint::Local(p) => collapse_slashes(&blit_core::shown::path(p)),
        Endpoint::Remote(r) => blit_core::shown::name(&format_remote_endpoint(r), None),
    }
}

fn collapse_slashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for c in s.chars() {
        let is_slash = c == '/';
        if !(is_slash && prev_slash) {
            out.push(c);
        }
        prev_slash = is_slash;
    }
    out
}

/// TREE_FIDELITY D3 (`tf-5e`): a source operand on this machine is there as
/// it was typed — a link typed as itself is there, wherever it leads, to
/// nothing too; typed with a `/` after it, what it points to must be a
/// directory. `tf-5j` (ledger F106): one that is not is refused in the
/// words every route refuses it in ([`blit_core::rooted::not_as_typed`]):
/// `link-to-file/` was "source path does not exist" here, "Not a directory"
/// from a daemon.
pub(crate) fn refuse_a_source_not_as_typed(src: &Path) -> Result<()> {
    if let Some(why) = blit_core::rooted::RootLink::as_typed(src).not_there(src) {
        bail!(
            "{}",
            blit_core::rooted::not_as_typed(&src.display().to_string(), &why)
        );
    }
    Ok(())
}

/// audit-19: the source root an absolute `--exclude` is made relative
/// to — the source path when it is local, `None` when it is remote.
fn local_source_root(args: &TransferArgs) -> Option<PathBuf> {
    match parse_transfer_endpoint(&args.source) {
        Ok(Endpoint::Local(path)) => Some(path),
        _ => None,
    }
}

/// Build a `FileFilter` from a transfer command's args. Thin
/// clap-side wrapper around `blit_core::transfers::filter::build`.
pub(crate) fn build_filter(args: &TransferArgs) -> Result<FileFilter> {
    let source_root = local_source_root(args);
    filter::build(&filter_inputs(args, source_root.as_deref()))
}

/// Build the wire-side `FilterSpec` proto from CLI args. Thin
/// wrapper around `blit_core::transfers::filter::build_spec`. An
/// absolute `--exclude` under a local source is relativized before the
/// spec is built, so the peer receives the relative form (audit-19).
pub(crate) fn build_filter_spec(args: &TransferArgs) -> Result<blit_core::generated::FilterSpec> {
    let source_root = local_source_root(args);
    let mut spec = filter::build_spec(&filter_inputs(args, source_root.as_deref()))?;
    // TRANSFER_RULINGS T2 (a later retry): and, for the end that writes,
    // what the run this one retries left of each retried entry's place.
    if let Some(places) = &args.retry_places {
        spec.retry_places = places.to_wire();
    }
    Ok(spec)
}

/// EXCLUDE_CASE_MATCHING slice 1b (AC-10): refuse a filter that cannot be
/// used — a pattern that is no glob, cannot be compiled, or holds a class
/// that can never match; a size or an age that cannot be read — from the
/// command's words alone, before any warning, question or banner.
fn reject_unusable_filter(args: &TransferArgs) -> Result<()> {
    let source_root = local_source_root(args);
    filter::validate(&filter_inputs(args, source_root.as_deref()))
}

/// audit-19: one line per absolute `--exclude` that cannot match anything
/// — outside a local source, or any absolute pattern when the source is
/// remote. The run goes on; the operator learns the pattern did nothing.
/// cr-g3fix4-1: and one line per absolute `--exclude` naming an entry the
/// source stores under several names (hard links), all of them excluded.
///
/// Returns what the excludes resolved to, for the line about capital
/// letters (cr-ecm4-3): whether it is due is asked of the same effective
/// patterns.
/// cr-ecm5-3: and it is the resolution the command began with
/// ([`resolve_excludes_once`]), the one its filter is built from — not
/// another reading of the disk.
fn warn_unmatchable_excludes(
    args: &TransferArgs,
    source_display: &str,
) -> std::sync::Arc<filter::ResolvedExcludes> {
    let resolved = match &args.resolved_excludes {
        Some(resolved) => std::sync::Arc::clone(resolved),
        None => std::sync::Arc::new(resolved_excludes(args)),
    };
    for pattern in &resolved.unmatchable {
        eprintln!(
            "blit: --exclude '{}' cannot match anything under {source_display}",
            blit_core::shown::name(pattern, None)
        );
    }
    for (pattern, patterns) in &resolved.expanded {
        eprintln!(
            "{}",
            blit_core::shown::text(&filter::shared_entry_note(pattern, patterns))
        );
    }
    resolved
}

/// The command's excludes resolved against its source, read from the
/// disk as it stands now.
fn resolved_excludes(args: &TransferArgs) -> filter::ResolvedExcludes {
    let source_root = local_source_root(args);
    filter::resolve_excludes(&args.exclude, source_root.as_deref())
}

/// cr-ecm5-3: resolve the command's excludes ONCE and keep the result
/// with the command, so that its validation, its warnings, the line in
/// its question, every filter it builds and every retry of it use one
/// answer. `run_command` calls this when the command begins, after its
/// pattern files are read. Resolving reads the disk (a source reached
/// through a link, the names the source stores), and it used to be done
/// again each time a filter was built — the last time after the operator
/// had answered the question, when the disk could say something else.
pub(crate) fn resolve_excludes_once(args: &mut TransferArgs) {
    args.resolved_excludes = Some(std::sync::Arc::new(resolved_excludes(args)));
}

/// EXCLUDE_CASE_MATCHING slice 3b (AC-8, AC-11): the patterns of each
/// pattern file in `files`, in order. Read off the async runtime's
/// workers. The first file that cannot be read, or holds an rsync rule
/// line, refuses the command.
pub(crate) async fn read_pattern_files(files: &[PathBuf]) -> Result<Vec<String>> {
    let mut read = Vec::new();
    for file in files {
        let path = file.clone();
        let patterns = tokio::task::spawn_blocking(move || FileFilter::load_pattern_file(&path))
            .await
            .context("reading a pattern file")??;
        read.extend(patterns);
    }
    Ok(read)
}

/// EXCLUDE_CASE_MATCHING slice 3b: read the command's `--exclude-from` and
/// `--include-from` files INTO its pattern lists, once, before anything
/// else looks at them — so the validation, the filter, the wire, the
/// deletion scope and the job record all see patterns and never a file
/// (Q6: a job keeps the patterns read, and runs again with the file
/// gone). `move` takes no pattern: its files are left unread and it
/// refuses the options by name.
pub(crate) async fn absorb_pattern_files(args: &mut TransferArgs) -> Result<()> {
    if args.exclude_from.is_empty() && args.include_from.is_empty() {
        return Ok(());
    }
    let excludes = read_pattern_files(&args.exclude_from).await?;
    let includes = read_pattern_files(&args.include_from).await?;
    args.exclude.extend(excludes);
    args.include.extend(includes);
    args.exclude_from.clear();
    args.include_from.clear();
    Ok(())
}

/// R49-F1 (data-loss): reject `--exclude` / `--include` / `--min-size` /
/// `--max-size` / `--min-age` / `--max-age` / `--files-from` — and the
/// pattern files, `--exclude-from` / `--include-from` — on `blit move`.
/// Move means "transfer the source, then delete it." With a filter, files
/// that match the exclude rule (or that fail the include rule) are skipped
/// during the transfer — but the source-delete step would still remove
/// them, losing data the user explicitly didn't want copied.
///
/// cr-ecm3-2: asked FIRST, by `run_command`, before a job is saved or a
/// record started, as well as where the move is dispatched. A job's record
/// holds patterns and never a pattern file, so a `move --exclude-from F
/// --save NAME` that was refused only at dispatch had already saved a job
/// with no filter in it — and `jobs run NAME` moved everything, the file
/// the user meant to leave included.
pub(crate) fn reject_move_filters(args: &TransferArgs) -> Result<()> {
    let filters_set = !args.exclude.is_empty()
        || !args.include.is_empty()
        || args.min_size.is_some()
        || args.max_size.is_some()
        || args.min_age.is_some()
        || args.max_age.is_some()
        || args.files_from.is_some()
        // LIST_JOBS: and a list's selection (a job file edited to hold
        // `move` and one).
        || args.selection.is_some()
        || !args.exclude_from.is_empty()
        || !args.include_from.is_empty();
    if filters_set {
        bail!(
            "move does not support filters (--exclude / --include / \
             --exclude-from / --include-from / \
             --min-size / --max-size / --min-age / --max-age / \
             --files-from): the source-delete step would silently \
             remove files that were filtered out of the transfer. \
             Run `blit copy` with filters first, then `blit rm` the \
             remaining source manually if needed."
        );
    }
    Ok(())
}

/// mirror-list-deletes-unlisted (`docs/plan/LIST_JOBS.md` slice 1):
/// `mirror` takes no `--files-from`. A list chooses what is copied, and a
/// mirror deletes what its source does not hold: read through a list,
/// `mirror -y --delete-scope all --files-from list` deleted every
/// destination file the list did not name — the whole destination when no
/// line matched — and exited 0. Refused under every delete scope, with or
/// without `-y` or `--dry-run`, before the list is read; asked FIRST by
/// `run_command`, so no job is saved or replaced (cr-ecm4-4), and again
/// where the command is dispatched — which is also where a saved or
/// hand-edited job of an earlier build that holds `mirror` and a list is
/// refused. A retry's list is not this option: a mirror's retry runs as a
/// copy of the files that failed (`retry_only`), never as a mirror.
pub(crate) fn reject_mirror_list(args: &TransferArgs, mode: TransferKind) -> Result<()> {
    // LIST_JOBS slice 2: and a list's selection — a job file edited to hold
    // `mirror` and one.
    if mode.is_mirror() && (args.files_from.is_some() || args.selection.is_some()) {
        return Err(eyre::Report::new(
            blit_core::transfer_session::MirrorListRefusal,
        ));
    }
    Ok(())
}

/// LIST_JOBS slice 2: a list is taken between two local paths only, for
/// now — resolved on the machine that holds the source, which a daemon does
/// not do yet (slice 3). Refused, typed, before anything is read or saved;
/// never read by the old rule.
pub(crate) fn reject_list_route(args: &TransferArgs, route: &TransferRoute) -> Result<()> {
    let listed = args.files_from.is_some() || args.selection.is_some();
    if listed && !matches!(route, TransferRoute::LocalToLocal { .. }) {
        return Err(eyre::Report::new(
            blit_core::transfer_session::ListLinesRefusal,
        ));
    }
    Ok(())
}

/// What `copy` and `mirror` refuse before any banner, warning or question:
/// an option the route cannot honour, and a filter that cannot be used.
/// One function, asked where the command is dispatched and — cr-ecm4-4 —
/// before a job is saved from it ([`refuse_unrunnable`]).
fn reject_transfer_options(
    args: &TransferArgs,
    mode: TransferKind,
    route: &TransferRoute,
) -> Result<()> {
    // mirror-list-deletes-unlisted: before any other refusal, so the words
    // a user meets are always these.
    reject_mirror_list(args, mode)?;
    // R54-F1 (data-loss / silent bug): `--null` only works
    // correctly for LOCAL COPY. Outside that envelope it's
    // either destructive or silently ignored:
    //   - `blit mirror --null`: the null sink discards writes,
    //     but `apply_mirror_deletions` still runs (only
    //     `options.dry_run` gates the actual remove_* calls)
    //     and deletes destination-only files — turning a
    //     supposedly read-only benchmark into a destructive op.
    //   - `blit copy --null` to/from a remote endpoint: the
    //     remote push/pull paths don't implement null
    //     semantics, so the flag is silently ignored and a
    //     normal write happens.
    //
    // The narrowest safe contract for 0.1.0: --null is local
    // copy only. Reject the other combinations at the CLI;
    // proper plumbing of null semantics through mirror-delete
    // and the remote paths is a post-release item.
    if args.null {
        if mode.is_mirror() {
            bail!(
                "--null is not supported with `blit mirror`: the \
                 null sink discards writes, but mirror's \
                 destination-purge step would still delete \
                 destination-only files, turning what's supposed \
                 to be a read-only benchmark into a destructive \
                 operation. Use `blit copy --null SRC DST` (local \
                 only) for read-path benchmarking."
            );
        }
        if !matches!(route, TransferRoute::LocalToLocal { .. }) {
            bail!(
                "--null is not supported with remote endpoints: \
                 the remote push/pull paths don't implement null \
                 semantics, so the flag would be silently \
                 ignored and a real write would happen. Use \
                 `blit copy --null SRC DST` between two local \
                 paths for read-path benchmarking."
            );
        }
    }

    // `--detach` is only honored on daemon-to-daemon
    // delegated transfers. The CLI gates it up-front so a
    // misuse fails before any RPCs fire — clearer than
    // letting the daemon emit a phased error mid-stream.
    if args.detach {
        match route {
            TransferRoute::LocalToLocal { .. }
            | TransferRoute::LocalToRemote { .. }
            | TransferRoute::RemoteToLocal { .. } => bail!(
                "--detach is only supported for remote→remote transfers \
                 (the CLI is in the byte path for any local endpoint, so \
                 disconnecting would drop the bytes)"
            ),
            TransferRoute::RemoteToRemoteDelegated { .. } => {
                // Delegated remote→remote — detach is valid.
            }
        }
    }

    // cr-ls1-12: route-dependent validation belongs HERE, beside the other
    // gates and before any banner, warning or destructive prompt. Rejecting
    // later meant `blit mirror host:/a/ /b/ --checkers 4` printed "starting",
    // asked the operator to confirm deleting extraneous files, and only then
    // failed on the flag.
    reject_unsupported_checker_pin(args, route)?;
    reject_unsupported_for_route(args, route)?;
    // LIST_JOBS slice 2: and a list on a route that does not take one yet —
    // after what the route itself refuses, so that a bare word naming a
    // local file or folder (`link`, parsed as a daemon's name) meets the
    // words that say `did you mean ./link?`, list or not.
    reject_list_route(args, route)?;
    // EXCLUDE_CASE_MATCHING slice 1b (AC-10): and so does a filter that
    // cannot be used. It is built at dispatch, after the question below.
    reject_unusable_filter(args)?;
    Ok(())
}

/// What `move` refuses for its options alone, whatever its endpoints. One
/// function, asked where the move is dispatched and — cr-ecm4-4 — before a
/// job is saved from it ([`refuse_unrunnable`]).
pub(crate) fn reject_move_options(args: &TransferArgs) -> Result<()> {
    if args.dry_run {
        bail!("move does not support --dry-run");
    }

    if args.detach {
        // `blit move` runs a source-delete step after the
        // transfer completes. With --detach the CLI exits as
        // soon as the daemon's Started event arrives, so the
        // delete step would never fire — either leaving the
        // source around forever (silent move-becomes-copy) or
        // racing the still-running transfer with rm. Refuse
        // up front.
        bail!(
            "move does not support --detach: the source-delete step \
             needs the CLI to await transfer completion, so detaching \
             would silently turn a move into a copy. Use \
             `blit copy --detach SRC DST` and `blit rm SRC` once you've \
             confirmed the transfer completed via `blit jobs list`."
        );
    }

    reject_move_filters(args)?;

    // EXCLUDE_CASE_MATCHING slice 1: the case mode says how `--exclude`
    // and `--include` patterns are read, and `move` takes none (above).
    // Refused, so an option with nothing to act on is never accepted in
    // silence.
    if args.ignore_case || args.match_case {
        let option = if args.ignore_case {
            "--ignore-case"
        } else {
            "--match-case"
        };
        bail!(
            "move does not support {option}: it takes no --exclude or --include \
             pattern for the option to act on"
        );
    }

    // R51-F1 (data-loss): reject `--ignore-existing` for the same
    // reason as filters. The planner drops any source file whose
    // destination already exists (diff_planner.rs:135), so
    // `blit move --ignore-existing` would skip `src/foo` whenever
    // `dst/foo` was already present and then delete `src/foo`
    // along with the rest of the source tree — silent data loss
    // for files that look pre-existing on the destination but
    // diverged from the source side.
    if args.ignore_existing {
        bail!(
            "move does not support --ignore-existing: the source \
             file would be skipped during the transfer and then \
             permanently removed by the source-delete step. Run \
             `blit copy --ignore-existing` first, then `blit rm` \
             the source manually if you really want that semantic."
        );
    }

    // R52-F1 (data-loss): reject `--null`. The flag routes the
    // local transfer into `null_sink`, which deliberately writes
    // nothing — then move's source-delete step removes the
    // original. Net effect: `blit move --null --yes src/ dst/`
    // erases src without ever creating dst contents. --null is
    // a benchmarking/diagnostics primitive; it has no meaningful
    // semantic combined with move.
    if args.null {
        bail!(
            "move does not support --null: --null writes nothing \
             to the destination, but move would still delete the \
             source afterward, which would erase data with no \
             copy. Use --null only with `blit copy SRC DST` \
             between two local paths for read-path benchmarking."
        );
    }

    // R54-F2 (data-loss), refreshed at otp-10b-2 (and its review F3):
    // reject `--force`, `--ignore-times`, and `--size-only` for move.
    //
    // Every move route — local, push, pull, delegated — now maps
    // through the move compare rule (transfer unconditionally, or
    // `--checksum` for the one skip that is content-proven safe;
    // review otp-10a F1 and its otp-10b-2 mirrors). That makes
    // `--force` / `--ignore-times` pure no-ops on move: reject them
    // rather than silently absorb them.
    //
    // `--size-only` is worse than redundant: honoring it would mean a
    // size-only skip of a changed file followed by source-delete —
    // destroying the only copy, the exact hazard the move mapping
    // exists to prevent. The old pull driver honored it on move; the
    // gate closes that hole.
    //
    // R55 still applies: escape hatches must not have the same
    // data-loss class. `blit move --checksum` is honored on every
    // route (the session's Checksum compare is role-agnostic since
    // otp-10b-1/2; the local path honors it via R58-F7).
    if args.force {
        bail!(
            "move does not support --force: move already transfers \
             every file unconditionally (a compare-mode skip before \
             the source-delete could lose data), so the flag adds \
             nothing. Use `blit move --checksum` to skip only files \
             whose content is proven identical."
        );
    }
    if args.ignore_times {
        bail!(
            "move does not support --ignore-times: move already \
             transfers every file unconditionally (a compare-mode \
             skip before the source-delete could lose data), so the \
             flag adds nothing. Use `blit move --checksum` to skip \
             only files whose content is proven identical."
        );
    }
    if args.size_only {
        bail!(
            "move does not support --size-only: a same-size file \
             whose content changed would be skipped during the \
             transfer and then permanently removed by the \
             source-delete step. Use `blit move --checksum` for a \
             content-verified move, or plain `blit move` (which \
             transfers every file unconditionally)."
        );
    }
    Ok(())
}

/// EXCLUDE_CASE_MATCHING slice 2 (AC-3, AC-4, AC-5, AC-9): the line about
/// capital letters this run shows, if any. None when a case mode was typed
/// — `--ignore-case`, or `--match-case`, which changes no matching and
/// says the operator knows (Q9) — none with `-y`, and none when no pattern
/// holds a letter. `mirror` shows it in its question; a run that asks
/// nothing prints it as a note.
///
/// cr-ecm4-3: `resolved` is what this run's excludes resolved to; whether
/// a pattern holds a letter is asked of it, so an exclude just reported as
/// unable to match anything does not bring the line. The line itself is
/// one fixed sentence (owner ruling 2026-11-27, [`filter::case_note`]).
fn case_note(args: &TransferArgs, resolved: &filter::ResolvedExcludes) -> Option<String> {
    if args.ignore_case || args.match_case || args.yes {
        return None;
    }
    // cr-ecm3-5: a list of names overrides every pattern (`--files-from`,
    // and the list of files a retry sends again): the patterns then name
    // nothing in this run, and a line about them would mislead.
    if args.files_from.is_some() || args.retry_only.is_some() || args.retry_only_raw.is_some() {
        return None;
    }
    filter::case_note(resolved, &args.include).map(str::to_owned)
}

/// cr-ecm5-6: the line a `mirror --delete-scope all` shows in place of
/// the one about capital letters, when it has a filter of any kind.
/// Under that scope a filter chooses what is COPIED and nothing else:
/// every destination entry the filtered source does not hold is deleted,
/// the ones an `--exclude` names included. The line about capital letters
/// says which names a pattern "matches", which reads as which names are
/// kept — and under this scope none are: with `--exclude '*Cache'` it
/// appeared as usual and the mirror deleted the destination's own
/// `caseCache`. `None` with `-y`, like every line of the question.
fn delete_scope_note(args: &TransferArgs, mode: TransferKind) -> Option<String> {
    let filtered = !args.exclude.is_empty()
        || !args.include.is_empty()
        || args.files_from.is_some()
        || args.min_size.is_some()
        || args.max_size.is_some()
        || args.min_age.is_some()
        || args.max_age.is_some();
    (mode.is_mirror() && args.delete_scope_all() && filtered && !args.yes)
        .then(|| DELETE_SCOPE_ALL_NOTE.to_string())
}

/// What [`delete_scope_note`] says.
const DELETE_SCOPE_ALL_NOTE: &str = "--delete-scope all: the filter chooses what is copied, not \
     what is kept; destination entries it leaves out are deleted too.";

/// retry-asks-again: what a command says before it starts — its warnings,
/// then for `mirror` (not a dry run) and `move` the question before the
/// deletion, and otherwise the note about capital letters — said ONCE,
/// when the command starts (`run_command`), before its first attempt; and
/// the command marked so that no attempt `--retry` makes, nor any part of
/// a `jobs retry`, says or asks it again: the answer serves them all. Each
/// attempt asked again, so with the answer piped in the second read the
/// end of the input and stopped the command, and at a terminal the user
/// was asked again partway through the run. `Ok(false)`: the answer was
/// no, and nothing is to be done.
pub(crate) fn say_before_starting(
    args: &mut TransferArgs,
    mode: TransferKind,
    is_move: bool,
) -> Result<bool> {
    let prepared = select_route(args, mode, is_move)?;
    let go_ahead = before_starting(
        args,
        mode,
        is_move,
        &prepared.src_display,
        &prepared.dst_display,
    )?;
    args.said_before_starting = true;
    Ok(go_ahead)
}

/// What [`say_before_starting`] says, in its order: the warnings first, so
/// that the question is answered knowing them. `Ok(false)` when the answer
/// to the question is no.
fn before_starting(
    args: &TransferArgs,
    mode: TransferKind,
    is_move: bool,
    src_display: &str,
    dst_display: &str,
) -> Result<bool> {
    warn_if_dropping_windows_metadata(args);
    if is_move {
        // Prompt for confirmation before move (which deletes source)
        let prompt = format!(
            "Move will transfer '{}' to '{}' and delete the source. Continue?",
            src_display, dst_display
        );
        return confirm_destructive_operation(None, &prompt, args.yes);
    }
    let resolved_excludes = warn_unmatchable_excludes(args, src_display);

    // For mirror operations, prompt unless --yes or --dry-run. The line
    // about capital letters is part of the question when one is asked,
    // and a note on stderr when none is (`copy`, a dry run): AC-3, AC-9.
    // cr-ecm5-6: under `--delete-scope all` a filter protects nothing at
    // the destination, and the question says that instead.
    let case_note = delete_scope_note(args, mode).or_else(|| case_note(args, &resolved_excludes));
    if mode.is_mirror() && !args.dry_run {
        let prompt = format!(
            "Mirror will delete extraneous files at destination '{}'. Continue?",
            dst_display
        );
        return confirm_destructive_operation(case_note.as_deref(), &prompt, args.yes);
    }
    if let Some(note) = &case_note {
        eprintln!("blit: {note}");
    }
    Ok(true)
}

/// The question `mirror` and `move` ask before they delete: yes goes
/// ahead, no stops with nothing done, and with nobody to answer the
/// command fails and names `-y` ([`crate::confirm::confirm`], AC-10).
/// `note` is printed on its own line just before the question.
fn confirm_destructive_operation(
    note: Option<&str>,
    message: &str,
    skip_prompt: bool,
) -> Result<bool> {
    crate::confirm::confirm(note, message, skip_prompt, "-y")
}

struct PreparedTransferRoute {
    route: TransferRoute,
    pre_resolve_display: String,
    src_display: String,
    dst_display: String,
    /// The source goes under the destination by its name (cr-ecm13-2).
    nested: bool,
}

fn prepare_transfer_route(
    args: &TransferArgs,
    mode: TransferKind,
    is_move: bool,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<PreparedTransferRoute> {
    lifecycle_trace.record("transfer_route_select_begin", None);
    let prepared = select_route(args, mode, is_move);
    // cr-ecm13-2: the run's record keeps where it wrote, for its retry.
    if let (Ok(prepared), Some(run)) = (&prepared, &args.run) {
        run.note_destination_nested(prepared.nested);
    }

    match &prepared {
        Ok(prepared) => {
            match &prepared.route {
                TransferRoute::LocalToRemote { .. } => {
                    lifecycle_trace.attach_initiator_role(SessionPhaseRole::Source);
                }
                TransferRoute::RemoteToLocal { .. }
                | TransferRoute::RemoteToRemoteDelegated { .. } => {
                    lifecycle_trace.attach_initiator_role(SessionPhaseRole::Destination);
                }
                TransferRoute::LocalToLocal { .. } => {}
            }
            lifecycle_trace.record(
                "transfer_route_select_end",
                Some(TransferLifecycleOutcome::Success),
            );
        }
        Err(err) => lifecycle_trace.record(
            "transfer_route_select_end",
            Some(blit_core::remote::transfer::outcome_for_report(err)),
        ),
    }
    prepared
}

/// The route a command's endpoints select, with the checks that belong to
/// the pair of them. Nothing is recorded and nothing is contacted, so it
/// can be asked before a command is allowed to run at all
/// ([`refuse_unrunnable`]) as well as where it is dispatched.
fn select_route(
    args: &TransferArgs,
    mode: TransferKind,
    is_move: bool,
) -> Result<PreparedTransferRoute> {
    let src_endpoint = parse_transfer_endpoint(&args.source)?;
    let raw_dst = parse_transfer_endpoint(&args.destination)?;
    let pre_resolve_display = display_endpoint(&raw_dst);
    // cr-ecm13-2: a retry is told where the run it retries wrote, and
    // does not ask the filesystem again — the first run may have made the
    // very directory the answer turns on.
    let nested = args.destination_nested.unwrap_or_else(|| {
        blit_core::transfers::resolution::destination_nests(
            &args.source,
            &args.destination,
            &raw_dst,
        )
    });
    let dst_endpoint =
        blit_core::transfers::resolution::resolve_destination_as(nested, &src_endpoint, raw_dst);
    let src_display = display_endpoint(&src_endpoint);
    let dst_display = display_endpoint(&dst_endpoint);
    let route = select_transfer_route(src_endpoint, dst_endpoint, mode);
    match &route {
        TransferRoute::LocalToLocal { src, dst, .. } => {
            blit_core::transfers::resolution::validate_local_transfer_roots(src, dst, is_move)?;
        }
        TransferRoute::RemoteToRemoteDelegated { src, dst, .. } if is_move => {
            blit_core::transfers::resolution::validate_remote_move_endpoints(src, dst)?;
        }
        _ => {}
    }
    Ok(PreparedTransferRoute {
        route,
        pre_resolve_display,
        src_display,
        dst_display,
        nested,
    })
}

/// retry-pull-lands-deeper: settle, ONCE and before the command's first
/// attempt, whether it puts its source under the destination by its name
/// ([`blit_core::transfers::resolution::destination_nests`]). For a
/// destination on this machine typed without a `/` that is asked of the
/// disk — is a directory there now — and the command's first attempt may
/// make that very directory: a pull cut off and tried again by `--retry`
/// asked once more, found the directory its first attempt had made, and
/// wrote the whole tree a second time one level deeper. Every attempt of
/// the command, every part of it and every refusal asked before it
/// (`refuse_unrunnable`) reads this one answer; a `jobs retry` is given
/// the answer of the run it retries, and keeps it.
///
/// An endpoint that cannot be read is left for the refusals to name.
pub(crate) fn settle_destination(args: &mut TransferArgs) {
    if args.destination_nested.is_some() {
        return;
    }
    if let Ok(destination) = parse_transfer_endpoint(&args.destination) {
        args.destination_nested = Some(blit_core::transfers::resolution::destination_nests(
            &args.source,
            &args.destination,
            &destination,
        ));
    }
}

/// cr-ecm4-4: refuse a command for what it SAYS — its endpoints, its
/// options and its filter — before anything is kept of it. `run_command`
/// asks this before a run is recorded, a job saved (`--save`) or a job
/// exported (`--export`); the same checks stand where the command is
/// dispatched.
///
/// A job is saved before its command runs, so that one which fails on the
/// day — a host that is down, a source not mounted — can be run again.
/// But a command refused for its own words can never run, and saving it
/// REPLACED a working job of that name: `move --ignore-case --save
/// nightly`, and a mirror whose pattern file held `[aé].txt`, each left
/// `jobs run nightly` failing where it had worked (cr-ecm3-2 had closed
/// this for `move`'s filters only).
pub(crate) fn refuse_unrunnable(
    args: &TransferArgs,
    mode: TransferKind,
    is_move: bool,
) -> Result<()> {
    let prepared = select_route(args, mode, is_move)?;
    if is_move {
        reject_move_options(args)?;
        reject_unsupported_checker_pin(args, &prepared.route)?;
        reject_unsupported_for_route(args, &prepared.route)?;
        // move-refusal-late: and a source on this machine the move could
        // never remove — before a job is saved or a run recorded.
        refuse_a_local_move_source(&prepared.route)
    } else {
        reject_transfer_options(args, mode, &prepared.route)
    }
}

/// cr-uv2-1, cr-r46-6, move-refusal-late: a move's source on this machine
/// that its removal could never take — a link, `..`, a root, one in a
/// directory this user may not write
/// ([`blit_core::moved::refuse_a_local_source_a_move_cannot_remove`]) — is
/// refused before the question is asked, a job saved or a run recorded,
/// and so before anything is copied. It was asked where the move was
/// dispatched, after the question and the save. A source on a daemon is
/// that daemon's to refuse, when the move's session opens.
fn refuse_a_local_move_source(route: &TransferRoute) -> Result<()> {
    match route {
        TransferRoute::LocalToLocal { src, .. } | TransferRoute::LocalToRemote { src, .. } => {
            blit_core::moved::refuse_a_local_source_a_move_cannot_remove(src)
        }
        TransferRoute::RemoteToLocal { .. } | TransferRoute::RemoteToRemoteDelegated { .. } => {
            Ok(())
        }
    }
}

/// The transfer's summary. closed-output-endings: it is held from here
/// until the run's record is written (`run_command` releases it), so a
/// summary that has been seen tells of a run that is listed and can be
/// retried — and one whose output is closed loses nothing of its record.
pub(super) fn render_result(
    lifecycle_trace: &TransferLifecycleTrace,
    render: impl FnOnce() -> Result<()>,
) -> Result<()> {
    lifecycle_trace.record("result_render_begin", None);
    crate::output::hold();
    let result = render();
    lifecycle_trace.record(
        "result_render_end",
        Some(crate::lifecycle_result_outcome(&result)),
    );
    result
}

/// pfc-5: the verb's exit status carries the per-file failure report's
/// verdict — `ExitCode::SUCCESS` when every file landed,
/// [`failures::EXIT_PARTIAL_FAILURE`] when the operation completed with
/// files that did not. A session that faulted still returns `Err` and
/// keeps its existing status.
pub async fn run_transfer(
    ctx: &AppContext,
    args: &TransferArgs,
    mode: TransferKind,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<ExitCode> {
    lifecycle_trace.record("transfer_dispatch_begin", None);
    // win-1: boxed — every route arm below holds a whole session (and
    // its retry passes), far too much for a debug main-thread frame.
    let result = Box::pin(run_transfer_inner(ctx, args, mode, lifecycle_trace)).await;
    lifecycle_trace.record(
        "transfer_dispatch_end",
        Some(crate::lifecycle_result_outcome(&result)),
    );
    result
}

async fn run_transfer_inner(
    ctx: &AppContext,
    args: &TransferArgs,
    mode: TransferKind,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<ExitCode> {
    let PreparedTransferRoute {
        route,
        pre_resolve_display,
        src_display,
        dst_display,
        nested: _,
    } = prepare_transfer_route(args, mode, false, lifecycle_trace)?;

    let operation = match mode {
        TransferKind::Copy => "copy",
        TransferKind::Mirror => "mirror",
    };

    // Every refusal comes before any banner, warning or question — and,
    // asked by `run_command` too, before a job is saved (cr-ecm4-4).
    reject_transfer_options(args, mode, &route)?;

    // retry-asks-again: said once, when the command started
    // (`say_before_starting`); said here only by an attempt that was not.
    if !args.said_before_starting
        && !before_starting(args, mode, false, &src_display, &dst_display)?
    {
        return Ok(ExitCode::SUCCESS);
    }

    // Banner goes to stderr so stdout stays reserved for the summary /
    // JSON output. Version dropped — `blit --version` is the right place
    // for that, not every invocation.
    if !args.json {
        eprintln!("starting {} {} -> {}", operation, src_display, dst_display);
        if args.verbose && dst_display != pre_resolve_display {
            eprintln!(
                "  (destination resolved by rsync trailing-slash rule: {} -> {})",
                pre_resolve_display, dst_display
            );
        }
    }

    match route {
        TransferRoute::LocalToLocal { src, dst, mirror } => {
            // TREE_FIDELITY D3 (`tf-5e`): a link typed as itself is there,
            // wherever it leads.
            refuse_a_source_not_as_typed(&src)?;
            // ssc-6: the main pass defers its output so the retry passes
            // (D-2026-09-28-1/-3) run before the one final summary; a retry
            // pass never mirror-deletes (the main pass planned deletions
            // from its complete source set, shielding the failed paths).
            // cr-ssc6-2: the operation the user sees is every pass plus the
            // waits between them, so the reported duration spans all of it.
            let operation_started = std::time::Instant::now();
            let mut summary =
                local::run_local_transfer_quiet(ctx, args, &src, &dst, mirror, lifecycle_trace)
                    .await?;
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_local(&summary),
                |pass_args| {
                    let src = src.clone();
                    let dst = dst.clone();
                    async move {
                        let pass = local::run_local_transfer_quiet(
                            ctx,
                            &pass_args,
                            &src,
                            &dst,
                            false,
                            lifecycle_trace,
                        )
                        .await?;
                        Ok(retry::PassResult {
                            files_transferred: pass.copied_files as u64,
                            bytes_transferred: pass.total_bytes,
                            directories_made: pass.directories_made,
                            links_made: pass.links_made,
                            failures: retry::PassFailures::from_local(&pass),
                            not_carried: pass.not_carried,
                            in_stream_carrier_used: false,
                            files_resumed: 0,
                        })
                    }
                },
            )
            .await?;
            fold_local_retry(&mut summary, &retry, operation_started);
            log_run_end(
                args,
                crate::run_log::totals_from_local(&summary),
                retry.interrupted,
            );
            if let Some(run) = &args.run {
                for line in crate::run_log::local_details(&summary) {
                    run.note(line);
                }
            }
            render_result(lifecycle_trace, || {
                local::print_local_transfer_summary(
                    ctx,
                    args,
                    mirror,
                    &summary,
                    summary.duration,
                    &src,
                    &dst,
                    retry.final_failures.unretried,
                    None,
                )
            })?;
            if retry.interrupted {
                sayln!("{}", retry::INTERRUPTED_NOTE);
                return Ok(ExitCode::from(retry::INTERRUPTED_EXIT));
            }
            // TREE_FIDELITY D9 (slice 4): and 2 when anything was not
            // carried — LIST_JOBS rule 5: or an entry of a list's job was
            // skipped.
            let skipped = summary.selection.as_ref().map_or(0, |run| run.skipped);
            Ok(exit_for_outcome(
                summary.files_failed,
                summary.not_carried.total().saturating_add(skipped),
            ))
        }
        TransferRoute::LocalToRemote { src, dst, mirror } => {
            refuse_a_source_not_as_typed(&src)?;
            let mut state = remote::run_remote_push_transfer_deferred(
                args,
                src.clone(),
                dst.clone(),
                mirror,
                false, // not a move — the copy compare mapping (win-4)
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_summary(&state.summary),
                |pass_args| {
                    let src = src.clone();
                    let dst = dst.clone();
                    async move {
                        let pass = remote::run_remote_push_transfer_deferred(
                            &pass_args,
                            src,
                            dst,
                            false,
                            false, // not a move
                            ctx.perf_history_enabled,
                            lifecycle_trace,
                        )
                        .await?;
                        Ok(retry::PassResult {
                            files_transferred: pass.summary.files_transferred,
                            bytes_transferred: pass.summary.bytes_transferred,
                            directories_made: pass.summary.directories_made,
                            links_made: pass.summary.links_made,
                            failures: retry::PassFailures::from_summary(&pass.summary),
                            not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                &pass.summary.not_carried,
                            ),
                            in_stream_carrier_used: pass.summary.in_stream_carrier_used,
                            files_resumed: pass.summary.files_resumed,
                        })
                    }
                },
            )
            .await?;
            retry.fold_into_summary(&mut state.summary);
            log_run_end(
                args,
                blit_core::run_log::RunTotals::from(&state.summary),
                retry.interrupted,
            );
            render_result(lifecycle_trace, || {
                remote::print_deferred_push_result(
                    args,
                    &state,
                    retry.final_failures.unretried,
                    None,
                );
                Ok(())
            })?;
            if retry.interrupted {
                sayln!("{}", retry::INTERRUPTED_NOTE);
                return Ok(ExitCode::from(retry::INTERRUPTED_EXIT));
            }
            Ok(exit_for_outcome(
                state.summary.files_failed,
                not_carried_total(&state.summary.not_carried),
            ))
        }
        TransferRoute::RemoteToLocal { src, dst, mirror } => {
            let mut state = remote::run_remote_pull_transfer_deferred(
                args,
                src.clone(),
                &dst,
                mirror,
                false, // not a move — source survives
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_summary(&state.summary),
                |pass_args| {
                    let src = src.clone();
                    let dst = dst.clone();
                    async move {
                        let pass = remote::run_remote_pull_transfer_deferred(
                            &pass_args,
                            src,
                            &dst,
                            false,
                            false,
                            ctx.perf_history_enabled,
                            lifecycle_trace,
                        )
                        .await?;
                        Ok(retry::PassResult {
                            files_transferred: pass.summary.files_transferred,
                            bytes_transferred: pass.summary.bytes_transferred,
                            directories_made: pass.summary.directories_made,
                            links_made: pass.summary.links_made,
                            failures: retry::PassFailures::from_summary(&pass.summary),
                            not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                &pass.summary.not_carried,
                            ),
                            in_stream_carrier_used: pass.summary.in_stream_carrier_used,
                            files_resumed: pass.summary.files_resumed,
                        })
                    }
                },
            )
            .await?;
            retry.fold_into_summary(&mut state.summary);
            log_run_end(
                args,
                blit_core::run_log::RunTotals::from(&state.summary),
                retry.interrupted,
            );
            render_result(lifecycle_trace, || {
                remote::print_deferred_pull_result(
                    args,
                    &state,
                    retry.final_failures.unretried,
                    None,
                );
                Ok(())
            })?;
            if retry.interrupted {
                sayln!("{}", retry::INTERRUPTED_NOTE);
                return Ok(ExitCode::from(retry::INTERRUPTED_EXIT));
            }
            Ok(exit_for_outcome(
                state.summary.files_failed,
                not_carried_total(&state.summary.not_carried),
            ))
        }
        TransferRoute::RemoteToRemoteDelegated { src, dst, mirror } => {
            // ssc-6: `--detach` hands the transfer to the daemon and exits
            // before any summary exists, so there is nothing to retry; the
            // deferred run below is the attached path only.
            // cr-ssc6-3: say once that a detached job gets no retry passes
            // rather than accept `--retries` silently.
            if let Some(notice) = retry::detach_retry_notice(args) {
                eprintln!("{notice}");
            }
            let mut state = remote_remote_direct::run_remote_to_remote_direct_deferred(
                args,
                src.clone(),
                dst.clone(),
                mirror,
                false, /* not a move */
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            if !args.detach {
                let retry = retry::run_retry_passes(
                    args,
                    retry::PassFailures::from_delegated(&state),
                    |pass_args| {
                        let src = src.clone();
                        let dst = dst.clone();
                        async move {
                            let pass = remote_remote_direct::run_remote_to_remote_direct_deferred(
                                &pass_args,
                                src,
                                dst,
                                false,
                                false,
                                ctx.perf_history_enabled,
                                lifecycle_trace,
                            )
                            .await?;
                            Ok(retry::PassResult {
                                files_transferred: pass.summary.files_transferred,
                                bytes_transferred: pass.summary.bytes_transferred,
                                directories_made: pass.summary.directories_made,
                                links_made: pass.summary.links_made,
                                failures: retry::PassFailures::from_delegated(&pass),
                                not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                    &pass.summary.not_carried,
                                ),
                                // The delegated wire carries the carrier fact as
                                // `tcp_fallback_used` and no resume count.
                                in_stream_carrier_used: pass.summary.tcp_fallback_used,
                                files_resumed: 0,
                            })
                        }
                    },
                )
                .await?;
                retry.fold_into_delegated(&mut state.summary);
                log_run_end(
                    args,
                    crate::run_log::totals_from_delegated(&state.summary),
                    retry.interrupted,
                );
                render_result(lifecycle_trace, || {
                    remote_remote_direct::print_deferred_delegated_result(
                        args,
                        &state,
                        retry.final_failures.unretried,
                        None,
                    );
                    Ok(())
                })?;
                if retry.interrupted {
                    sayln!("{}", retry::INTERRUPTED_NOTE);
                    return Ok(ExitCode::from(retry::INTERRUPTED_EXIT));
                }
            }
            // (A detached run printed its own acknowledgement inside the
            // inner function and returned an empty summary.)
            // cr-pfc4-1's accessor: the delegated re-encode is a second
            // summary message, so the count is read through it rather than
            // off a `TransferSummary`.
            Ok(exit_for_outcome(
                state.files_failed(),
                not_carried_total(&state.summary.not_carried),
            ))
        }
    }
}

/// TREE_FIDELITY D9 (slice 4): how many entries a wire summary says were not
/// carried.
fn not_carried_total(counts: &[blit_core::generated::NotCarriedCount]) -> u64 {
    blit_core::not_carried::NotCarriedCounts::from_wire(counts).total()
}

/// Move's status is `ExitCode::SUCCESS` or an `Err`: the source-deletion
/// gate refuses the whole verb while any file failed to land (Q1(b)), so
/// a completed move never carries per-file failures to report.
pub async fn run_move(
    ctx: &AppContext,
    args: &TransferArgs,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<ExitCode> {
    lifecycle_trace.record("transfer_dispatch_begin", None);
    // win-1: boxed for the same reason as `run_transfer`.
    let result = Box::pin(run_move_inner(ctx, args, lifecycle_trace)).await;
    lifecycle_trace.record(
        "transfer_dispatch_end",
        Some(crate::lifecycle_result_outcome(&result)),
    );
    result
}

async fn run_move_inner(
    ctx: &AppContext,
    args: &TransferArgs,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<ExitCode> {
    let PreparedTransferRoute {
        route,
        pre_resolve_display,
        src_display,
        dst_display,
        nested: _,
    } = prepare_transfer_route(args, TransferKind::Copy, true, lifecycle_trace)?;
    // What `move` refuses for its options alone — asked by `run_command`
    // too, before a job is saved (cr-ecm4-4).
    reject_move_options(args)?;

    // cr-ls1-12: before the warning and, critically, before the prompt that
    // asks the operator to authorise deleting the source.
    reject_unsupported_checker_pin(args, &route)?;
    reject_unsupported_for_route(args, &route)?;
    // move-refusal-late: a source the removal could never take, before the
    // question (asked by `run_command` too, before a job is saved).
    refuse_a_local_move_source(&route)?;

    // retry-asks-again: the warning and the question before the source is
    // deleted, said once, when the command started (`say_before_starting`);
    // said here only by an attempt that was not.
    if !args.said_before_starting
        && !before_starting(args, TransferKind::Copy, true, &src_display, &dst_display)?
    {
        return Ok(ExitCode::SUCCESS);
    }

    if !args.json {
        eprintln!("starting move {} -> {}", src_display, dst_display);
        if args.verbose && dst_display != pre_resolve_display {
            eprintln!(
                "  (destination resolved by rsync trailing-slash rule: {} -> {})",
                pre_resolve_display, dst_display
            );
        }
    }

    match route {
        TransferRoute::LocalToLocal {
            src: src_path,
            dst: dst_path,
            ..
        } => {
            refuse_a_source_not_as_typed(&src_path)?;
            // cr-uv2-1, as a move from a daemon refuses it: `link/` is what
            // the link points to to the transfer and a link to the removal,
            // which never goes through one. cr-r46-6: and so is every source
            // the removal cannot take — `..`, a root — refused before
            // anything is copied. TREE_FIDELITY D3 (`tf-5e`): `link`, typed
            // as itself, is the link the move carries and removes. `.` is
            // moved by what is in it. move-refusal-late: asked before the
            // question (`refuse_a_local_move_source`).
            // R46-F1 (data-loss): pass `mirror=false` here. `move`
            // means "copy + delete source," NOT "purge unrelated
            // destination entries."
            //
            // R49-F3: use the deferred-output variant so the
            // "success" summary doesn't hit stdout until AFTER the
            // source-delete decision. Pre-fix, run_local_transfer
            // emitted the JSON/human summary before returning, so
            // a subsequent unreadable-paths refusal would exit
            // non-zero while stdout already contained a
            // "successful copy" document.
            // cr-ssc6-2: the operation the user sees is every pass plus the
            // waits between them, so the reported duration spans all of it.
            let operation_started = std::time::Instant::now();
            let mut summary =
                local::run_local_transfer_deferred(ctx, args, &src_path, &dst_path, false).await?;
            // local-move-loses-uncarried: each session's ticket for what it
            // sent, as from a daemon (cr-uv3-1); the removal below presents
            // them all.
            let sent_tickets = std::sync::Mutex::new(vec![summary.source_ticket.clone()]);
            // ssc-6: retry the failed files before the source-delete
            // decision, so a file that lands on retry is moved and only a
            // persistent failure refuses the verb.
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_local(&summary),
                |pass_args| {
                    let src = src_path.clone();
                    let dst = dst_path.clone();
                    let sent_tickets = &sent_tickets;
                    async move {
                        let pass =
                            local::run_local_transfer_deferred(ctx, &pass_args, &src, &dst, false)
                                .await?;
                        sent_tickets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(pass.source_ticket.clone());
                        Ok(retry::PassResult {
                            files_transferred: pass.copied_files as u64,
                            bytes_transferred: pass.total_bytes,
                            directories_made: pass.directories_made,
                            links_made: pass.links_made,
                            failures: retry::PassFailures::from_local(&pass),
                            not_carried: pass.not_carried,
                            in_stream_carrier_used: false,
                            files_resumed: 0,
                        })
                    }
                },
            )
            .await?;
            fold_local_retry(&mut summary, &retry, operation_started);
            // 2026-10-07 defect (b): Ctrl-C stopped the retries; the files
            // that did not land keep the source, and the gate below names them.
            if retry.interrupted {
                eprintln!("{}", retry::INTERRUPTED_NOTE);
            }
            log_run_end(
                args,
                crate::run_log::totals_from_local(&summary),
                retry.interrupted,
            );
            if let Some(run) = &args.run {
                for line in crate::run_log::local_details(&summary) {
                    run.note(line);
                }
            }

            // pfc-5 / Q1(b), cr-r50-6: the source stays while anything is
            // STILL failed once the retries are done — a file the
            // destination could not write, and an entry the source could
            // not read (a directory, a file gone, a time that could not be
            // read), each a failure of the run (unreadable-dir-exit-0,
            // TRANSFER_RULINGS T1) — the one gate a push reads, by the same
            // facts. A scan not read whole keeps its source by it: what no
            // pass read is still failed, by its name or counted as not
            // retried. (R47-F4: what was not read is never removed.)
            //
            // The first pass's list of what it could not read was a gate of
            // its own, read past the retries: an entry a retry landed kept
            // the source, exit 1, and one whose time could not be read was
            // called "scan was incomplete".
            let source = src_path.display().to_string();
            let outcome = match refuse_source_delete_on_failures(
                &source,
                summary.files_failed,
                &summary.failures,
                &summary.clashes,
            ) {
                Err(kept) => SourceOutcome::Kept(kept),
                // local-move-loses-uncarried: of what stands at the source,
                // only what the sessions sent — by the account they kept,
                // and the rule a daemon's removal follows. It was
                // `remove_dir_all` of the whole source: links, special files
                // and empty directories went with the files that were
                // copied, and the move ended well.
                Ok(()) => match remove_local_source(&src_path, sent_tickets).await {
                    Ok(_) => {
                        note_source_removed(args, &source);
                        SourceOutcome::Removed
                    }
                    Err(left) => SourceOutcome::Left(left),
                },
            };

            // R49-F3: the deferred summary comes once the source's fate is
            // known. move-leftover-no-report: and it comes whatever that
            // is — the transfer the move made, as a copy reports it, with
            // what it left at its source in the one document — and then
            // the error that names what stayed. A move that left anything
            // printed no summary, and no document at all.
            render_result(lifecycle_trace, || {
                local::print_local_transfer_summary(
                    ctx,
                    args,
                    false,
                    &summary,
                    summary.duration,
                    &src_path,
                    &dst_path,
                    retry.final_failures.unretried,
                    Some(&outcome.fields(&source)),
                )
            })?;
            outcome.finish()
        }
        TransferRoute::RemoteToLocal {
            src: remote,
            dst: dst_path,
            ..
        } => {
            // move_verb=true: the move compare mapping transfers
            // unconditionally (review otp-10a F1, mirrored on pull at
            // otp-10b-2). pull-move-unread-dir-copies-nothing: what the
            // source could not read is a failure of the run, as on a
            // push — tried again below, and the gate keeps the source
            // while it is still failed.
            // R51-F4: defer output so a failure during the
            // remote-source delete doesn't leave a success-looking
            // transfer summary on stdout.
            let mut state = remote::run_remote_pull_transfer_deferred(
                args,
                remote.clone(),
                &dst_path,
                false,
                true,
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            // cr-uv3-1: each session's ticket for what the daemon sent in
            // it; the removal below presents them all.
            let sent_tickets = std::sync::Mutex::new(vec![state.summary.source_ticket.clone()]);
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_summary(&state.summary),
                |pass_args| {
                    let remote = remote.clone();
                    let dst = dst_path.clone();
                    let sent_tickets = &sent_tickets;
                    async move {
                        let pass = remote::run_remote_pull_transfer_deferred(
                            &pass_args,
                            remote,
                            &dst,
                            false,
                            true,
                            ctx.perf_history_enabled,
                            lifecycle_trace,
                        )
                        .await?;
                        sent_tickets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(pass.summary.source_ticket.clone());
                        Ok(retry::PassResult {
                            files_transferred: pass.summary.files_transferred,
                            bytes_transferred: pass.summary.bytes_transferred,
                            directories_made: pass.summary.directories_made,
                            links_made: pass.summary.links_made,
                            failures: retry::PassFailures::from_summary(&pass.summary),
                            not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                &pass.summary.not_carried,
                            ),
                            in_stream_carrier_used: pass.summary.in_stream_carrier_used,
                            files_resumed: pass.summary.files_resumed,
                        })
                    }
                },
            )
            .await?;
            retry.fold_into_summary(&mut state.summary);
            // 2026-10-07 defect (b): Ctrl-C stopped the retries; the files
            // that did not land keep the source, and the gate below names them.
            if retry.interrupted {
                eprintln!("{}", retry::INTERRUPTED_NOTE);
            }
            log_run_end(
                args,
                blit_core::run_log::RunTotals::from(&state.summary),
                retry.interrupted,
            );

            // pfc-5 / Q1(b): refuse before the remote source is touched.
            let source = format_remote_endpoint(&remote);
            let outcome = match refuse_source_delete_on_failures(
                &source,
                state.summary.files_failed,
                &failures::failures_of(&state.summary),
                &blit_core::remote::transfer::sink::clashes_from_wire(&state.summary.clashes),
            ) {
                Err(kept) => SourceOutcome::Kept(kept),
                // Delete remote source: the path the session read
                // (cr-uv2-1), and of what stands there only what the
                // sessions sent (cr-uv3-1).
                Ok(()) => {
                    let sent_tickets = sent_tickets
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match delete_remote_path(&remote, sent_tickets).await {
                        Ok(_) => {
                            note_source_removed(args, &source);
                            SourceOutcome::Removed
                        }
                        Err(left) => SourceOutcome::Left(left),
                    }
                }
            };
            // move-leftover-no-report: the summary whatever became of the
            // source, then the error that names what stayed.
            render_result(lifecycle_trace, || {
                remote::print_deferred_pull_result(
                    args,
                    &state,
                    retry.final_failures.unretried,
                    Some(&outcome.fields(&source)),
                );
                Ok(())
            })?;
            outcome.finish()
        }
        TransferRoute::LocalToRemote {
            src: src_path,
            dst: remote,
            ..
        } => {
            refuse_a_source_not_as_typed(&src_path)?;
            // cr-uv2-1, cr-r46-6, as on every route: a source the removal
            // cannot take is refused before anything is copied — before the
            // question (move-refusal-late, `refuse_a_local_move_source`).
            // Push uses local-source scanning on the CLI side,
            // which routes through spawn_manifest_task's unreadable
            // accumulator and surfaces failures pre-transfer.
            // R51-F4: defer output so a failure during the
            // local-source delete doesn't leave a success-looking
            // transfer summary on stdout.
            let mut state = remote::run_remote_push_transfer_deferred(
                args,
                src_path.clone(),
                remote.clone(),
                false,
                true, // move: the move compare mapping
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            // local-move-loses-uncarried: this end is the source of every
            // session, and keeps the account of what each sent; the
            // removal below presents their tickets.
            let sent_tickets = std::sync::Mutex::new(vec![state.summary.source_ticket.clone()]);
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_summary(&state.summary),
                |pass_args| {
                    let src = src_path.clone();
                    let remote = remote.clone();
                    let sent_tickets = &sent_tickets;
                    async move {
                        let pass = remote::run_remote_push_transfer_deferred(
                            &pass_args,
                            src,
                            remote,
                            false,
                            true, // move
                            ctx.perf_history_enabled,
                            lifecycle_trace,
                        )
                        .await?;
                        sent_tickets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(pass.summary.source_ticket.clone());
                        Ok(retry::PassResult {
                            files_transferred: pass.summary.files_transferred,
                            bytes_transferred: pass.summary.bytes_transferred,
                            directories_made: pass.summary.directories_made,
                            links_made: pass.summary.links_made,
                            failures: retry::PassFailures::from_summary(&pass.summary),
                            not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                &pass.summary.not_carried,
                            ),
                            in_stream_carrier_used: pass.summary.in_stream_carrier_used,
                            files_resumed: pass.summary.files_resumed,
                        })
                    }
                },
            )
            .await?;
            retry.fold_into_summary(&mut state.summary);
            // 2026-10-07 defect (b): Ctrl-C stopped the retries; the files
            // that did not land keep the source, and the gate below names them.
            if retry.interrupted {
                eprintln!("{}", retry::INTERRUPTED_NOTE);
            }
            log_run_end(
                args,
                blit_core::run_log::RunTotals::from(&state.summary),
                retry.interrupted,
            );

            // pfc-5 / Q1(b): refuse before the local source is removed.
            let source = src_path.display().to_string();
            let outcome = match refuse_source_delete_on_failures(
                &source,
                state.summary.files_failed,
                &failures::failures_of(&state.summary),
                &blit_core::remote::transfer::sink::clashes_from_wire(&state.summary.clashes),
            ) {
                Err(kept) => SourceOutcome::Kept(kept),
                // Delete the local source: what the sessions sent, and
                // nothing else (local-move-loses-uncarried — it was
                // `remove_dir_all`, as on the local route).
                Ok(()) => match remove_local_source(&src_path, sent_tickets).await {
                    Ok(_) => {
                        note_source_removed(args, &source);
                        SourceOutcome::Removed
                    }
                    Err(left) => SourceOutcome::Left(left),
                },
            };
            // move-leftover-no-report: the summary whatever became of the
            // source, then the error that names what stayed.
            render_result(lifecycle_trace, || {
                remote::print_deferred_push_result(
                    args,
                    &state,
                    retry.final_failures.unretried,
                    Some(&outcome.fields(&source)),
                );
                Ok(())
            })?;
            outcome.finish()
        }
        TransferRoute::RemoteToRemoteDelegated { src, dst, .. } => {
            // pull-move-unread-dir-copies-nothing: what the source could
            // not read is a failure of the run, tried again below; the
            // gate before delete_remote_path keeps the source while it is
            // still failed (it was a complete scan asked for, R49-F2, and
            // the move copied nothing).
            // R51-F4: defer output so a remote-source delete
            // failure doesn't leave a success-looking delegated
            // summary on stdout.
            // cr-ssc6-3: say once that a detached job gets no retry passes
            // rather than accept `--retries` silently.
            if let Some(notice) = retry::detach_retry_notice(args) {
                eprintln!("{notice}");
            }
            let mut state = remote_remote_direct::run_remote_to_remote_direct_deferred(
                args,
                src.clone(),
                dst.clone(),
                false,
                true,
                ctx.perf_history_enabled,
                lifecycle_trace,
            )
            .await?;
            // cr-uv3-1: as from a daemon to this machine — the source
            // daemon's ticket comes back through the one that pulled.
            let sent_tickets = std::sync::Mutex::new(vec![state.summary.source_ticket.clone()]);
            let retry = retry::run_retry_passes(
                args,
                retry::PassFailures::from_delegated(&state),
                |pass_args| {
                    let src = src.clone();
                    let dst = dst.clone();
                    let sent_tickets = &sent_tickets;
                    async move {
                        let pass = remote_remote_direct::run_remote_to_remote_direct_deferred(
                            &pass_args,
                            src,
                            dst,
                            false,
                            true,
                            ctx.perf_history_enabled,
                            lifecycle_trace,
                        )
                        .await?;
                        sent_tickets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(pass.summary.source_ticket.clone());
                        Ok(retry::PassResult {
                            files_transferred: pass.summary.files_transferred,
                            bytes_transferred: pass.summary.bytes_transferred,
                            directories_made: pass.summary.directories_made,
                            links_made: pass.summary.links_made,
                            failures: retry::PassFailures::from_delegated(&pass),
                            not_carried: blit_core::not_carried::NotCarriedCounts::from_wire(
                                &pass.summary.not_carried,
                            ),
                            // The delegated wire carries the carrier fact as
                            // `tcp_fallback_used` and no resume count.
                            in_stream_carrier_used: pass.summary.tcp_fallback_used,
                            files_resumed: 0,
                        })
                    }
                },
            )
            .await?;
            retry.fold_into_delegated(&mut state.summary);
            // 2026-10-07 defect (b): Ctrl-C stopped the retries; the files
            // that did not land keep the source, and the gate below names them.
            if retry.interrupted {
                eprintln!("{}", retry::INTERRUPTED_NOTE);
            }
            log_run_end(
                args,
                crate::run_log::totals_from_delegated(&state.summary),
                retry.interrupted,
            );

            // pfc-5 / Q1(b): refuse before the remote source is touched.
            // The delegated re-encode is a second summary message, so the
            // report is read through cr-pfc4-1's accessors.
            let source = format_remote_endpoint(&src);
            let outcome = match refuse_source_delete_on_failures(
                &source,
                state.files_failed(),
                &state.contained_failures(),
                &blit_core::remote::transfer::sink::clashes_from_wire(&state.summary.clashes),
            ) {
                Err(kept) => SourceOutcome::Kept(kept),
                // Delete remote source: the path the session read
                // (cr-uv2-1), and of what stands there only what the
                // sessions sent (cr-uv3-1).
                Ok(()) => {
                    let sent_tickets = sent_tickets
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match delete_remote_path(&src, sent_tickets).await {
                        Ok(_) => {
                            note_source_removed(args, &source);
                            SourceOutcome::Removed
                        }
                        Err(left) => SourceOutcome::Left(left),
                    }
                }
            };
            // move-leftover-no-report: the summary whatever became of the
            // source, then the error that names what stayed.
            render_result(lifecycle_trace, || {
                remote_remote_direct::print_deferred_delegated_result(
                    args,
                    &state,
                    retry.final_failures.unretried,
                    Some(&outcome.fields(&source)),
                );
                Ok(())
            })?;
            outcome.finish()
        }
    }
}

const DROP_WINDOWS_METADATA_WARNING: &str =
    "warning: --drop-windows-metadata permanently discards Windows file attributes and named data streams";

fn warn_if_dropping_windows_metadata(args: &TransferArgs) {
    if args.drop_windows_metadata {
        eprintln!("{DROP_WINDOWS_METADATA_WARNING}");
    }
}

/// cr-ecm5-2: what a route with a daemon in it refuses — `--dry-run`, the
/// `--workers` diagnostic, an endpoint that names no module — asked with
/// every other refusal: before any banner, warning or question, and
/// before a job is saved from the command ([`refuse_unrunnable`]).
///
/// Each route's arm used to ask these itself, after the question and
/// after the save. A remote `mirror -y --workers 1 --save nightly`
/// replaced a working saved copy job and was then refused; a job does not
/// keep that diagnostic option, so `jobs run nightly` ran the mirror and
/// deleted a destination-only file.
fn reject_unsupported_for_route(args: &TransferArgs, route: &TransferRoute) -> Result<()> {
    match route {
        TransferRoute::LocalToLocal { .. } => Ok(()),
        TransferRoute::LocalToRemote { dst, .. } => {
            ensure_remote_push_supported(args)?;
            ensure_remote_destination_supported(dst)
        }
        TransferRoute::RemoteToLocal { src, .. } => {
            ensure_remote_pull_supported(args)?;
            ensure_remote_source_supported(src)
        }
        TransferRoute::RemoteToRemoteDelegated { src, dst, .. } => {
            ensure_remote_source_supported(src)?;
            ensure_remote_destination_supported(dst)?;
            ensure_remote_pull_supported(args)
        }
    }
}

/// cr-ls1-10: refuse a checker pin on routes that cannot honour it.
///
/// Only the local route runs a comparison pool; every wire carrier still
/// diffs sequentially. Accepting `--checkers N` there and running unchanged
/// would silently invalidate whatever measurement the pin was set up to take
/// — and the flag exists ONLY to take measurements, so a pin that quietly
/// does nothing defeats its single purpose. Refusing is the honest failure.
pub(crate) fn reject_unsupported_checker_pin(
    args: &TransferArgs,
    route: &TransferRoute,
) -> Result<()> {
    if args.checkers != 0 && !matches!(route, TransferRoute::LocalToLocal { .. }) {
        bail!(
            "--checkers is a local-route diagnostic and is not implemented for remote transfers; \
             remove it, or run the measurement against a local destination"
        );
    }
    Ok(())
}

/// JOB_LOGS jl-2: give the run's log its final account across every pass,
/// and say when Ctrl-C stopped the retries.
fn log_run_end(args: &TransferArgs, totals: blit_core::run_log::RunTotals, interrupted: bool) {
    if let Some(run) = &args.run {
        run.note_totals(totals);
        if interrupted {
            run.note_interrupted(retry::INTERRUPTED_DETAIL.to_string());
        }
    }
}

/// local-move-loses-uncarried: a move's removal of its source on this
/// machine — what the move's sessions sent, by their tickets, and nothing
/// else (`blit_core::admin::rm::delete_local_path`). Off the runtime's
/// own threads: the removal walks the source.
async fn remove_local_source(
    source: &Path,
    sent_tickets: std::sync::Mutex<Vec<Vec<u8>>>,
) -> Result<u64> {
    let sent_tickets = sent_tickets
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let source = source.to_path_buf();
    tokio::task::spawn_blocking(move || {
        blit_core::admin::rm::delete_local_path(&source, &sent_tickets)
    })
    .await
    .map_err(|join| eyre::eyre!("removing the source: {join}"))?
}

/// JOB_LOGS jl-2: a move removed its source, for the run's log.
fn note_source_removed(args: &TransferArgs, source: &str) {
    if let Some(run) = &args.run {
        run.note_source_removed(source);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    /// cr-ls1-10/-11/-12: a diagnostic pin that silently does nothing is
    /// worse than no pin, because its whole purpose is to make a measurement
    /// trustworthy. Remote routes have no comparison pool, so they refuse —
    /// and they refuse through the DISPATCH, before any banner or
    /// destructive prompt.
    ///
    /// Driven through `run_transfer_inner`/`run_move_inner` rather than the
    /// helper: cr-ls1-11 showed that testing the helper directly leaves the
    /// production call sites unguarded — the reviewer disabled both and the
    /// helper test stayed green. Reaching the gate requires no network,
    /// because it fires before any RPC.
    #[test]
    fn the_dispatch_refuses_a_checker_pin_it_cannot_honour() {
        let runtime = runtime();
        let ctx = AppContext {
            perf_history_enabled: false,
        };
        let trace = TransferLifecycleTrace::disabled();

        for mode in [TransferKind::Copy, TransferKind::Mirror] {
            // `yes: true` so a missing gate would sail past the mirror
            // confirmation instead of blocking the test on stdin — the
            // failure mode we want is a wrong RESULT, not a hang.
            let args = TransferArgs {
                checkers: 4,
                ..gate_args("host:/src/", "/dst/", false, true)
            };
            let error = runtime
                .block_on(run_transfer_inner(&ctx, &args, mode, &trace))
                .expect_err("a remote route must refuse a pin it cannot honour");
            let message = format!("{error:#}");
            assert!(
                message.contains("--checkers") && message.contains("not implemented for remote"),
                "{mode:?} must refuse with a message naming the flag and the \
                 remedy, got: {message}"
            );
        }

        // The move dispatch has its own gate, ahead of the source-delete
        // confirmation.
        let move_args = TransferArgs {
            checkers: 4,
            ..gate_args("host:/src/", "/dst/", false, true)
        };
        let error = runtime
            .block_on(run_move_inner(&ctx, &move_args, &trace))
            .expect_err("move must refuse the pin too");
        assert!(
            format!("{error:#}").contains("--checkers"),
            "move refused for the wrong reason: {error:#}"
        );

        // And 0 — "discover at runtime" — must NOT be refused, so the gate
        // rejects the pin rather than rejecting remote transfers.
        //
        // cr-ls1-14: asserted against the helper, NOT by continuing through
        // the dispatch. Letting a remote route past the gate inside a unit
        // test means real DNS and a real connection attempt to whatever
        // `host` resolves to — and had it resolved to a live blit daemon,
        // this test would have started an actual transfer into `/dst`. A
        // unit test must not be able to reach the network, let alone write
        // somewhere. The end-to-end positive case lives in
        // `tests/checker_pin_gate.rs`, against local paths.
        let adaptive = gate_args("host:/src/", "/dst/", false, true);
        assert_eq!(adaptive.checkers, 0);
        let remote_route = select_transfer_route(
            parse_transfer_endpoint("host:/src/").expect("remote source parses"),
            parse_transfer_endpoint("/dst/").expect("local destination parses"),
            TransferKind::Copy,
        );
        assert!(
            !matches!(remote_route, TransferRoute::LocalToLocal { .. }),
            "the fixture must be a remote route or this proves nothing"
        );
        reject_unsupported_checker_pin(&adaptive, &remote_route)
            .expect("the adaptive default is valid on every route");
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn copy_local_transfers_file() -> Result<()> {
        let tmp = tempdir()?;
        let src = tmp.path().join("src");
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("hello.txt"), b"hello")?;
        let ctx = AppContext {
            perf_history_enabled: false,
        };

        let args = TransferArgs {
            destination_nested: None,
            said_before_starting: false,
            source: src.to_string_lossy().into_owned(),
            destination: dest.to_string_lossy().into_owned(),
            dry_run: false,
            checksum: false,
            size_only: false,
            ignore_times: false,
            ignore_existing: false,
            force: false,
            verbose: false,
            progress: false,
            yes: true, // Skip prompts in tests
            workers: None,
            checkers: 0,
            trace_data_plane: false,
            force_grpc: false,
            detach: false,
            resume: false,
            drop_windows_metadata: false,
            retry: 0,
            wait: 5,
            retries: 1,
            retry_wait: 30,
            diagnostics_no_retry_wait: false,
            retry_only: None,
            retry_left_in_place: None,
            retry_pass: None,
            null: false,
            json: false,
            exclude: vec![],
            include: vec![],
            match_case: false,
            ignore_case: false,
            files_from: None,
            min_size: None,
            max_size: None,
            min_age: None,
            max_age: None,
            delete_scope: "subset".into(),
            run: None,
            selection: None,
            list_and_job: None,
            now: false,
            exclude_from: Vec::new(),
            include_from: Vec::new(),
            resolved_excludes: None,
            save: None,
            export: None,
            note: None,
            retry_left: false,
            retry_places: None,
            retry_clashes: None,
            retry_only_raw: None,
            retry_left_in_place_raw: None,
            retry_unread: None,
            retry_unread_raw: None,
            retry_directories: None,
            retry_directories_raw: None,
        };

        runtime().block_on(local::run_local_transfer_quiet(
            &ctx,
            &args,
            &src,
            &dest,
            false,
            &TransferLifecycleTrace::disabled(),
        ))?;
        let copied = std::fs::read(dest.join("hello.txt"))?;
        assert_eq!(copied, b"hello");
        Ok(())
    }

    #[test]
    fn copy_local_dry_run_creates_no_files() -> Result<()> {
        let tmp = tempdir()?;
        let src = tmp.path().join("src");
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("hello.txt"), b"hello")?;
        let ctx = AppContext {
            perf_history_enabled: false,
        };

        let args = TransferArgs {
            destination_nested: None,
            said_before_starting: false,
            source: src.to_string_lossy().into_owned(),
            destination: dest.to_string_lossy().into_owned(),
            dry_run: true,
            checksum: false,
            size_only: false,
            ignore_times: false,
            ignore_existing: false,
            force: false,
            verbose: false,
            progress: false,
            yes: true, // Skip prompts in tests
            workers: None,
            checkers: 0,
            trace_data_plane: false,
            force_grpc: false,
            detach: false,
            resume: false,
            drop_windows_metadata: false,
            retry: 0,
            wait: 5,
            retries: 1,
            retry_wait: 30,
            diagnostics_no_retry_wait: false,
            retry_only: None,
            retry_left_in_place: None,
            retry_pass: None,
            null: false,
            json: false,
            exclude: vec![],
            include: vec![],
            match_case: false,
            ignore_case: false,
            files_from: None,
            min_size: None,
            max_size: None,
            min_age: None,
            max_age: None,
            delete_scope: "subset".into(),
            run: None,
            selection: None,
            list_and_job: None,
            now: false,
            exclude_from: Vec::new(),
            include_from: Vec::new(),
            resolved_excludes: None,
            save: None,
            export: None,
            note: None,
            retry_left: false,
            retry_places: None,
            retry_clashes: None,
            retry_only_raw: None,
            retry_left_in_place_raw: None,
            retry_unread: None,
            retry_unread_raw: None,
            retry_directories: None,
            retry_directories_raw: None,
        };

        runtime().block_on(local::run_local_transfer_quiet(
            &ctx,
            &args,
            &src,
            &dest,
            false,
            &TransferLifecycleTrace::disabled(),
        ))?;
        assert!(!dest.join("hello.txt").exists());
        Ok(())
    }

    // rsync-resolution unit tests moved alongside the
    // implementation to `blit_core::transfers::resolution`. The CLI
    // module's tests retain only the end-to-end dispatcher tests
    // above (`copy_local_transfers_file`,
    // `copy_local_dry_run_creates_no_files`).

    /// Build a minimal `TransferArgs` for the gate-rejection
    /// tests below. Source / destination are stringy and never
    /// touched by the path we're exercising — the bail happens
    /// before any RPC fires.
    ///
    /// `yes` controls the `args.yes` field. The audit-h1 round-2
    /// reviewer caught that the original helper hardcoded
    /// `yes: true`, which let the mirror destructive-confirm
    /// prompt mask a missing reject-gate; all gate-rejection
    /// tests explicitly opt into the `yes` value they want to
    /// exercise.
    fn gate_args(source: &str, destination: &str, detach: bool, yes: bool) -> TransferArgs {
        TransferArgs {
            destination_nested: None,
            said_before_starting: false,
            source: source.to_string(),
            destination: destination.to_string(),
            dry_run: false,
            checksum: false,
            size_only: false,
            ignore_times: false,
            ignore_existing: false,
            force: false,
            verbose: false,
            progress: false,
            yes,
            workers: None,
            checkers: 0,
            trace_data_plane: false,
            force_grpc: false,
            detach,
            resume: false,
            drop_windows_metadata: false,
            retry: 0,
            wait: 5,
            retries: 1,
            retry_wait: 30,
            diagnostics_no_retry_wait: false,
            retry_only: None,
            retry_left_in_place: None,
            retry_pass: None,
            null: false,
            json: false,
            exclude: vec![],
            include: vec![],
            match_case: false,
            ignore_case: false,
            files_from: None,
            min_size: None,
            max_size: None,
            min_age: None,
            max_age: None,
            delete_scope: "subset".into(),
            run: None,
            selection: None,
            list_and_job: None,
            now: false,
            exclude_from: Vec::new(),
            include_from: Vec::new(),
            resolved_excludes: None,
            save: None,
            export: None,
            note: None,
            retry_left: false,
            retry_places: None,
            retry_clashes: None,
            retry_only_raw: None,
            retry_left_in_place_raw: None,
            retry_unread: None,
            retry_unread_raw: None,
            retry_directories: None,
            retry_directories_raw: None,
        }
    }

    fn ctx() -> AppContext {
        AppContext {
            perf_history_enabled: false,
        }
    }

    /// retry-pull-lands-deeper, as every route reads it: the answer settled
    /// before the destination is made is the one read once it is — the
    /// local route asks the disk as a pull does, and an attempt after the
    /// first, asked again, put the source one level deeper.
    #[test]
    fn a_destination_settled_before_it_is_made_is_read_after() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a"), b"a").unwrap();
        let dst = tmp.path().join("dst");
        let words = gate_args(src.to_str().unwrap(), dst.to_str().unwrap(), false, true);
        let mut settled = words.clone();
        settle_destination(&mut settled);
        let first = select_route(&settled, TransferKind::Copy, false)
            .unwrap()
            .dst_display;
        // The first attempt makes the destination.
        std::fs::create_dir(&dst).unwrap();
        let again = select_route(&settled, TransferKind::Copy, false)
            .unwrap()
            .dst_display;
        assert_eq!(again, first, "an attempt after the first went elsewhere");
        assert_eq!(first, collapse_slashes(&dst.display().to_string()));
        // The fixture bites: the same words unsettled ask the disk again.
        let unsettled = select_route(&words, TransferKind::Copy, false)
            .unwrap()
            .dst_display;
        assert_ne!(unsettled, first);
    }

    /// move-refusal-late: the dispatch refuses a source its removal could
    /// never take before the question, as `run_command` does before a job
    /// is saved. `yes: true` first, so a refusal that comes too late fails
    /// at once rather than waiting on a question; then `yes: false`, so the
    /// refusal is shown to come before it. TREE_FIDELITY D3 (`tf-5e`): the
    /// link typed through (`alias/`) — typed as itself, `alias` is the link a
    /// move carries and removes, and was this guard's source until links were
    /// carried.
    #[cfg(unix)]
    #[test]
    fn the_move_dispatch_refuses_a_source_it_cannot_remove_before_its_question() {
        let tmp = tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("real")).unwrap();
        std::fs::write(tmp.path().join("real/a"), b"a").unwrap();
        let link = tmp.path().join("alias");
        std::os::unix::fs::symlink("real", &link).unwrap();
        let dst = tmp.path().join("dst");
        for yes in [true, false] {
            let args = gate_args(
                &format!("{}/", link.display()),
                &format!("{}/", dst.display()),
                false,
                yes,
            );
            let err = runtime()
                .block_on(run_move_inner(
                    &ctx(),
                    &args,
                    &TransferLifecycleTrace::disabled(),
                ))
                .expect_err("a link source must be refused");
            assert!(
                format!("{err:#}").contains("is a symbolic link typed with a '/' after it"),
                "refused for the wrong reason (yes={yes}): {err:#}"
            );
            assert!(!dst.exists(), "nothing was copied (yes={yes})");
        }
    }

    #[test]
    fn detach_rejected_for_local_to_local() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        let ctx = ctx();
        let args = gate_args(src.to_str().unwrap(), dst.to_str().unwrap(), true, true);
        let err = runtime()
            .block_on(run_transfer(
                &ctx,
                &args,
                TransferKind::Copy,
                &TransferLifecycleTrace::disabled(),
            ))
            .expect_err("local→local must reject --detach");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("--detach is only supported for remote→remote"),
            "got: {msg}"
        );
    }

    #[test]
    fn detach_rejected_on_blit_move() {
        let ctx = ctx();
        let args = gate_args("host-a:/m/", "host-b:/m/", true, true);
        let err = runtime()
            .block_on(run_move(&ctx, &args, &TransferLifecycleTrace::disabled()))
            .expect_err("move + --detach must bail");
        let msg = format!("{err:#}");
        assert!(msg.contains("move does not support --detach"), "got: {msg}");
    }

    fn captured_trace() -> (
        TransferLifecycleTrace,
        Arc<Mutex<Vec<blit_core::remote::transfer::TransferLifecycleEvent>>>,
    ) {
        let events: Arc<Mutex<Vec<_>>> = Arc::default();
        let captured = Arc::clone(&events);
        (
            TransferLifecycleTrace::capture("cli-route", move |event| {
                captured.lock().unwrap().push(event);
            }),
            events,
        )
    }

    #[test]
    fn route_selection_records_one_vocabulary_and_both_initiator_roles() {
        for (source, destination, expected_role) in [
            ("./local-source", "host-a:/test/", SessionPhaseRole::Source),
            (
                "host-a:/test/",
                "./local-destination",
                SessionPhaseRole::Destination,
            ),
        ] {
            let (trace, events) = captured_trace();
            let args = gate_args(source, destination, false, true);
            prepare_transfer_route(&args, TransferKind::Copy, false, &trace)
                .expect("route resolves");

            let events = events.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].event, "transfer_route_select_begin");
            assert_eq!(events[1].event, "transfer_route_select_end");
            assert_eq!(events[1].initiator_role, Some(expected_role));
            assert_eq!(events[1].outcome, Some(TransferLifecycleOutcome::Success));
        }
    }

    #[test]
    fn result_render_always_closes_its_boundary_with_the_real_outcome() {
        let (trace, events) = captured_trace();
        let err = render_result(&trace, || Err(eyre::eyre!("render failed")))
            .expect_err("render error propagates");
        assert_eq!(err.to_string(), "render failed");

        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event, "result_render_begin");
        assert_eq!(events[1].event, "result_render_end");
        assert_eq!(events[1].outcome, Some(TransferLifecycleOutcome::Error));
    }

    #[test]
    fn dispatch_refuses_identical_and_overlapping_roots_before_prompt_or_delete() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("a");
        let dir = parent.join("dir");
        std::fs::create_dir_all(&dir).unwrap();
        let payload = dir.join("keep.txt");
        std::fs::write(&payload, b"precious").unwrap();

        let runtime = runtime();
        let ctx = ctx();
        let trace = TransferLifecycleTrace::disabled();

        let dir_str = dir.to_str().unwrap();
        let parent_str = parent.to_str().unwrap();
        let nested_str = dir.join("sub").to_str().unwrap().to_owned();

        // 1. `blit move /a/dir /a` (where `/a` is an existing container dir, so
        // `resolve_destination` yields `/a/dir`) and `blit move /a/dir /a/dir/sub`
        // must refuse inside `prepare_transfer_route` BEFORE
        // `confirm_destructive_operation`. Run `yes: true` first so a missing
        // gate fails immediately with `Ok(ExitCode::SUCCESS)` instead of
        // blocking on stdin, then `yes: false` so a present gate proves it
        // returned before the stdin prompt.
        for yes in [true, false] {
            let move_nested = gate_args(dir_str, &nested_str, false, yes);
            let err = runtime
                .block_on(run_move_inner(&ctx, &move_nested, &trace))
                .expect_err("move /a/dir /a/dir/sub must refuse");
            assert!(
                format!("{err:#}").contains("into a subdirectory of itself"),
                "unexpected error for move into self (yes={yes}): {err:#}"
            );
            assert_eq!(std::fs::read(&payload).unwrap(), b"precious");

            let move_same = gate_args(dir_str, parent_str, false, yes);
            let err = runtime
                .block_on(run_move_inner(&ctx, &move_same, &trace))
                .expect_err("move /a/dir /a must refuse before prompt or transfer");
            assert!(
                format!("{err:#}").contains("same path"),
                "unexpected error for move /a/dir /a (yes={yes}): {err:#}"
            );
            assert_eq!(std::fs::read(&payload).unwrap(), b"precious");

            // 3. `blit copy` and `blit mirror` also refuse same-path and
            // destination-contains-source before prompting (`yes: false`).
            for mode in [TransferKind::Copy, TransferKind::Mirror] {
                let same_args = gate_args(dir_str, parent_str, false, yes);
                let err = runtime
                    .block_on(run_transfer_inner(&ctx, &same_args, mode, &trace))
                    .expect_err("copy/mirror same path must refuse");
                assert!(
                    format!("{err:#}").contains("same path"),
                    "unexpected error for {mode:?} same path: {err:#}"
                );
            }

            // 4. Remote-to-remote delegated `move` refuses same-endpoint / nested paths.
            let remote_move = gate_args("host-a:/mod/dir", "host-a:/mod/dir/sub", false, yes);
            let err = runtime
                .block_on(run_move_inner(&ctx, &remote_move, &trace))
                .expect_err("delegated move into self must refuse");
            assert!(
                format!("{err:#}").contains("into a subdirectory of itself"),
                "unexpected error for remote move into self: {err:#}"
            );
        }

        // 5. Direct library caller backstop in `run_local_session`.
        let err = runtime
            .block_on(blit_core::transfer_session::local::run_local_session(
                &dir,
                &dir,
                blit_core::transfer_session::local::LocalMirrorOptions::default(),
            ))
            .expect_err("run_local_session must refuse identical roots");
        assert!(format!("{err:#}").contains("same path"));
    }
}
