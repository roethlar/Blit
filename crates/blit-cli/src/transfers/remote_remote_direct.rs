use crate::cli::TransferArgs;
use eyre::Result;

use blit_core::generated::DelegatedPullSummary;
use blit_core::remote::transfer::{operation_spec::DelegatedSpecOptions, TransferLifecycleTrace};
use blit_core::remote::RemoteEndpoint;
use blit_core::transfers::remote::{
    run_delegated_pull, run_delegated_pull_until_started, DelegatedPullExecution,
    DelegatedPullOutcome,
};

use super::remote::ProgressDisplay;
use blit_core::endpoints::{format_remote_endpoint, Endpoint};

/// CLI-facing alias for the library's delegated-pull outcome.
/// Field shape unchanged across the A.0 move; preserves the
/// public name `DeferredDelegatedState` that `transfers::mod`
/// already imports.
pub type DeferredDelegatedState = DelegatedPullOutcome;

/// R51-F4: move's variant of [`run_remote_to_remote_direct`].
/// Returns the delegated summary instead of printing inline so
/// the caller can defer output until after source-delete.
pub async fn run_remote_to_remote_direct_deferred(
    args: &TransferArgs,
    src: RemoteEndpoint,
    dst: RemoteEndpoint,
    mirror_mode: bool,
    move_verb: bool,
    perf_history: bool,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<DeferredDelegatedState> {
    // win-1: boxed so the main pass and each retry pass hold a pointer
    // to the delegated run instead of the run itself.
    Box::pin(run_remote_to_remote_direct_inner(
        args,
        src,
        dst,
        mirror_mode,
        move_verb,
        true, // defer_output
        perf_history,
        lifecycle_trace,
    ))
    .await
}

/// The delegated wire options, extracted for pinnability (review
/// otp-10b-2 F2). A MOVE deletes the remote source after the
/// delegated transfer, so its compare must never produce a
/// metadata-shaped skip: `ignore_times` is forced on unless the user
/// asked for `--checksum` (a content-proven skip is safe) —
/// `delegated_spec_from_options` maps ignore_times with top
/// precedence, so this reproduces the verbs' `move_comparison_mode`
/// through the delegated wire spec. Pre-fix a delegated move rode the
/// SizeMtime default: a same-size changed destination file was
/// skipped and the source-delete destroyed the only copy — the exact
/// otp-10a F1 hazard on the one route the cutover slice missed.
/// pull-move-unread-dir-copies-nothing: a move asks for no complete scan
/// (it rode the same flag, R49-F2), as neither a push nor a local move does:
/// what the source could not read is a named failure, tried again in the
/// retry pass, and the move's gate keeps the whole source while anything
/// is still failed.
fn delegated_pull_options(
    args: &TransferArgs,
    filter_spec: blit_core::generated::FilterSpec,
    mirror_mode: bool,
    move_verb: bool,
) -> DelegatedSpecOptions {
    DelegatedSpecOptions {
        force_grpc: args.force_grpc,
        mirror_mode,
        delete_all_scope: args.delete_scope_all(),
        filter: Some(filter_spec),
        size_only: args.size_only,
        ignore_times: args.ignore_times || (move_verb && !args.checksum),
        ignore_existing: args.ignore_existing,
        force: args.force,
        checksum: args.checksum,
        resume: args.resume,
        block_size: 0,
        require_complete_scan: false,
        // cr-uv3-6: and says that the source will be removed.
        source_removed_after: move_verb,
        drop_windows_metadata: args.drop_windows_metadata,
    }
}

// `DeferredDelegatedState` is now a type alias for
// `blit_core::transfers::remote::DelegatedPullOutcome` (see the
// top of this file). Same field shape, same callers — the
// orchestration body that builds it lives in `blit-core`
// (`transfers::remote`).

pub fn print_deferred_delegated_result(
    args: &TransferArgs,
    state: &DeferredDelegatedState,
    unretried: u64,
    // move-leftover-no-report: what a move adds to the document.
    move_fields: Option<&serde_json::Map<String, serde_json::Value>>,
) {
    if args.json {
        print_delegated_json(
            &state.summary,
            &state.src,
            &state.dst,
            unretried,
            move_fields,
        );
    } else {
        // TRANSFER_RULINGS T2 (a later retry): see the push's.
        match super::retry::nothing_left_to_send(args) {
            Some(clashes) => outln!("{}", super::retry::nothing_left_line(clashes)),
            None => describe_delegated_result(&state.summary, &state.src, &state.dst),
        }
        // TREE_FIDELITY D9 (slice 4): what was not carried, after the
        // summary; the destination daemon's log of the run names every one.
        let counts =
            blit_core::not_carried::NotCarriedCounts::from_wire(&state.summary.not_carried);
        let named = blit_core::not_carried::named_from_wire(&state.summary.not_carried_named);
        super::not_carried::print_not_carried(
            super::not_carried::NotCarried::of(
                &counts,
                &named,
                state.summary.not_carried_named_truncated,
            ),
            args.verbose,
            super::failed_files_log(args, Some(&state.dst.host_port_display())).as_deref(),
        );
        // pfc-5 / cr-pfc4-1: the delegated re-encode carries the same
        // report, read through the outcome's accessors, and renders through
        // the one block every route shares.
        super::failures::print_failure_block(
            super::failures::Failed::of(
                state.files_failed(),
                state.summary.failed_paths.len(),
                &state.summary.failed_paths_kind,
                state.summary.failed_paths_truncated,
            ),
            &state.contained_failures(),
            unretried,
            super::failures::Clashes::of(
                state.summary.clashes.len(),
                state.summary.clashes_truncated,
            ),
            // The destination daemon's log of the run names every file.
            super::failed_files_log(args, Some(&state.dst.host_port_display())).as_deref(),
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_to_remote_direct_inner(
    args: &TransferArgs,
    src: RemoteEndpoint,
    dst: RemoteEndpoint,
    mirror_mode: bool,
    move_verb: bool,
    defer_output: bool,
    // ph-1: the CLI settings gate, threaded from `AppContext` by the
    // dispatcher. `run_delegated_pull` also refuses to record a
    // `--detach` run, which exits before any summary exists.
    perf_history: bool,
    lifecycle_trace: &TransferLifecycleTrace,
) -> Result<DeferredDelegatedState> {
    let filter_spec = super::build_filter_spec(args)?;
    let options = delegated_pull_options(args, filter_spec, mirror_mode, move_verb);

    let (progress_handle, progress_display) = ProgressDisplay::start(
        args,
        format!(
            "{} {} → {}",
            if mirror_mode { "Mirroring" } else { "Copying" },
            blit_core::shown::name(&format_remote_endpoint(&src), None),
            blit_core::shown::name(&format_remote_endpoint(&dst), None)
        ),
        move_verb, // R53-F1: no final event on move
        super::one_file_name(&Endpoint::Remote(src.clone())),
        // The destination's counts are of what landed on its disk.
        super::local::Counted::Landed,
    );

    let dst_label = format_remote_endpoint(&dst);
    let execution = DelegatedPullExecution {
        run: args.next_session(),
        src,
        dst,
        options,
        trace_data_plane: args.trace_data_plane,
        dst_label,
        // `--detach` is only honored on remote→remote
        // delegated pulls (this code path). `run_transfer`
        // rejects the flag on push / pull / pull_sync routes
        // upstream, so we don't need to gate it here — but
        // the daemon also refuses to honor it on those
        // RPCs, so a misbehaving caller can't escape the
        // CLI in-byte-path guarantee.
        detach: args.detach,
        lifecycle_trace: lifecycle_trace.clone(),
        perf_history,
    };

    // --detach exit-after-Started path. Opens the stream
    // just long enough to learn the daemon-assigned
    // transfer_id (which arrives on the Started event after
    // m-jobs-3) and then drops the receiver. The daemon's
    // tx.closed race is disarmed by `detach=true`, so the
    // transfer continues. We synthesize a zero-summary
    // outcome so the existing callers (`run_remote_to_remote_direct`
    // which discards it; `_deferred` which is rejected up
    // front for detach via run_move's gate) see a stable
    // shape.
    if args.detach {
        // Tear down the progress monitor before printing —
        // same posture as the non-detach success path, so
        // any in-flight `[progress]` line doesn't get
        // interleaved with the detach output.
        drop(progress_handle);
        progress_display.finish(true).await;

        let dst_for_state = execution.dst.clone();
        // The cancel/status hint references the destination
        // host as the argument to `blit jobs`. Derive it
        // from the parsed `RemoteEndpoint` rather than the
        // raw CLI input — string-splitting `args.destination`
        // breaks `host:port:/module/path` (port dropped) and
        // bracketed IPv6 (`[::1]:9031:/m/p` truncates to
        // just `[`). `host_port_display` handles both via
        // the same helper `RemoteEndpoint::display` already
        // uses.
        let dst_host_hint = dst_for_state.host_port_display();

        let (started, _dst) = run_delegated_pull_until_started(execution).await?;
        let transfer_id = started.transfer_id.clone();
        // JOB_LOGS jl-2: the run goes on on the daemon; this command's log
        // says where, and the daemon's own log has the rest.
        if let Some(run) = &args.run {
            run.note_detached(&dst_host_hint, &transfer_id);
        }
        let summary = DelegatedPullSummary {
            directories_made: 0,
            source_empty: false,
            failed_paths_raw: Vec::new(),
            source_ticket: Vec::new(),
            files_transferred: 0,
            bytes_transferred: 0,
            bytes_zero_copy: 0,
            tcp_fallback_used: false,
            entries_deleted: 0,
            source_peer_observed: started.source_data_plane_endpoint.clone(),
            // A detached caller exits before the destination computes
            // any summary, so it observes no counts at all — including
            // the per-file failure report (cr-pfc4-1). The daemon owns
            // the transfer to completion; `blit jobs` is where its
            // outcome is read.
            files_failed: 0,
            failures: Vec::new(),
            failed_paths: Vec::new(),
            failed_paths_truncated: false,
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            removed_incomplete: Vec::new(),
            removed_incomplete_truncated: false,
            removed_incomplete_raw: Vec::new(),
            left_in_place_raw: Vec::new(),
            failed_paths_unread: Vec::new(),
            clashes: Vec::new(),
            clashes_truncated: false,
            failed_paths_place: Vec::new(),
            failed_paths_kind: Vec::new(),
            not_carried: Vec::new(),
            not_carried_named: Vec::new(),
            not_carried_named_truncated: false,
            links_made: 0,
        };
        let state = DeferredDelegatedState {
            summary,
            src: dst_for_state.clone(), // source endpoint not surfaced on Started
            dst: dst_for_state,
        };
        super::render_result(lifecycle_trace, || {
            if args.json {
                print_detach_json(&transfer_id);
            } else {
                print_detach_human(&transfer_id, &dst_host_hint);
            }
            Ok(())
        })?;
        return Ok(state);
    }

    // CLI-side presentation hook for the destination's `Started`
    // event: display-only, so the closure must stay free of any
    // effect the transfer depends on.
    let verbose_human = args.verbose && !args.json;
    let outcome = run_delegated_pull(execution, progress_handle.as_ref(), |started| {
        if verbose_human {
            eprintln!(
                "blit: delegation: destination pulling from {} ({} stream(s))",
                started.source_data_plane_endpoint, started.stream_count
            );
        }
    })
    .await;

    drop(progress_handle);
    progress_display.finish(outcome.is_ok()).await;

    let state = outcome?;
    if !defer_output {
        super::render_result(lifecycle_trace, || {
            print_deferred_delegated_result(args, &state, 0, None);
            Ok(())
        })?;
    }
    Ok(state)
}

fn print_detach_human(transfer_id: &str, dst_host_hint: &str) {
    // On standard error, and — as every summary — once the run's record
    // is written (closed-output-endings).
    sayln!(
        "Detached transfer {transfer_id}; daemon owns it to completion or cancel.\n  cancel: blit jobs cancel {dst_host_hint} {transfer_id}\n  status: blit jobs list {dst_host_hint}"
    );
}

fn print_detach_json(transfer_id: &str) {
    outln!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "outcome": "detached",
            "transfer_id": transfer_id,
        }))
        .unwrap_or_default()
    );
}

fn print_delegated_json(
    summary: &DelegatedPullSummary,
    src: &RemoteEndpoint,
    dst: &RemoteEndpoint,
    unretried: u64,
    move_fields: Option<&serde_json::Map<String, serde_json::Value>>,
) {
    use serde_json::json;
    // pfc-5: same two fields, same shape, as every other route's document.
    let failures =
        blit_core::remote::transfer::delegated_summary::delegated_summary_failures(summary);
    let counts = blit_core::not_carried::NotCarriedCounts::from_wire(&summary.not_carried);
    let named = blit_core::not_carried::named_from_wire(&summary.not_carried_named);
    let body = json!({
        "operation": "delegated_pull",
        "not_carried": super::not_carried::not_carried_json(super::not_carried::NotCarried::of(
            &counts,
            &named,
            summary.not_carried_named_truncated,
        )),
        "source": format_remote_endpoint(src),
        "destination": format_remote_endpoint(dst),
        "files_transferred": summary.files_transferred,
        "bytes_transferred": summary.bytes_transferred,
        "bytes_zero_copy": summary.bytes_zero_copy,
        "directories_made": summary.directories_made,
        "links_made": summary.links_made,
        "source_empty": summary.source_empty && summary.files_failed == 0,
        "entries_deleted": summary.entries_deleted,
        "tcp_fallback": summary.tcp_fallback_used,
        "source_peer_observed": summary.source_peer_observed,
        "files_failed": summary.files_failed,
        "failures": super::failures::failures_json(&failures),
        "clashes": super::failures::clashes_json(
            &blit_core::remote::transfer::sink::clashes_from_wire(&summary.clashes),
            summary.clashes_truncated,
        ),
        "files_not_retried": unretried,
    });
    let body = super::left_at_source::with_move_fields(body, move_fields);
    outln!("{}", serde_json::to_string_pretty(&body).unwrap());
}

fn describe_delegated_result(
    summary: &DelegatedPullSummary,
    src: &RemoteEndpoint,
    dst: &RemoteEndpoint,
) {
    // TREE_FIDELITY D3 (slice 3): a source with nothing in it is said so.
    if summary.source_empty && summary.files_failed == 0 {
        outln!("Source is empty: 0 files copied.");
    }
    outln!(
        "Delegated remote-to-remote transfer complete: {} file(s), {} bytes (zero-copy {} bytes){} from {} to {}.",
        summary.files_transferred,
        summary.bytes_transferred,
        summary.bytes_zero_copy,
        if summary.tcp_fallback_used {
            " [gRPC fallback]"
        } else {
            ""
        },
        blit_core::shown::name(&format_remote_endpoint(src), None),
        blit_core::shown::name(&format_remote_endpoint(dst), None)
    );
    // TREE_FIDELITY D9 (slice 3): the directories made, beside the files.
    if summary.directories_made > 0 {
        outln!("Directories made: {}.", summary.directories_made);
    }
    // TREE_FIDELITY D9 (slice 5): and the links made.
    if summary.links_made > 0 {
        outln!("Links made: {}.", summary.links_made);
    }
    if summary.entries_deleted > 0 {
        outln!(
            "Mirror purge removed {} entrie(s) on destination.",
            summary.entries_deleted
        );
    }
}

// Unit tests for `destination_spec_fields`,
// `report_bytes_progress`, and `DelegatedBytesProgressState`
// moved to `blit_core::transfers::remote::tests` alongside the
// implementations — see the a0-remote-helpers round-1 reopen
// for the test-locality precedent.

#[cfg(test)]
mod delegated_options_tests {
    use super::*;
    use blit_core::generated::{ComparisonMode, FilterSpec};
    use blit_core::remote::transfer::operation_spec::delegated_spec_from_options;
    use blit_core::remote::RemoteEndpoint;

    /// Minimal args for the option-mapping pins; only the compare
    /// flags vary per test.
    fn args(checksum: bool, size_only: bool) -> TransferArgs {
        TransferArgs {
            destination_nested: None,
            said_before_starting: false,
            source: "a:/m/".into(),
            destination: "b:/m/".into(),
            dry_run: false,
            checkers: 0,
            checksum,
            size_only,
            ignore_times: false,
            ignore_existing: false,
            force: false,
            verbose: false,
            progress: false,
            yes: true,
            workers: None,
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
        }
    }

    fn wire_compare(options: &DelegatedSpecOptions) -> i32 {
        let ep = RemoteEndpoint::parse("h:9031:/m/").expect("endpoint");
        delegated_spec_from_options(&ep, options)
            .expect("spec")
            .compare_mode
    }

    /// review otp-10b-2 F2: a delegated MOVE must never ride a
    /// metadata-shaped compare — the dst daemon would skip a
    /// same-size changed file and the CLI then deletes the remote
    /// source (the otp-10a F1 data loss on the delegated route).
    /// The wire spec must carry IGNORE_TIMES (or CHECKSUM when the
    /// user asked — a content-proven skip is safe).
    #[test]
    fn delegated_move_transfers_unconditionally_on_the_wire() {
        let opts = delegated_pull_options(&args(false, false), FilterSpec::default(), false, true);
        assert!(opts.ignore_times, "move must force ignore_times");
        // pull-move-unread-dir-copies-nothing: a move copies what it can
        // read; its gate, not the session, keeps the source.
        assert!(
            !opts.require_complete_scan,
            "move asks for no complete scan"
        );
        assert!(opts.source_removed_after, "and says its source is removed");
        assert_eq!(wire_compare(&opts), ComparisonMode::IgnoreTimes as i32);

        let with_checksum =
            delegated_pull_options(&args(true, false), FilterSpec::default(), false, true);
        assert!(
            !with_checksum.ignore_times,
            "--checksum is the one safe skip: content-proven equality"
        );
        assert_eq!(
            wire_compare(&with_checksum),
            ComparisonMode::Checksum as i32
        );
    }

    /// Copy/mirror keep the user's flags untouched (the old
    /// delegated behavior) — no forced ignore_times, no scan gate.
    #[test]
    fn delegated_copy_passes_compare_flags_through() {
        let opts = delegated_pull_options(&args(false, true), FilterSpec::default(), false, false);
        assert!(!opts.ignore_times);
        assert!(!opts.require_complete_scan);
        assert!(!opts.source_removed_after);
        assert_eq!(wire_compare(&opts), ComparisonMode::SizeOnly as i32);

        let default_opts =
            delegated_pull_options(&args(false, false), FilterSpec::default(), false, false);
        assert_eq!(
            wire_compare(&default_opts),
            ComparisonMode::SizeMtime as i32
        );
    }
}
