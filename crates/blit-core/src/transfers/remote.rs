//! Remote transfer orchestration helpers.
//!
//! Every remote verb rides the unified transfer session; the old
//! PullSync orchestration (`run_pull_sync`, the local-manifest
//! enumeration, and the daemon-authored delete-list purge) was
//! deleted at otp-10c-2 with the `Push`/`PullSync` RPCs — mirror
//! deletions are in-session (the one delete rule, otp-6b), so no
//! delete list crosses the wire at all.
//!
//! - [`run_remote_pull`] + [`PullExecution`] +
//!   [`PullVerbOutcome`] — pull entry-point orchestration on the
//!   unified transfer session (otp-10b-2): one DESTINATION-role
//!   session, mirror deletions in-session (no post-RPC purge
//!   half — the old split's reason to exist is gone on this
//!   path). Presentation (progress monitor spawn, summary
//!   printing) stays in `blit-cli`: that monitor is
//!   display-only and spans the whole session, in-session
//!   mirror purge included, so nothing here may depend on it.
//!
//! - [`run_delegated_pull`] + [`DelegatedPullExecution`] +
//!   [`DelegatedPullOutcome`] — delegated remote→remote
//!   orchestration. Builds the `DelegatedPullRequest`, connects
//!   to the destination's `BlitClient`, consumes the streamed
//!   payload (ManifestBatch / BytesProgress / Summary / Error),
//!   maps errors via [`map_delegated_error`], and returns the
//!   summary. The `on_started` callback fires once when the
//!   destination emits its `Started` event, giving the caller a
//!   live hook for verbose-mode diagnostics without baking
//!   presentation into the library.
//! - [`run_remote_push`] + [`PushExecution`] +
//!   [`PushExecutionOutcome`] — push entry-point orchestration.
//!   The library wraps the local source root in an
//!   `FsTransferSource` and runs the unified transfer session
//!   as its SOURCE (`run_push_session`, otp-10a) — the old
//!   per-direction `RemotePushClient::push` driver is no longer
//!   reachable from any verb and is deleted at otp-10c. A push
//!   source is local by construction: `--relay-via-cli` (the
//!   one remote-source push shape) was removed at otp-10c-1
//!   (D-2026-07-11-1). The CLI-side progress monitor stays in
//!   `blit-cli`: display-only, and live for the whole session
//!   including the in-session mirror purge.
//!
//! No further `transfers/remote.rs` orchestration lives in
//! `blit-cli` after this slice — the CLI's `transfers/remote.rs`
//! retains only the clap-arg wrappers and presentation
//! (progress monitor + JSON / human printers).

use crate::generated::delegated_pull_error::Phase as DelegatedPullPhase;
use crate::generated::delegated_pull_progress::Payload as DelegatedPayload;
use crate::generated::{
    BytesProgress, ComparisonMode, DelegatedPullError, DelegatedPullRequest, DelegatedPullStarted,
    DelegatedPullSummary, FilterSpec, MirrorMode, RemoteSourceLocator, TransferSummary,
};
use crate::perf_history::{HistoryStore, Initiator, LocalRole, RecordSink, RouteTag, Topology};
use crate::remote::transfer::operation_spec::{delegated_spec_from_options, DelegatedSpecOptions};
use crate::remote::transfer::session_client::{
    endpoint_module_path, record_session_history, run_pull_session, run_push_session,
    PullSessionOptions, PushSessionOptions, SessionRecordFacts,
};
use crate::remote::transfer::source::{FsTransferSource, TransferSource};
use crate::remote::transfer::{
    delegated_summary_failures, FileFailure, RemoteTransferProgress, SessionPhaseRole,
    TransferLifecycleFailure, TransferLifecycleOutcome, TransferLifecycleTrace,
};
use crate::remote::{RemoteEndpoint, RemotePath};
use eyre::{bail, eyre, Context, Result};
use std::path::PathBuf;
use std::sync::Arc;
use tonic::Code;

/// Inputs for [`run_remote_push`]. Primitive fields only — no
/// clap, no presentation. CLI builds this from `&TransferArgs`;
/// the TUI builds it directly.
///
/// `source` is the local source root (or single file) to push.
/// It is a `PathBuf` by construction: a push SOURCE is always
/// this host's filesystem — the removed `--relay-via-cli` was
/// the only remote-source push shape (otp-10c-1,
/// D-2026-07-11-1), so a remote source is unrepresentable here.
///
/// `filter` is the wire `FilterSpec` (the CLI builds it via
/// `blit_core::transfers::filter::build_spec`); it rides
/// `SessionOpen.filter`, where the session's SOURCE end applies
/// it through the universal `FilteredSource` chokepoint (R49 /
/// otp-6a) and the DESTINATION scopes mirror deletions with it.
/// `mirror_kind` communicates the user's `--delete-scope`
/// choice (R59 #1 F2: `--mirror --include …` deletes only
/// in-scope entries via `FilteredSubset`).
pub struct PushExecution {
    pub source: PathBuf,
    pub remote: RemoteEndpoint,
    pub filter: Option<FilterSpec>,
    pub mirror_mode: bool,
    pub mirror_kind: MirrorMode,
    pub force_grpc: bool,
    pub trace_data_plane: bool,
    pub require_complete_scan: bool,
    /// local-move-loses-uncarried: the caller will remove `source` when
    /// the session ends well (`blit move`): the session keeps the account
    /// of what it sent, and the summary carries its ticket for the
    /// removal (`admin::rm::delete_local_path`).
    pub source_removed_after: bool,
    /// Explicitly discard Windows attributes and named data streams at the
    /// source before manifest emission.
    pub drop_windows_metadata: bool,
    /// otp-10a: negotiate the resume block phase (`--resume`) — changed
    /// destination partials are patched block-wise instead of
    /// re-transferred whole. `resume_block_size` in bytes; 0 lets the
    /// DESTINATION choose.
    pub resume: bool,
    pub resume_block_size: u32,
    /// How the DESTINATION decides which files it needs. Copy/mirror
    /// verbs map their compare flags through the one
    /// `transfers::compare` mapping (otp-10b-2 — identical for push
    /// and pull; the SizeMtime default is up to date only at the
    /// source's size and second, TRANSFER_RULINGS T1). Move verbs MUST pass
    /// `move_comparison_mode`'s result (review otp-10a F1): move
    /// deletes the source on success, so every skip must be provably
    /// safe — `IgnoreTimes`, or `Checksum` (content-proven equal).
    pub compare_mode: ComparisonMode,
    /// Skip files that already exist at the destination, whatever
    /// their content (`--ignore-existing`) — the orthogonal compare
    /// axis, riding `SessionOpen.ignore_existing` (otp-10b-2; the old
    /// push driver silently ignored the flag).
    pub ignore_existing: bool,
    pub remote_label: String,
    pub lifecycle_trace: TransferLifecycleTrace,
    /// audit-16: gates the SOURCE-side enumeration heartbeat's raw
    /// stderr lines when no progress sink is attached (non-TTY runs
    /// without `-p`). `false` keeps the scan quiet, matching
    /// `docs/plan/LOCAL_TRANSFER_HEURISTICS.md`'s original intent;
    /// callers thread the CLI's `--verbose`/`-v` flag through here.
    pub verbose: bool,
    /// cr-a16-1: the OTHER half of that gate, and the reason it is a
    /// separate field rather than `progress.is_some()`. audit-16 kept
    /// clp-2's fallback on the local route as `verbose || progress` but
    /// threaded only `verbose` here, so a remote push with `-p` and no
    /// `-v` went silent through a slow source enumeration — the documented
    /// "(or `-p`)" contract holding on one route and not the other.
    /// Callers thread the CLI's effective `--progress`/`-p` decision
    /// through here. Note this is NOT "a progress sink is attached": the
    /// SOURCE still has no sink (attaching one is CLI_LIVE_PROGRESS
    /// residue (d), post-1.0), and a caller that draws its own surface —
    /// the TUI — must leave this `false` so raw lines never land on it.
    pub progress: bool,
    /// ph-1: record this run in the CLI's performance history. Threaded
    /// from `AppContext::perf_history_enabled` exactly as the local
    /// route threads `LocalMirrorOptions::perf_history`; in-repo tests
    /// and benches set it `false` so they never touch the real store.
    pub perf_history: bool,
    /// JOB_LOGS jl-2: the run this session belongs to, sent in its open.
    pub run: crate::job_log::RunTag,
}

/// Output of [`run_remote_push`]. `summary` is the
/// destination-computed session [`TransferSummary`] (contract:
/// the end that wrote the bytes attests to them);
/// `in_stream_carrier_used` carries what the old report called
/// `tcp_fallback_used`. `destination` is the caller-supplied
/// `remote_label` echoed back — the printer consumes it.
/// `show_progress` is intentionally **not** here; it's a
/// CLI-side presentation hint that the CLI threads directly
/// into its own `DeferredPushState`.
pub struct PushExecutionOutcome {
    pub summary: TransferSummary,
    pub destination: String,
}

/// Stable `peer_key` for a remote route's performance record (ph-1):
/// the endpoint host plus the wire target the session addressed,
/// derived through the very `(module, path)` pair `SessionOpen` carries
/// (`endpoint_module_path`) so the key cannot drift from what was
/// transferred. The rendering matches [`RemoteEndpoint::display`]'s
/// canonical form — `host:/module/path` for a module export,
/// `host://path` for the default root export — so module and root
/// targets never collide.
///
/// `None` for a discovery-form endpoint (no resolvable target). A
/// record with no key still lands and still counts in the route's
/// aggregates; it simply keys no seed.
fn remote_peer_key(endpoint: &RemoteEndpoint) -> Option<String> {
    let (module, path) = endpoint_module_path(endpoint).ok()?;
    let target = if module.is_empty() {
        format!("//{path}")
    } else {
        format!("/{module}/{path}")
    };
    Some(format!("{}:{}", endpoint.host, target))
}

/// The CLI store's [`RecordSink`] for `route`, or `None` when the store
/// cannot be located.
///
/// ph-1 posture: recording never fails a transfer, so an unresolvable
/// config directory is a warning and a skipped record, never an error
/// the verb returns.
fn cli_record_sink(route: RouteTag) -> Option<RecordSink> {
    match HistoryStore::user() {
        Ok(store) => Some(RecordSink { store, route }),
        Err(err) => {
            log::warn!("performance history not recorded for this run: {err:?}");
            None
        }
    }
}

/// Run a remote push end-to-end (otp-10a: the push-shaped verb on the
/// unified transfer session): wrap the local source root in an
/// `FsTransferSource`, then initiate one SOURCE-role `Transfer`
/// session against the destination daemon via `run_push_session`. No
/// mirror-purge step exists on the push side — mirror deletes happen
/// on the DESTINATION (the one delete rule, otp-6b) and surface
/// through the returned summary's `entries_deleted`.
///
/// What the source scan could not read — a directory, a file — is in the
/// returned summary's failures, each named (unreadable-dir-exit-0): the
/// readable rest lands, the exit status says it, and `blit move`'s
/// source-delete gate refuses on it as on any failure.
///
/// `progress` is borrowed for the duration of the session. The caller
/// owns the channel + monitor task; this function never spawns or
/// awaits the monitor. Standard lifecycle:
///
/// ```text
/// let (handle, task) = spawn_progress_monitor(...);
/// let outcome = run_remote_push(execution, handle.as_ref()).await?;
/// drop(handle);
/// if let Some(t) = task { let _ = t.await; }
/// ```
///
/// Unlike the pull side, there is no need to split this into
/// pre-/post-purge halves — push has no post-RPC destructive
/// step on the caller's filesystem, so the monitor's lifetime
/// already lines up cleanly with the RPC.
pub async fn run_remote_push(
    execution: PushExecution,
    progress: Option<&RemoteTransferProgress>,
) -> Result<PushExecutionOutcome> {
    // ph-1: this end is the SOURCE of a two-machine session driven from
    // this CLI process, keyed by the destination it pushed to.
    let perf = execution.perf_history.then(|| {
        cli_record_sink(RouteTag {
            topology: Topology::Remote,
            local_role: LocalRole::Source,
            initiator: Initiator::Cli,
            peer_key: remote_peer_key(&execution.remote),
        })
    });

    // cr-a16-1: `verbose || progress`, the same shape `run_local_session`
    // uses, for a source with no display to report to: the heartbeat's
    // raw-stderr lines are then a slow enumeration's only liveness.
    // remote-progress-not-fitted: where a display reads the lane, the
    // source walk reports to it, as a local one does — a raw line would
    // scroll the row, and the display says the walk.
    // TREE_FIDELITY D3 (`tf-5e`): the operand as it was typed.
    let source: Arc<dyn TransferSource> = Arc::new(
        FsTransferSource::of_operand(execution.source)
            .with_progress(progress.filter(|progress| progress.has_ui()).cloned())
            .with_verbose(execution.verbose || execution.progress),
    );

    let options = PushSessionOptions {
        compare_mode: execution.compare_mode,
        ignore_existing: execution.ignore_existing,
        require_complete_scan: execution.require_complete_scan,
        source_removed_after: execution.source_removed_after,
        drop_windows_metadata: execution.drop_windows_metadata,
        // `--force-grpc`: the session's in-stream byte carrier is the
        // gRPC-fallback lane (otp-8).
        in_stream_bytes: execution.force_grpc,
        resume: execution.resume,
        resume_block_size: execution.resume_block_size,
        filter: execution.filter,
        mirror_enabled: execution.mirror_mode,
        mirror_kind: if execution.mirror_mode {
            execution.mirror_kind
        } else {
            MirrorMode::Off
        },
        progress: progress.cloned(),
        trace_data_plane: execution.trace_data_plane,
        lifecycle_trace: execution.lifecycle_trace,
        perf: perf.flatten(),
        run: execution.run,
        ..PushSessionOptions::default()
    };

    // win-1: boxed so the verb's caller holds a pointer to the session.
    let summary = Box::pin(run_push_session(&execution.remote, source, options))
        .await
        .with_context(|| format!("pushing to {}", execution.remote_label))?;

    Ok(PushExecutionOutcome {
        summary,
        destination: execution.remote_label,
    })
}

/// Inputs for [`run_remote_pull`] (otp-10b-2: the pull-shaped verb on
/// the unified transfer session). Primitive fields only — no clap, no
/// presentation. CLI builds this from `&TransferArgs`; the TUI builds
/// it directly. Field semantics match [`PushExecution`] exactly (the
/// one option surface, roles flipped): `filter` rides
/// `SessionOpen.filter` and is applied by the daemon SOURCE through
/// the universal `FilteredSource` chokepoint; `mirror_kind` carries
/// `--delete-scope`; `compare_mode` comes from the one
/// `transfers::compare` mapping.
pub struct PullExecution {
    pub remote: RemoteEndpoint,
    /// Local destination root — or, for a single-file pull, the target
    /// file path itself (the source manifests the file with an empty
    /// relative path, so the session writes AT this path — the old
    /// pull's exact convention).
    pub dest_root: PathBuf,
    pub filter: Option<FilterSpec>,
    pub mirror_mode: bool,
    pub mirror_kind: MirrorMode,
    pub force_grpc: bool,
    pub trace_data_plane: bool,
    /// R49-F2 / otp-9b F1: `blit move` sets this so the session
    /// refuses a partial source scan (`ScanIncomplete` at
    /// ManifestComplete) BEFORE the caller deletes the remote source.
    pub require_complete_scan: bool,
    /// cr-uv3-6: the caller WILL delete the remote source when the pull
    /// ends well. `blit move` sets both; a caller that only wants a whole
    /// scan sets the one above.
    pub source_removed_after: bool,
    /// Explicitly discard Windows attributes and named data streams at the
    /// source before manifest emission.
    pub drop_windows_metadata: bool,
    pub resume: bool,
    pub resume_block_size: u32,
    /// See [`PushExecution::compare_mode`] — the same mapping serves
    /// both verbs; move verbs pass `move_comparison_mode`'s result.
    pub compare_mode: ComparisonMode,
    pub ignore_existing: bool,
    pub remote_label: String,
    pub lifecycle_trace: TransferLifecycleTrace,
    /// ph-1: see [`PushExecution::perf_history`].
    pub perf_history: bool,
    /// JOB_LOGS jl-2: see [`PushExecution::run`].
    pub run: crate::job_log::RunTag,
}

/// Output of [`run_remote_pull`]: the session [`TransferSummary`] this
/// DESTINATION computed (contract: the end that wrote the bytes is the
/// scorer — here that's us) plus the destination root echoed back for
/// the printer. Mirror deletions ran in-session (the one delete rule,
/// otp-6b) and are scored in `summary.entries_deleted` — there is no
/// post-transfer purge step and no separate purge stats.
pub struct PullVerbOutcome {
    pub summary: TransferSummary,
    pub dest_root: PathBuf,
}

/// Run a remote pull end-to-end (otp-10b-2): initiate one
/// DESTINATION-role `Transfer` session against the source daemon via
/// `run_pull_session`. The daemon becomes the SOURCE responder and
/// streams its module tree; this end diffs, receives, and (in mirror
/// mode) deletes extraneous local entries at SourceDone.
///
/// `progress` is borrowed for the duration of the session — the caller
/// owns the channel + monitor task, exactly as with
/// [`run_remote_push`]. Unlike the old pull there is no post-RPC
/// destructive step (deletes are in-session), so the monitor's
/// lifetime lines up with the one call and the run_pull_sync /
/// apply_pull_mirror_purge split does not apply here. Move's
/// remote-source delete remains a caller-side follow-up, gated by
/// `require_complete_scan`.
pub async fn run_remote_pull(
    execution: PullExecution,
    progress: Option<&RemoteTransferProgress>,
) -> Result<PullVerbOutcome> {
    // No pre-created destination directories: the session sink creates
    // each write target's parent chain itself (including the
    // single-file case, where `dest_root` IS the target file path and
    // must never be mkdir'd) — pinned by
    // `single_file_pull_lands_at_the_target_file_path` against a
    // missing parent. The old pull's explicit parent-creation step is
    // redundant on this path.
    let options = PullSessionOptions {
        run: execution.run.clone(),
        compare_mode: execution.compare_mode,
        ignore_existing: execution.ignore_existing,
        require_complete_scan: execution.require_complete_scan,
        source_removed_after: execution.source_removed_after,
        drop_windows_metadata: execution.drop_windows_metadata,
        // `--force-grpc`: the session's in-stream byte carrier is the
        // gRPC-fallback lane (otp-8).
        in_stream_bytes: execution.force_grpc,
        resume: execution.resume,
        resume_block_size: execution.resume_block_size,
        filter: execution.filter,
        mirror_enabled: execution.mirror_mode,
        mirror_kind: if execution.mirror_mode {
            execution.mirror_kind
        } else {
            MirrorMode::Off
        },
        byte_progress: None,
        progress: progress.cloned(),
        trace_data_plane: execution.trace_data_plane,
        lifecycle_trace: execution.lifecycle_trace,
        // ph-1: this end is the DESTINATION of a two-machine session
        // driven from this CLI process. The key names the peer it pulled
        // from and the local root the bytes landed in — the pair that
        // makes two pulls comparable.
        perf: execution
            .perf_history
            .then(|| {
                cli_record_sink(RouteTag {
                    topology: Topology::Remote,
                    local_role: LocalRole::Destination,
                    initiator: Initiator::Cli,
                    peer_key: Some(format!(
                        "{}:{}",
                        execution.remote.host,
                        execution.dest_root.display()
                    )),
                })
            })
            .flatten(),
        stall_limit: None,
    };
    // win-1: boxed so the verb's caller holds a pointer to the session.
    let outcome = Box::pin(run_pull_session(
        &execution.remote,
        execution.dest_root.clone(),
        options,
    ))
    .await
    .with_context(|| {
        format!(
            "pulling from {} into {}",
            execution.remote_label,
            execution.dest_root.display()
        )
    })?;

    Ok(PullVerbOutcome {
        summary: outcome.summary,
        dest_root: execution.dest_root,
    })
}

/// Inputs for [`run_delegated_pull`]. Primitive fields only —
/// no clap, no presentation. CLI builds this from
/// `&TransferArgs`; the future TUI builds it directly.
pub struct DelegatedPullExecution {
    pub src: RemoteEndpoint,
    pub dst: RemoteEndpoint,
    pub options: DelegatedSpecOptions,
    pub trace_data_plane: bool,
    pub dst_label: String,
    /// Detach the transfer from the calling CLI. When true,
    /// the destination daemon's `tx.closed()` race disarms,
    /// so client disconnect no longer drops the transfer.
    /// The CLI can exit after observing the daemon's
    /// `Started` event. Only valid on remote→remote
    /// delegated transfers (any route with a local endpoint
    /// has the CLI in the byte path and rejects the flag
    /// upstream).
    pub detach: bool,
    pub lifecycle_trace: TransferLifecycleTrace,
    /// ph-1: see [`PushExecution::perf_history`]. The coordinator runs
    /// no session of its own, so [`run_delegated_pull`] records the
    /// delegated run directly — and only when it stays to observe the
    /// summary (a `detach` run exits before one exists).
    pub perf_history: bool,
    /// JOB_LOGS jl-2: the run this job belongs to, sent in the request
    /// and forwarded by the destination daemon to the source daemon.
    pub run: crate::job_log::RunTag,
}

/// Output of [`run_delegated_pull`]. The `src` / `dst` endpoints
/// are echoed back so the caller's printer can reference them
/// without keeping its own copies.
///
/// `summary` is the destination daemon's re-encode of the session
/// [`TransferSummary`] it computed, so it carries the same
/// destination-attested account the direct routes surface —
/// including the contained per-file failure report (cr-pfc4-1). A
/// returned outcome is therefore NOT proof that every file landed:
/// consult [`DelegatedPullOutcome::files_failed`] /
/// [`DelegatedPullOutcome::contained_failures`] before treating a
/// delegated run as an unqualified success.
pub struct DelegatedPullOutcome {
    pub summary: DelegatedPullSummary,
    pub src: RemoteEndpoint,
    pub dst: RemoteEndpoint,
}

impl DelegatedPullOutcome {
    /// Exact number of files the destination could not materialize
    /// while the rest of the transfer landed (pfc-4,
    /// D-2026-07-30-1). Always the full count, even when the named
    /// detail below is capped — a delegated mirror is the topology
    /// where contained failures are reported rather than made
    /// session-fatal, so this is the only signal that a "complete"
    /// delegated run is missing files.
    pub fn files_failed(&self) -> u64 {
        self.summary.files_failed
    }
    /// The named subset of [`DelegatedPullOutcome::files_failed`], in
    /// the same in-memory shape `LocalMirrorSummary::failures`
    /// carries, so one renderer serves every topology (pfc-5 owns the
    /// rendering and the exit-code semantics). Sender-capped at 64
    /// entries: a list shorter than the count means "capped", never
    /// "some failures were forgotten".
    pub fn contained_failures(&self) -> Vec<FileFailure> {
        delegated_summary_failures(&self.summary)
    }
    /// ssc-6: the exact failed-path set for retry passes, and whether the
    /// sender had to truncate it (see `TransferSummary.failed_paths`).
    pub fn failed_paths(&self) -> (&[String], bool) {
        (
            &self.summary.failed_paths,
            self.summary.failed_paths_truncated,
        )
    }
    /// cr-ecm13-3: the exact bytes of the failed paths whose names are not
    /// text, at their places (see `TransferSummary.failed_paths_raw`), and
    /// of those that left an incomplete copy.
    pub fn failed_paths_raw(&self) -> &[Vec<u8>] {
        &self.summary.failed_paths_raw
    }

    /// cr-r49-1: whether each failed path is an entry the source's scan
    /// could not read, at its place (see `TransferSummary.failed_paths_unread`).
    pub fn failed_paths_unread(&self) -> &[bool] {
        &self.summary.failed_paths_unread
    }

    /// TREE_FIDELITY D7 (slice 3): what each failed path is the entry of —
    /// slice 5: a file's, a directory's or a link's — at its place (see
    /// `TransferSummary.failed_paths_kind`).
    pub fn failed_paths_kind(&self) -> &[i32] {
        &self.summary.failed_paths_kind
    }

    pub fn left_in_place_raw(&self) -> &[Vec<u8>] {
        &self.summary.left_in_place_raw
    }

    /// cr-rework-1: the failed paths that left this run's own incomplete
    /// copy at the destination (see `TransferSummary.left_in_place`).
    pub fn left_in_place(&self) -> (&[String], bool) {
        (
            &self.summary.left_in_place,
            self.summary.left_in_place_truncated,
        )
    }
    /// cr-rework-3: the failed paths whose incomplete copy the
    /// destination removed (see `TransferSummary.removed_incomplete`).
    pub fn removed_incomplete(&self) -> (&[String], bool) {
        (
            &self.summary.removed_incomplete,
            self.summary.removed_incomplete_truncated,
        )
    }

    /// manifest-key-display-text: the removed entries whose names are not
    /// text, by their exact bytes (see
    /// `TransferSummary.removed_incomplete_raw`).
    pub fn removed_incomplete_raw(&self) -> &[Vec<u8>] {
        &self.summary.removed_incomplete_raw
    }
}

/// Per-stream state tracked while consuming `BytesProgress`
/// messages. `files_completed` / `bytes_completed` are
/// monotonic counters from the daemon; we use them to compute
/// deltas against the CLI's [`RemoteTransferProgress`] channel.
/// This is the aggregate lane of the `ProgressEvent` contract
/// (see `crate::remote::transfer::progress`): only counters
/// are visible here, so file deltas ride `Payload.files` and no
/// `FileComplete` is ever emitted.
#[derive(Default)]
struct DelegatedBytesProgressState {
    files_completed: u64,
    bytes_completed: u64,
    files_total: u64,
    bytes_total: u64,
}

fn report_delegated_totals(
    progress: Option<&RemoteTransferProgress>,
    state: &mut DelegatedBytesProgressState,
    files_total: u64,
    bytes_total: u64,
) {
    let file_delta = files_total
        .saturating_sub(state.files_total)
        .try_into()
        .unwrap_or(usize::MAX);
    let byte_delta = bytes_total.saturating_sub(state.bytes_total);
    state.files_total = state.files_total.max(files_total);
    state.bytes_total = state.bytes_total.max(bytes_total);
    if let Some(progress) = progress {
        if file_delta > 0 || byte_delta > 0 {
            progress.report_manifest_batch(file_delta, byte_delta);
        }
    }
}

fn report_bytes_progress(
    progress: Option<&RemoteTransferProgress>,
    state: &mut DelegatedBytesProgressState,
    bytes: &BytesProgress,
) {
    report_delegated_totals(progress, state, bytes.files_total, bytes.bytes_total);
    if let Some(progress) = progress {
        let file_delta = bytes
            .files_completed
            .saturating_sub(state.files_completed)
            .try_into()
            .unwrap_or(usize::MAX);
        let byte_delta = bytes.bytes_completed.saturating_sub(state.bytes_completed);
        state.files_completed = state.files_completed.max(bytes.files_completed);
        state.bytes_completed = state.bytes_completed.max(bytes.bytes_completed);
        if file_delta > 0 || byte_delta > 0 {
            progress.report_payload(file_delta, byte_delta);
        }
    }
}

/// Map a daemon-side `DelegatedPullError` to a human-readable
/// CLI-facing report.
///
/// cr-r49-5: the report carries the kind of the transport failure the
/// destination daemon met, as it sent it (`transport_failure`), so
/// `--retry` decides on it exactly as on a failure of its own connection
/// (`remote::retry::is_retryable`). It came as words alone, and a source
/// that refused the destination's connection was never tried again. A
/// refusal the daemon meant carries no kind and stays final.
pub fn map_delegated_error(error: &DelegatedPullError) -> eyre::Report {
    let message = error.upstream_message.as_str();
    let phase = DelegatedPullPhase::try_from(error.phase).unwrap_or(DelegatedPullPhase::Unknown);
    let display = match phase {
        DelegatedPullPhase::DelegationRejected => {
            format!("delegation rejected by destination daemon: {message}")
        }
        DelegatedPullPhase::ConnectSource => {
            // Remote→remote is delegated-only (D-2026-07-11-1 removed
            // the CLI relay), so the unreachable-source topology has no
            // flag to point at — the manual two-hop is the workaround.
            format!(
                "destination daemon cannot reach source ({message}); if this host can \
                 reach both daemons, pull to a local path first, then push it"
            )
        }
        DelegatedPullPhase::Negotiate => format!("source refused delegated pull: {message}"),
        DelegatedPullPhase::Transfer => format!("delegated transfer failed: {message}"),
        DelegatedPullPhase::Apply => {
            format!("destination failed to apply delegated transfer: {message}")
        }
        DelegatedPullPhase::Unknown => format!("delegated transfer failed: {message}"),
    };
    eyre::Report::new(
        TransferLifecycleFailure::new(delegated_phase_outcome(phase as i32), display)
            .with_io_kind(crate::remote::retry::io_kind_of_transport_failure(
                error.transport_failure,
            ))
            .with_so_far(error.so_far)
            .with_cancelled(error.cancelled),
    )
}

fn delegated_report(outcome: TransferLifecycleOutcome, message: impl Into<String>) -> eyre::Report {
    eyre::Report::new(TransferLifecycleFailure::new(outcome, message))
}

/// d2d-cli-connection-kind-lost: the report of a gRPC status on this
/// command's OWN connection to the destination daemon — the delegated
/// RPC's opening, or its stream — with the status's outcome and the kind
/// of the transport failure beneath it, read from the status's chain of
/// sources ([`crate::remote::retry::io_kind_in`]) as every other route
/// reads it. The status was formatted as words alone, and a destination
/// that reset the connection ("operation was canceled") was never tried
/// again. A status the daemon answered has no I/O beneath it and carries
/// no kind: it stays final.
fn delegated_status_report(status: &tonic::Status, message: impl Into<String>) -> eyre::Report {
    eyre::Report::new(
        TransferLifecycleFailure::new(delegated_status_outcome(status), message)
            .with_io_kind(crate::remote::retry::io_kind_in(status)),
    )
}

fn delegated_status_outcome(status: &tonic::Status) -> TransferLifecycleOutcome {
    match status.code() {
        Code::PermissionDenied
        | Code::Unauthenticated
        | Code::Unimplemented
        | Code::FailedPrecondition
        | Code::InvalidArgument => TransferLifecycleOutcome::Refused,
        _ => TransferLifecycleOutcome::Error,
    }
}

fn delegated_phase_outcome(phase: i32) -> TransferLifecycleOutcome {
    match DelegatedPullPhase::try_from(phase).unwrap_or(DelegatedPullPhase::Unknown) {
        DelegatedPullPhase::DelegationRejected | DelegatedPullPhase::Negotiate => {
            TransferLifecycleOutcome::Refused
        }
        _ => TransferLifecycleOutcome::Error,
    }
}

/// Extract the `(module, destination_path)` pair the
/// `DelegatedPullRequest` needs from a parsed
/// [`RemoteEndpoint`]. Errors on `RemotePath::Discovery` —
/// remote destinations always require an explicit module or
/// root.
pub fn destination_spec_fields(dst: &RemoteEndpoint) -> Result<(String, String)> {
    match &dst.path {
        RemotePath::Module { module, rel_path } => {
            Ok((
                module.clone(),
                crate::path_posix::request_path_to_posix(rel_path),
            ))
        }
        RemotePath::Root { rel_path } => Ok((
            String::new(),
            crate::path_posix::request_path_to_posix(rel_path),
        )),
        RemotePath::Discovery => bail!(
            "remote destination must include a module or root (e.g., server:/module/ or server://path){}",
            crate::endpoints::local_path_hint(&dst.host)
        ),
    }
}

/// grpc-carrier-no-stall-limit: open the `DelegatedPull` call. The
/// destination daemon answers it at once — the transfer runs after — so
/// one not answered within the stall limit ends as stalled: a status whose
/// source is an I/O error of kind `TimedOut`, as `--retry` reads it. A link
/// silent before the first byte waited for the keep-alive.
async fn open_delegated_pull(
    client: &mut crate::generated::blit_client::BlitClient<crate::client::BlitChannel>,
    request: DelegatedPullRequest,
) -> std::result::Result<
    tonic::Response<tonic::Streaming<crate::generated::DelegatedPullProgress>>,
    tonic::Status,
> {
    open_delegated_pull_within(
        client,
        request,
        crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT,
    )
    .await
}

/// [`open_delegated_pull`] with the stall limit `limit`.
async fn open_delegated_pull_within(
    client: &mut crate::generated::blit_client::BlitClient<crate::client::BlitChannel>,
    request: DelegatedPullRequest,
    limit: std::time::Duration,
) -> std::result::Result<
    tonic::Response<tonic::Streaming<crate::generated::DelegatedPullProgress>>,
    tonic::Status,
> {
    match tokio::time::timeout(limit, client.delegated_pull(request)).await {
        Ok(opened) => opened,
        Err(_) => Err(tonic::Status::from_error(Box::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("transfer stalled: no data received for {limit:?}"),
        )))),
    }
}

/// Run a delegated remote→remote pull: build the request,
/// connect to the destination's `BlitClient`, stream the
/// payload, and return the destination's summary.
///
/// `progress` is borrowed for the duration of the call. The
/// library translates per-payload `BytesProgress` messages into
/// `report_payload` calls on the channel; CLI's printer
/// continues to consume `ProgressEvent` as before.
///
/// `on_started` fires exactly once if the destination emits a
/// `Started` event (it precedes the first byte). It is a
/// display-only hook — the CLI prints
/// `[delegation] destination pulling from <ep> (<n> stream(s))`
/// in verbose mode, and a caller that shows nothing passes a
/// no-op — so the transfer must not depend on what it does.
///
/// Errors from the destination's stream are mapped through
/// [`map_delegated_error`]; transport-level failures
/// (Unavailable, Unimplemented) get their own CLI-style hints
/// because they don't have a `phase`.
pub async fn run_delegated_pull<F>(
    execution: DelegatedPullExecution,
    progress: Option<&RemoteTransferProgress>,
    mut on_started: F,
) -> Result<DelegatedPullOutcome>
where
    F: FnMut(&DelegatedPullStarted),
{
    let lifecycle_trace = execution.lifecycle_trace.clone();
    lifecycle_trace.attach_initiator_role(SessionPhaseRole::Destination);
    let spec = delegated_spec_from_options(&execution.src, &execution.options)?;
    let (dst_module, dst_destination_path) = destination_spec_fields(&execution.dst)?;

    // ph-1: no session runs in this process — the coordinator only
    // drives two daemons — so the record is built here from the
    // destination's re-encoded summary. Read the spec's policy fields
    // before the spec moves onto the request.
    let started = std::time::Instant::now();
    let spec_compare =
        ComparisonMode::try_from(spec.compare_mode).unwrap_or(ComparisonMode::SizeMtime);
    let spec_mirrors = spec.mirror_mode != MirrorMode::Off as i32;
    // A detached CLI exits before the destination computes any summary
    // (the synthesized zero-summary in the caller is not a measurement),
    // so it has nothing honest to record.
    let perf = (execution.perf_history && !execution.detach)
        .then(|| {
            cli_record_sink(RouteTag {
                topology: Topology::RemoteToRemote,
                local_role: LocalRole::Coordinator,
                initiator: Initiator::Cli,
                peer_key: remote_peer_key(&execution.dst),
            })
        })
        .flatten();

    let request = DelegatedPullRequest {
        dst_module,
        dst_destination_path,
        src: Some(RemoteSourceLocator {
            host: execution.src.host.clone(),
            port: execution.src.port as u32,
        }),
        spec: Some(spec),
        trace_data_plane: execution.trace_data_plane,
        detach: execution.detach,
        run_id: execution.run.run_id.clone(),
        attempt: execution.run.attempt,
    };

    let uri = execution.dst.control_plane_uri();
    lifecycle_trace.record("delegated_control_connect_begin", None);
    let mut client = match crate::client::connect_with_timeout(uri.clone())
        .await
        .with_context(|| format!("connecting to destination {}", execution.dst_label))
    {
        Ok(client) => {
            lifecycle_trace.record(
                "delegated_control_connect_end",
                Some(TransferLifecycleOutcome::Success),
            );
            client
        }
        Err(err) => {
            lifecycle_trace.record(
                "delegated_control_connect_end",
                Some(TransferLifecycleOutcome::Error),
            );
            return Err(err);
        }
    };

    lifecycle_trace.record("delegated_rpc_open_begin", None);
    let response = match open_delegated_pull(&mut client, request).await {
        Ok(response) => {
            lifecycle_trace.record(
                "delegated_rpc_open_end",
                Some(TransferLifecycleOutcome::Success),
            );
            response
        }
        Err(status) => {
            let outcome = delegated_status_outcome(&status);
            lifecycle_trace.record("delegated_rpc_open_end", Some(outcome));
            let message = if status.code() == Code::Unimplemented {
                "destination daemon does not implement DelegatedPull; upgrade the destination \
                 daemon"
                    .to_string()
            } else if status.code() == Code::Unavailable {
                format!(
                    "destination daemon is unavailable for delegated pull ({})",
                    status.message()
                )
            } else {
                format!(
                    "delegated remote-to-remote transfer failed: {}",
                    status.message()
                )
            };
            return Err(delegated_status_report(&status, message));
        }
    };
    let mut stream = response.into_inner();

    let mut summary: Option<DelegatedPullSummary> = None;
    let mut failure: Option<eyre::Report> = None;
    let mut failure_outcome = TransferLifecycleOutcome::Error;
    let mut bytes_progress_state = DelegatedBytesProgressState::default();

    loop {
        let message = match stream.message().await {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(status) => {
                failure_outcome = delegated_status_outcome(&status);
                let message = if status.code() == Code::Unavailable {
                    format!("delegation stream lost ({})", status.message())
                } else {
                    format!("delegation stream failed: {}", status.message())
                };
                failure = Some(delegated_status_report(&status, message));
                break;
            }
        };
        match message.payload {
            Some(DelegatedPayload::Started(started)) => {
                on_started(&started);
            }
            Some(DelegatedPayload::ManifestBatch(batch)) => {
                report_delegated_totals(
                    progress,
                    &mut bytes_progress_state,
                    batch.file_count,
                    batch.total_bytes,
                );
            }
            Some(DelegatedPayload::BytesProgress(bytes)) => {
                report_bytes_progress(progress, &mut bytes_progress_state, &bytes);
            }
            Some(DelegatedPayload::Summary(done)) => {
                summary = Some(*done);
                break;
            }
            Some(DelegatedPayload::Error(error)) => {
                failure_outcome = delegated_phase_outcome(error.phase);
                failure = Some(map_delegated_error(&error));
                break;
            }
            None => {}
        }
    }

    if let Some(error) = failure {
        lifecycle_trace.record("delegated_body_return", Some(failure_outcome));
        return Err(error);
    }

    let Some(summary) = summary else {
        lifecycle_trace.record(
            "delegated_body_return",
            Some(TransferLifecycleOutcome::Error),
        );
        return Err(eyre!("delegation ended before summary"));
    };
    // Session-level classification only: `Success` here means the
    // delegation ran to its summary, exactly as the direct routes
    // classify a session that contained per-file failures. It is NOT a
    // claim that every file landed — that verdict is
    // `summary.files_failed` / `summary.failures`, carried on the
    // outcome for the caller (pfc-5 owns rendering and exit codes).
    lifecycle_trace.record(
        "delegated_body_return",
        Some(TransferLifecycleOutcome::Success),
    );

    record_session_history(
        perf.as_ref(),
        SessionRecordFacts {
            mirror_enabled: spec_mirrors,
            compare_mode: spec_compare,
            files: summary.files_transferred,
            bytes: summary.bytes_transferred,
            files_failed: summary.files_failed,
            elapsed: started.elapsed(),
        },
    );

    Ok(DelegatedPullOutcome {
        summary,
        src: execution.src,
        dst: execution.dst,
    })
}

/// "Fire and forget" variant of [`run_delegated_pull`] for the
/// CLI's `--detach` flow. Opens the delegated_pull RPC,
/// receives the first `Started` event (which now carries the
/// daemon-assigned `transfer_id` after m-jobs-3), and returns
/// without consuming the rest of the stream. Dropping the
/// returned tuple's response stream closes the receiver — but
/// the daemon-side spawn closure honors `execution.detach` and
/// completes the transfer regardless.
///
/// Returns the `DelegatedPullStarted` payload (which the CLI
/// uses to print the transfer id + cancel hint) plus the
/// destination endpoint so the caller can format display
/// strings without re-parsing.
///
/// Refuses to proceed if `execution.detach` is `false` — the
/// detached semantic is meaningless on a tx.closed-armed
/// daemon, and the caller would mistakenly return success
/// while the daemon drops the transfer the moment we drop the
/// stream.
pub async fn run_delegated_pull_until_started(
    execution: DelegatedPullExecution,
) -> Result<(DelegatedPullStarted, RemoteEndpoint)> {
    let lifecycle_trace = execution.lifecycle_trace.clone();
    lifecycle_trace.attach_initiator_role(SessionPhaseRole::Destination);
    if !execution.detach {
        return Err(eyre!(
            "run_delegated_pull_until_started requires execution.detach=true"
        ));
    }

    let spec = delegated_spec_from_options(&execution.src, &execution.options)?;
    let (dst_module, dst_destination_path) = destination_spec_fields(&execution.dst)?;

    let request = DelegatedPullRequest {
        dst_module,
        dst_destination_path,
        src: Some(RemoteSourceLocator {
            host: execution.src.host.clone(),
            port: execution.src.port as u32,
        }),
        spec: Some(spec),
        trace_data_plane: execution.trace_data_plane,
        detach: execution.detach,
        run_id: execution.run.run_id.clone(),
        attempt: execution.run.attempt,
    };

    let uri = execution.dst.control_plane_uri();
    lifecycle_trace.record("delegated_control_connect_begin", None);
    let mut client = match crate::client::connect_with_timeout(uri.clone())
        .await
        .with_context(|| format!("connecting to destination {}", execution.dst_label))
    {
        Ok(client) => {
            lifecycle_trace.record(
                "delegated_control_connect_end",
                Some(TransferLifecycleOutcome::Success),
            );
            client
        }
        Err(err) => {
            lifecycle_trace.record(
                "delegated_control_connect_end",
                Some(TransferLifecycleOutcome::Error),
            );
            return Err(err);
        }
    };

    lifecycle_trace.record("delegated_rpc_open_begin", None);
    let response = match open_delegated_pull(&mut client, request).await {
        Ok(response) => {
            lifecycle_trace.record(
                "delegated_rpc_open_end",
                Some(TransferLifecycleOutcome::Success),
            );
            response
        }
        // d2d-cli-connection-kind-lost: unlike `run_delegated_pull`'s, a
        // detached run's lost connection keeps no kind, and `--retry` does
        // not run it again: the destination runs a detached transfer
        // whether or not this command hears it start, so a second attempt
        // could run it twice at once. An open question for the owner.
        Err(status) => {
            let outcome = delegated_status_outcome(&status);
            lifecycle_trace.record("delegated_rpc_open_end", Some(outcome));
            let message = if status.code() == Code::Unimplemented {
                "destination daemon does not implement DelegatedPull; \
                 cannot detach against this daemon"
                    .to_string()
            } else if status.code() == Code::Unavailable {
                format!(
                    "destination daemon is unavailable for delegated pull ({})",
                    status.message()
                )
            } else {
                format!(
                    "delegated remote-to-remote transfer failed: {}",
                    status.message()
                )
            };
            return Err(delegated_report(outcome, message));
        }
    };
    let mut stream = response.into_inner();

    // Read the first frame and resolve. Started is the
    // daemon's first emitted payload per the
    // DelegatedPullProgress protocol; anything else (or
    // stream end) is a clear error.
    //
    // Empty `transfer_id` is a daemon-too-old signal: the
    // `Started.transfer_id` field arrived in m-jobs-3 and
    // older daemons leave it empty (proto3 default). We
    // **must** refuse here rather than return success,
    // because an older daemon also doesn't honor the
    // `detach=true` we asked for — dropping `stream` after
    // Started would let its tx.closed() race drop the
    // transfer. The caller would print a detached-success
    // message with no usable id while the transfer was
    // already cancelled.
    match stream.message().await {
        Ok(Some(message)) => match message.payload {
            Some(DelegatedPayload::Started(started)) => {
                if started.transfer_id.is_empty() {
                    lifecycle_trace.record(
                        "delegated_body_return",
                        Some(TransferLifecycleOutcome::Refused),
                    );
                    return Err(delegated_report(
                        TransferLifecycleOutcome::Refused,
                        "destination daemon is older than m-jobs-3 and cannot detach \
                         this transfer (Started.transfer_id was empty, and dropping \
                         the stream would cancel the transfer on an older daemon). \
                         Upgrade the destination daemon, or retry without --detach.",
                    ));
                }
                // Dropping `stream` here closes the receiver
                // → daemon's tx.closed() resolves. With
                // detach=true the daemon ignores that and
                // keeps the transfer running.
                drop(stream);
                lifecycle_trace.record(
                    "delegated_body_return",
                    Some(TransferLifecycleOutcome::Success),
                );
                Ok((started, execution.dst))
            }
            Some(DelegatedPayload::Error(error)) => {
                lifecycle_trace.record(
                    "delegated_body_return",
                    Some(delegated_phase_outcome(error.phase)),
                );
                Err(map_delegated_error(&error))
            }
            _ => {
                lifecycle_trace.record(
                    "delegated_body_return",
                    Some(TransferLifecycleOutcome::Error),
                );
                Err(eyre!(
                    "delegated pull emitted a non-Started payload before Started"
                ))
            }
        },
        Ok(None) => {
            lifecycle_trace.record(
                "delegated_body_return",
                Some(TransferLifecycleOutcome::Error),
            );
            Err(eyre!("delegated pull stream closed before Started"))
        }
        Err(status) => {
            let outcome = delegated_status_outcome(&status);
            lifecycle_trace.record("delegated_body_return", Some(outcome));
            Err(delegated_report(
                outcome,
                format!(
                    "delegation stream failed before Started: {}",
                    status.message()
                ),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    //! Delegated-pull helper coverage. (The R46-F3
    //! `delete_listed_paths` containment tests that used to open
    //! this module died with the daemon-authored delete list at
    //! otp-10c-2 — mirror deletions are in-session and never cross
    //! the wire, so there is no list to contain.)

    use super::*;

    /// grpc-carrier-no-stall-limit: the command's own connection to a
    /// destination daemon, silent before the first byte — taken, and never
    /// answered — ends the opening of the delegated pull at the stall
    /// limit, a timeout `--retry` acts on. It waited for the keep-alive.
    #[tokio::test]
    async fn a_delegated_pull_whose_opening_is_never_answered_ends_as_stalled() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let silent = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            drop(socket);
        });
        let mut client = crate::client::connect_with_timeout(format!("http://{addr}"))
            .await
            .expect("the connection is made");
        let limit = std::time::Duration::from_millis(300);
        let status = tokio::time::timeout(
            limit * 20,
            open_delegated_pull_within(&mut client, DelegatedPullRequest::default(), limit),
        )
        .await
        .expect("the opening is bounded")
        .expect_err("nothing answered");
        assert_eq!(
            crate::remote::retry::io_kind_in(&status),
            Some(std::io::ErrorKind::TimedOut),
            "{status:?}"
        );
        let report = delegated_status_report(&status, status.message().to_string());
        assert!(crate::remote::retry::is_retryable(&report), "{report:#}");
        silent.abort();
    }

    #[tokio::test]
    async fn run_delegated_pull_until_started_refuses_non_detach() {
        // Guard: if a caller asks for the "exit after Started"
        // path without setting `execution.detach = true`, the
        // function refuses synchronously instead of opening
        // the RPC. Otherwise dropping the stream after Started
        // would let the daemon's tx.closed() race drop the
        // transfer.
        use crate::remote::endpoint::RemoteEndpoint;
        use crate::remote::RemotePath;
        let endpoint = RemoteEndpoint {
            host: "127.0.0.1".to_string(),
            port: 1,
            path: RemotePath::Module {
                module: "m".to_string(),
                rel_path: PathBuf::new(),
            },
        };
        let execution = DelegatedPullExecution {
            src: endpoint.clone(),
            dst: endpoint,
            options: DelegatedSpecOptions::default(),
            trace_data_plane: false,
            dst_label: "x".to_string(),
            detach: false,
            lifecycle_trace: Default::default(),
            // Never touch the operator's real store from a test.
            perf_history: false,
            run: Default::default(),
        };
        let err = run_delegated_pull_until_started(execution)
            .await
            .expect_err("non-detach execution must be refused");
        assert!(
            err.to_string().contains("requires execution.detach=true"),
            "got: {err}"
        );
    }

    /// d2d-cli-connection-kind-lost: a status on the command's own
    /// connection to the destination daemon keeps the kind of the
    /// transport failure beneath it, so `--retry` acts on it, and keeps
    /// its outcome; a status the daemon answered carries none, whatever
    /// its words, and stays final.
    #[test]
    fn a_status_on_the_destination_connection_keeps_its_kind() {
        use crate::remote::retry::is_retryable;
        use crate::remote::transfer::lifecycle_trace::outcome_for_report;
        let reset = tonic::Status::from_error(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        )));
        let lost = delegated_status_report(&reset, "delegation stream lost");
        assert!(is_retryable(&lost), "{lost:#}");
        assert_eq!(
            lost.downcast_ref::<TransferLifecycleFailure>()
                .and_then(TransferLifecycleFailure::io_kind),
            Some(std::io::ErrorKind::ConnectionReset)
        );
        assert_eq!(outcome_for_report(&lost), TransferLifecycleOutcome::Error);
        for meant in [
            tonic::Status::permission_denied("connection reset by the gate"),
            tonic::Status::unimplemented("broken pipe"),
            tonic::Status::unavailable("operation was canceled"),
        ] {
            let report = delegated_status_report(&meant, meant.message().to_string());
            assert!(!is_retryable(&report), "{meant:?}");
            assert_eq!(
                outcome_for_report(&report),
                delegated_status_outcome(&meant),
                "{meant:?}"
            );
        }
    }

    // Delegated-pull helper tests — moved from
    // `crates/blit-cli/src/transfers/remote_remote_direct.rs::tests`
    // in the a0-delegated-execution slice so the helpers and their
    // coverage live together.

    use crate::remote::transfer::{ProgressEvent, RemoteTransferProgress};
    use tokio::sync::mpsc;

    fn delegated_endpoint(path: RemotePath) -> RemoteEndpoint {
        RemoteEndpoint {
            host: "localhost".to_string(),
            port: 9031,
            path,
        }
    }

    /// cr-pfc4-1: the destination's contained failure report has to be
    /// readable off the delegated outcome the initiator gets back — the
    /// exact count plus every entry the sender carried. A delegated
    /// mirror reports contained failures instead of faulting, so an
    /// outcome that hides them is the silent-data-loss surface.
    #[test]
    fn delegated_outcome_surfaces_the_destination_failure_report() {
        use crate::remote::transfer::delegated_summary_from_session;
        use crate::remote::transfer::sink::{SinkOutcome, MAX_REPORTED_FILE_FAILURES};

        let mut contained = SinkOutcome::written(2, 20);
        for index in 0..(MAX_REPORTED_FILE_FAILURES + 6) {
            contained.record_failure(format!("dir/f{index}.bin"), format!("synthetic {index}"));
        }
        let session_summary = TransferSummary {
            failed_paths_raw: Vec::new(),
            source_ticket: Vec::new(),
            files_transferred: 2,
            bytes_transferred: 20,
            entries_deleted: 0,
            in_stream_carrier_used: false,
            files_resumed: 0,
            files_failed: contained.files_failed_total,
            failures: contained.wire_failures(),
            failed_paths: Vec::new(),
            failed_paths_truncated: false,
            left_in_place: Vec::new(),
            left_in_place_truncated: false,
            removed_incomplete: Vec::new(),
            removed_incomplete_truncated: false,
            left_in_place_raw: Vec::new(),
            failed_paths_unread: Vec::new(),
            clashes: Vec::new(),
            clashes_truncated: false,
            failed_paths_place: Vec::new(),
            removed_incomplete_raw: Vec::new(),
            directories_made: 0,
            source_empty: false,
            failed_paths_kind: Vec::new(),
            not_carried: Vec::new(),
            not_carried_named: Vec::new(),
            not_carried_named_truncated: false,
            links_made: 0,
        };
        let endpoint = delegated_endpoint(RemotePath::Module {
            module: "mod".to_string(),
            rel_path: PathBuf::new(),
        });
        let outcome = DelegatedPullOutcome {
            summary: delegated_summary_from_session(&session_summary, "peer".to_string()),
            src: endpoint.clone(),
            dst: endpoint,
        };

        assert_eq!(outcome.files_failed(), 70, "the count stays exact");
        let failures = outcome.contained_failures();
        assert_eq!(failures.len(), MAX_REPORTED_FILE_FAILURES);
        assert_eq!(failures[0].relative_path, "dir/f0.bin");
        assert_eq!(failures[0].reason, "synthetic 0");
        assert_eq!(
            failures[MAX_REPORTED_FILE_FAILURES - 1].relative_path,
            format!("dir/f{}.bin", MAX_REPORTED_FILE_FAILURES - 1)
        );
    }

    /// ph-1: the remote `peer_key` renders the endpoint's canonical
    /// identity, so a module export and the default root export can
    /// never share a key (and thus never share a seed or an aggregate).
    #[test]
    fn remote_peer_key_distinguishes_module_and_root_targets() {
        let module = delegated_endpoint(RemotePath::Module {
            module: "mod".to_string(),
            rel_path: PathBuf::from("a").join("b"),
        });
        assert_eq!(
            remote_peer_key(&module).as_deref(),
            Some("localhost:/mod/a/b")
        );

        let module_root = delegated_endpoint(RemotePath::Module {
            module: "mod".to_string(),
            rel_path: PathBuf::new(),
        });
        assert_eq!(
            remote_peer_key(&module_root).as_deref(),
            Some("localhost:/mod/")
        );

        let root = delegated_endpoint(RemotePath::Root {
            rel_path: PathBuf::from("mod"),
        });
        assert_eq!(remote_peer_key(&root).as_deref(), Some("localhost://mod"));

        // A discovery form addresses no transfer target, so it keys
        // nothing rather than inventing an identity.
        assert_eq!(
            remote_peer_key(&delegated_endpoint(RemotePath::Discovery)),
            None
        );
    }

    #[test]
    fn destination_fields_for_module_root_use_dot_path() {
        let dst = delegated_endpoint(RemotePath::Module {
            module: "mod".to_string(),
            rel_path: PathBuf::new(),
        });
        let (module, path) = destination_spec_fields(&dst).unwrap();
        assert_eq!(module, "mod");
        assert_eq!(path, ".");
    }

    #[test]
    fn destination_fields_for_subpath_normalize_forward_slashes() {
        let dst = delegated_endpoint(RemotePath::Module {
            module: "mod".to_string(),
            rel_path: PathBuf::from("a").join("b"),
        });
        let (module, path) = destination_spec_fields(&dst).unwrap();
        assert_eq!(module, "mod");
        assert_eq!(path, "a/b");
    }

    #[test]
    fn bytes_progress_reports_cumulative_values_as_deltas() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        let mut state = DelegatedBytesProgressState::default();

        report_bytes_progress(
            Some(&progress),
            &mut state,
            &BytesProgress {
                files_completed: 1,
                files_total: 3,
                bytes_completed: 1024,
                bytes_total: 4096,
            },
        );
        report_bytes_progress(
            Some(&progress),
            &mut state,
            &BytesProgress {
                files_completed: 2,
                files_total: 3,
                bytes_completed: 4096,
                bytes_total: 4096,
            },
        );

        assert!(matches!(
            rx.try_recv().unwrap(),
            ProgressEvent::ManifestBatch {
                files: 3,
                bytes: 4096
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ProgressEvent::Payload {
                files: 1,
                bytes: 1024
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ProgressEvent::Payload {
                files: 1,
                bytes: 3072
            }
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn bytes_progress_duplicate_cumulative_update_is_not_counted_twice() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        let mut state = DelegatedBytesProgressState::default();
        let update = BytesProgress {
            files_completed: 1,
            files_total: 1,
            bytes_completed: 2048,
            bytes_total: 2048,
        };

        report_bytes_progress(Some(&progress), &mut state, &update);
        report_bytes_progress(Some(&progress), &mut state, &update);

        assert!(matches!(
            rx.try_recv().unwrap(),
            ProgressEvent::ManifestBatch {
                files: 1,
                bytes: 2048
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ProgressEvent::Payload {
                files: 1,
                bytes: 2048
            }
        ));
        assert!(rx.try_recv().is_err());
    }
}
