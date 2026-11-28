//! Destination-side handler for the `DelegatedPull` RPC.
//!
//! The CLI calls this on the destination daemon when both endpoints in
//! a `blit copy` are remote. The destination daemon validates the
//! request through the delegation gate, then (otp-9b) initiates the
//! unified `Transfer` session against the named source as DESTINATION
//! — the same choreography every transfer runs — and relays progress
//! back to the CLI. Bytes flow source→dst directly; this RPC carries
//! trigger + progress only, never payload bytes.
//!
//! See `docs/plan/REMOTE_REMOTE_DELEGATION_PLAN.md` §4.2 for the
//! ordered handler steps and §4.3 for the gate;
//! `docs/plan/ONE_TRANSFER_PATH.md` §Design (Delegated transfer) for
//! the session reroute.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use blit_core::generated::{
    delegated_pull_progress::Payload as ProgressPayload, session_error, BytesProgress,
    ComparisonMode, DelegatedPullError, DelegatedPullProgress, DelegatedPullRequest,
    DelegatedPullStarted, ManifestBatch as ProtoManifestBatch, MirrorMode, TransferOperationSpec,
    TransportFailureKind,
};
use blit_core::remote::endpoint::{RemoteEndpoint, RemotePath};
use blit_core::remote::retry::{transport_failure_in, transport_failure_kind};
use blit_core::remote::transfer::operation_spec::NormalizedTransferOperation;
use blit_core::remote::transfer::session_client::{
    connect_transfer_client_at, run_pull_session_with_client, PullSessionOptions,
    TransferOpenRefusal,
};
use blit_core::remote::transfer::{
    delegated_summary_from_session, SessionPhaseRole, TransferLifecycleOutcome,
    TransferLifecycleTrace,
};
use blit_core::transfer_session::{DestinationTarget, SessionFault};
use tokio::sync::mpsc;
use tonic::Status;

use crate::active_jobs::{ActiveJobProgress, JobProgressSnapshot};
use crate::delegation_gate::{validate_source, GateDenial, HostResolver, LocatorView, StdResolver};
use crate::metrics::TransferMetrics;
use crate::runtime::{ModuleConfig, RootExport};
use crate::service::util::{resolve_contained_path, resolve_module};

/// Validate the wire spec via the same `NormalizedTransferOperation::from_spec`
/// boundary that push and pull_sync use (R30-F3). Catches bad
/// spec_version, malformed FilterSpec globs, and contradictory flag
/// combinations before the handler does any DNS resolution, outbound
/// connect, or manifest enumeration. The normalized form is
/// discarded — the wire spec travels onward verbatim — but the
/// validation side-effect protects src from surfaces an
/// already-rejected-by-this-receiver shape would let through.
///
/// Returns the original spec unchanged on success so callers can keep
/// using the wire shape. Returns a phase-bearing error string on
/// failure.
pub(crate) fn validate_spec(spec: TransferOperationSpec) -> Result<TransferOperationSpec, String> {
    // (The ue-r2-1h metadata_only rejection that used to follow the
    // normalization died with the field at otp-10c-2 — the relay scan
    // shape it guarded against no longer exists on the wire.)
    NormalizedTransferOperation::from_spec(spec.clone()).map_err(|e| format!("{e:#}"))?;
    Ok(spec)
}

/// True iff the validated `mirror_mode` field on a `TransferOperationSpec`
/// authorizes deletions on the destination (R32-F1).
///
/// Only `MirrorMode::FilteredSubset` and `MirrorMode::All` cause
/// dst-side deletions. `Off` and `Unspecified` (the proto3 default
/// for an omitted field) must NOT trigger any unlink, even if the
/// source daemon attaches a non-empty `paths_to_delete` to its
/// pull report — a buggy or hostile source could otherwise cause
/// in-scope destination files to vanish during a plain copy.
///
/// The CLI applies the same gate at
/// `crates/blit-cli/src/transfers/remote.rs:304`. This helper exists
/// so the daemon's gate is testable without mocking the full
/// `pull_sync_with_spec` flow.
pub(crate) fn delete_list_authorized(mirror_mode_proto: i32) -> bool {
    mirror_mode_proto == MirrorMode::FilteredSubset as i32
        || mirror_mode_proto == MirrorMode::All as i32
}

/// Classify a session error onto the wire error phase (review otp-9b
/// F3): every `Transfer`-open failure is a NEGOTIATE-phase failure —
/// structurally, via [`TransferOpenRefusal`], exactly as the old typed
/// `PullSyncError` boundary treated every pre-response RPC failure
/// (R37-F1) — and a mid-session `SessionFault` phases by its code
/// (handshake refusals → NEGOTIATE; everything else → TRANSFER).
fn session_error_phase(err: &eyre::Report) -> blit_core::generated::delegated_pull_error::Phase {
    use blit_core::generated::delegated_pull_error::Phase;
    if err.downcast_ref::<TransferOpenRefusal>().is_some() {
        return Phase::Negotiate;
    }
    match err.downcast_ref::<SessionFault>().map(|f| f.code) {
        Some(
            session_error::Code::BuildMismatch
            | session_error::Code::ModuleUnknown
            | session_error::Code::ReadOnly
            | session_error::Code::DelegationRefused
            | session_error::Code::ScanIncomplete
            // otp-10b-1: refused at OPEN, before any transfer work.
            | session_error::Code::ChecksumDisabled,
        ) => Phase::Negotiate,
        _ => Phase::Transfer,
    }
}

/// Build the phased error a failed delegated pull ends with — a refusal
/// this daemon means, carrying no transport failure.
fn phased_error(phase: i32, message: impl Into<String>) -> DelegatedPullError {
    DelegatedPullError {
        upstream_message: message.into(),
        phase,
        transport_failure: TransportFailureKind::Unspecified as i32,
        so_far: None,
        cancelled: false,
    }
}

/// cr-r49-5: the phased error of a failure that `err` reports, with the
/// kind of the transport failure beneath it as a field — read from the
/// report's types ([`transport_failure_in`]), never from its words. A
/// refused, reset, unreachable or timed-out connection to the source, and
/// the source gone in mid-transfer, cross to the initiator as the kind its
/// `--retry` decides by; they crossed as text alone. A refusal the source
/// meant (another contract, a module it does not have, a read-only one,
/// its own gate) carries no kind.
fn phased_error_from(
    phase: i32,
    message: impl Into<String>,
    err: &eyre::Report,
) -> DelegatedPullError {
    DelegatedPullError {
        transport_failure: transport_failure_in(err) as i32,
        ..phased_error(phase, message)
    }
}

fn delegated_terminal_outcome(error: &DelegatedPullError) -> TransferLifecycleOutcome {
    use blit_core::generated::delegated_pull_error::Phase;
    match Phase::try_from(error.phase).unwrap_or(Phase::Unknown) {
        Phase::DelegationRejected | Phase::Negotiate => TransferLifecycleOutcome::Refused,
        _ => TransferLifecycleOutcome::Error,
    }
}

async fn finish_delegated_lifecycle(
    lifecycle_trace: &TransferLifecycleTrace,
    outcome: TransferLifecycleOutcome,
) {
    lifecycle_trace.record("delegated_terminal", Some(outcome));
    lifecycle_trace.flush_async().await;
}

fn delegated_bytes_progress(progress: JobProgressSnapshot) -> DelegatedPullProgress {
    DelegatedPullProgress {
        payload: Some(ProgressPayload::BytesProgress(BytesProgress {
            files_completed: progress.files_completed,
            files_total: progress.files_total,
            bytes_completed: progress.bytes_completed,
            bytes_total: progress.bytes_total,
        })),
    }
}

/// Run a delegated session while relaying cumulative bytes onto its response
/// stream. Tick sends are non-blocking: a slow client may miss an intermediate
/// snapshot, then receives the newest cumulative value on a later tick. The
/// final changed value is sent before the caller can publish its summary.
async fn relay_delegated_byte_progress<F, T>(
    transfer: F,
    tx: &mpsc::Sender<Result<DelegatedPullProgress, Status>>,
    job_progress: &ActiveJobProgress,
    tick: Duration,
) -> T
where
    F: Future<Output = T>,
{
    tokio::pin!(transfer);
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_emitted = JobProgressSnapshot::default();

    loop {
        tokio::select! {
            biased;
            result = &mut transfer => {
                let completed = job_progress.snapshot();
                if completed != last_emitted {
                    let _ = tx.send(Ok(delegated_bytes_progress(completed))).await;
                }
                return result;
            }
            _ = ticker.tick() => {
                let completed = job_progress.snapshot();
                if completed != last_emitted
                    && tx.try_send(Ok(delegated_bytes_progress(completed))).is_ok()
                {
                    last_emitted = completed;
                }
            }
        }
    }
}

/// Spawn the destination-side delegated pull. Drains a one-shot RPC
/// request into a streaming response. The `tx` is the reply channel
/// the gRPC layer hands us; the handler is responsible for emitting
/// progress events and final summary/error onto it.
///
/// Returns `Ok(())` if `run_delegated_pull` completed without error, or
/// the failure's reason — the text of the phased error sent on `tx` —
/// if it failed. §3.1 followup: the caller uses this to flip the
/// `--metrics` completion line `ok` bit and increment `errors`. Pre-fix
/// the function returned `()` so a handler failure looked identical to
/// success on the operator-facing metric line. RELEASE_1_0 G3: the
/// caller records the reason on the job's row, so `blit jobs list`
/// says why the job failed — it used to carry only a fixed marker.
pub(crate) async fn handle_delegated_pull(
    req: DelegatedPullRequest,
    modules: Arc<tokio::sync::Mutex<std::collections::HashMap<String, ModuleConfig>>>,
    default_root: Option<RootExport>,
    delegation: Arc<crate::delegation_gate::DelegationConfig>,
    metrics: Arc<TransferMetrics>,
    tx: mpsc::Sender<Result<DelegatedPullProgress, Status>>,
    transfer_id: String,
    byte_progress: blit_core::remote::transfer::ByteProgressSink,
    job_progress: ActiveJobProgress,
    // ph-1c: the daemon's own history store for this end's record
    // (`None` = recording structurally off).
    perf_store: Option<blit_core::perf_history::HistoryStore>,
    // jl-1b: the job's log, owned by the dispatcher.
    job_log: crate::job_logs::JobLog,
) -> Result<(), String> {
    let resolver = StdResolver;
    let lifecycle_trace = TransferLifecycleTrace::from_env();
    lifecycle_trace.attach_initiator_role(SessionPhaseRole::Destination);
    let result = run_delegated_pull(
        req,
        modules,
        default_root,
        delegation,
        metrics,
        transfer_id,
        &tx,
        &resolver,
        &byte_progress,
        &job_progress,
        &lifecycle_trace,
        perf_store,
        &job_log,
    )
    .await;

    let (outcome, terminal_outcome) = match result {
        Ok(()) => (Ok(()), TransferLifecycleOutcome::Success),
        Err(mut error) => {
            // cancelled-record-zero-counts: and what this end, the
            // destination, had done so far, for the initiator's record.
            error.so_far = Some(job_progress.snapshot().account_so_far());
            let terminal_outcome = delegated_terminal_outcome(&error);
            let reason = error.upstream_message.clone();
            // The log keeps the job's own reason over the dispatcher's.
            job_log.note_error(reason.clone());
            // Surface the phased error to the CLI. We use a one-shot
            // send-and-ignore here: if the CLI has already disconnected we
            // can't (and don't need to) report.
            let _ = tx
                .send(Ok(DelegatedPullProgress {
                    payload: Some(ProgressPayload::Error(error)),
                }))
                .await;
            (Err(reason), terminal_outcome)
        }
    };
    finish_delegated_lifecycle(&lifecycle_trace, terminal_outcome).await;
    outcome
}

/// Inner driver. Splitting the error-emit path out of the public
/// entry point lets us write `?` on every step and have the dispatcher
/// route a single error onto the response channel.
async fn run_delegated_pull<R: HostResolver + ?Sized>(
    req: DelegatedPullRequest,
    modules: Arc<tokio::sync::Mutex<std::collections::HashMap<String, ModuleConfig>>>,
    default_root: Option<RootExport>,
    delegation: Arc<crate::delegation_gate::DelegationConfig>,
    metrics: Arc<TransferMetrics>,
    transfer_id: String,
    tx: &mpsc::Sender<Result<DelegatedPullProgress, Status>>,
    resolver: &R,
    byte_progress: &blit_core::remote::transfer::ByteProgressSink,
    job_progress: &ActiveJobProgress,
    lifecycle_trace: &TransferLifecycleTrace,
    perf_store: Option<blit_core::perf_history::HistoryStore>,
    job_log: &crate::job_logs::JobLog,
) -> Result<(), DelegatedPullError> {
    use blit_core::generated::delegated_pull_error::Phase;

    // Step 1: parse RemoteSourceLocator.
    let src = req
        .src
        .as_ref()
        .ok_or_else(|| phased_error(Phase::DelegationRejected as i32, "missing source locator"))?;
    if src.host.trim().is_empty() {
        return Err(phased_error(
            Phase::DelegationRejected as i32,
            "source locator host is empty",
        ));
    }
    let port_u16: u16 = src
        .port
        .try_into()
        .map_err(|_| phased_error(Phase::DelegationRejected as i32, "source port out of range"))?;
    let locator = LocatorView {
        host: &src.host,
        port: port_u16,
    };

    // Step 2: spec validation. Routes through the same
    // NormalizedTransferOperation::from_spec boundary push/pull_sync
    // use — validates spec_version, FilterSpec globs, and
    // contradictory flag combinations BEFORE we do any DNS, outbound
    // connect, or manifest enumeration (R30-F3).
    // JOB_LOGS jl-2: forwarded in this end's open, so the source daemon
    // logs the run under the same ID.
    let run = blit_core::job_log::RunTag::from_wire(&req.run_id, req.attempt).unwrap_or_default();
    let spec = req
        .spec
        .ok_or_else(|| phased_error(Phase::DelegationRejected as i32, "missing transfer spec"))?;
    let spec =
        validate_spec(spec).map_err(|msg| phased_error(Phase::DelegationRejected as i32, msg))?;

    // Step 2b (af-4): the destination path's syntax, held to the rules
    // every other wire path is held to (no `..`, no absolute or
    // Windows-absolute form, no NUL; `""`/`.` mean the module root) —
    // before DNS, the gate, or any connection. The canonical containment
    // check at Step 6 stays; this is the lexical half it assumed upstream.
    let dst_rel =
        super::util::resolve_relative_path(&req.dst_destination_path).map_err(|status| {
            phased_error(
                Phase::DelegationRejected as i32,
                status.message().to_string(),
            )
        })?;

    // Step 3: daemon-wide gate (master switch + allowlist matching +
    // DNS-rebinding mitigation by binding to the resolved IP).
    // cr-r49-5: a lookup of the source's name that failed carries its kind
    // (one that timed out is tried again); every other denial is meant.
    let resolved = validate_source(&delegation, &locator, resolver)
        .await
        .map_err(|denial: GateDenial| DelegatedPullError {
            transport_failure: denial
                .io_kind()
                .map_or(TransportFailureKind::Unspecified, transport_failure_kind)
                as i32,
            ..phased_error(Phase::DelegationRejected as i32, denial.reason())
        })?;

    // Step 4: module metadata lookup. resolve_module honors empty-name
    // → default-root and rejects unknown modules.
    let module = resolve_module(&modules, default_root.as_ref(), &req.dst_module)
        .await
        .map_err(|status| {
            phased_error(
                Phase::DelegationRejected as i32,
                status.message().to_string(),
            )
        })?;

    // Step 5: per-module narrowing override.
    if !module.delegation_allowed {
        return Err(phased_error(
            Phase::DelegationRejected as i32,
            format!(
                "module '{}' opts out of being a delegation destination",
                module.name
            ),
        ));
    }

    if module.read_only {
        return Err(phased_error(
            Phase::DelegationRejected as i32,
            format!("module '{}' is read-only", module.name),
        ));
    }

    // Step 6: F2 canonical-path containment on dst_destination_path
    // (validated lexically at Step 2b).
    let dest_root = resolve_contained_path(&module, &dst_rel)
        .map_err(|status| phased_error(Phase::Apply as i32, status.message().to_string()))?;
    // Step 6b (TREE_FIDELITY D12, slice 2): and HELD where Step 6 judged
    // it — its deepest part that stands reached from the top a name at a
    // time, never through a link, inside the module — exactly as a served
    // push's destination is (`hold_the_destination`): the session writes
    // beneath that hold, and what is not there yet is made by descriptor
    // beneath it. Handed on by its path, the destination was held only
    // when the session made it, after the connection to the source: a
    // link out of the module put at the path in between had everything
    // written where it led. Off Unix: nothing held, written by its path as
    // before.
    let destination =
        match super::transfer::hold_the_destination(&dest_root, &module.canonical_root)
            .map_err(|fault| phased_error(Phase::Apply as i32, fault.message))?
        {
            Some(held) => DestinationTarget::Held(dest_root.clone(), held),
            None => DestinationTarget::Fixed(dest_root.clone()),
        };
    after_the_destination_is_held(&dest_root);

    // Step 7: metrics RAII. inc_pull because — from this daemon's
    // perspective — the body of work is a pull from src.
    metrics.inc_pull();
    let _guard = Arc::clone(&metrics).enter_transfer();

    // Step 8 (RETIRED at otp-9b): the R25-F2 capabilities override and
    // the ue-r2-1b receiver-capacity override are satisfied by
    // construction on the session path — `run_destination` advertises
    // THIS end's own `local_receiver_capacity()` in its `SessionOpen`
    // (contract §Invariants 5: the byte receiver advertises, wherever
    // it initiates), and a matched contract version makes capability
    // bits moot (D-2026-08-18-2, formerly the same-build rule of
    // D-2026-07-05-2). Nothing capability-shaped from the CLI's spec
    // is consulted.

    // Step 9: outbound connect — to the validated address itself, no
    // further DNS resolution between check and connect. The session
    // client's connect policy bounds it (30s, the audit-1 posture — a
    // black-holed source cannot pin this handler for the OS SYN timeout).
    // cr-r49-6: the `SocketAddr` the gate approved is what is dialled, an
    // IPv6 address's zone with it. A host's text was made from its IP and
    // read again for the dial, the zone left out: a link-local source
    // could not be reached.
    // delegated-ipv6-source-uri: the endpoint's host as every endpoint
    // stores it, bare — here the address exactly, its zone's number
    // included (`host_of`); it names the source to the session, and is no
    // longer where the connection is dialled.
    let endpoint = RemoteEndpoint {
        host: blit_core::remote::endpoint::host_of(resolved),
        port: resolved.port(),
        // The spec is authoritative for module + source path (R25-F1);
        // the session client derives `SessionOpen.module/path` from
        // the endpoint's `RemotePath`.
        path: RemotePath::Module {
            module: spec.module.clone(),
            rel_path: source_rel_path(&spec.source_path),
        },
    };
    let client = connect_transfer_client_at(resolved, lifecycle_trace)
        .await
        .map_err(|err| {
            phased_error_from(
                Phase::ConnectSource as i32,
                // The address dialled, its zone with it.
                format!("connecting to source {resolved}: {err:#}"),
                &err,
            )
        })?;

    // Send the "started" progress event so CLI knows the dst→src
    // handshake is underway. The diagnostic source_data_plane_endpoint
    // surfaces the validated source IP/port. (CLI tests rely on the
    // CLI-side byte counter for the load-bearing isolation assertion;
    // this field is informational only.)
    let _ = tx
        .send(Ok(DelegatedPullProgress {
            payload: Some(ProgressPayload::Started(DelegatedPullStarted {
                source_data_plane_endpoint: format!("tcp:{resolved}"),
                stream_count: 0,
                transfer_id: transfer_id.clone(),
            })),
        }))
        .await;

    // Step 10 (otp-9b): this daemon initiates the unified `Transfer`
    // session as DESTINATION against src — the same choreography as
    // every other transfer (plan §Design, Delegated transfer). The
    // source streams its manifest and THIS end diffs incrementally
    // against its module tree (the old pre-enumerated local manifest
    // dies with the bespoke driver); payload bytes ride the session's
    // TCP data plane, or the in-stream carrier when the spec asks
    // (`force_grpc`); mirror deletions run HERE via the one delete
    // rule (otp-6b). R30-F1/R32-F1 are satisfied by construction:
    // there is no source-attested delete list anymore — this end
    // deletes only what its own scan-complete-guarded diff says, and
    // only when the validated mirror mode authorizes deletions.
    //
    // Cancellation: unchanged — core.rs races this future against
    // tx.closed() and the row's CancelJob token; dropping it tears the
    // transport down and the src daemon's served session cleans up.
    let mirror_active = delete_list_authorized(spec.mirror_mode);
    let options = PullSessionOptions {
        run,
        compare_mode: ComparisonMode::try_from(spec.compare_mode)
            .unwrap_or(ComparisonMode::SizeMtime),
        ignore_existing: spec.ignore_existing,
        require_complete_scan: spec.require_complete_scan,
        source_removed_after: spec.source_removed_after,
        drop_windows_metadata: spec.drop_windows_metadata,
        in_stream_bytes: spec.force_grpc,
        resume: spec.resume.as_ref().is_some_and(|r| r.enabled),
        resume_block_size: spec.resume.as_ref().map_or(0, |r| r.block_size),
        filter: spec.filter.clone(),
        mirror_enabled: mirror_active,
        mirror_kind: if mirror_active {
            MirrorMode::try_from(spec.mirror_mode).unwrap_or(MirrorMode::Off)
        } else {
            MirrorMode::Off
        },
        byte_progress: Some(byte_progress.clone()),
        progress: None,
        trace_data_plane: false,
        lifecycle_trace: lifecycle_trace.clone(),
        // ph-1c: this end is the DESTINATION of the delegated
        // remote→remote session and a daemon-initiated participant —
        // the row the flat `daemon_served` bucket would have collapsed
        // (plan §Design, Schema v3). Key shape mirrors the pull
        // client's `src_host:dest_root`.
        perf: perf_store.map(|store| blit_core::perf_history::RecordSink {
            store,
            route: blit_core::perf_history::RouteTag {
                topology: blit_core::perf_history::Topology::RemoteToRemote,
                local_role: blit_core::perf_history::LocalRole::Destination,
                initiator: blit_core::perf_history::Initiator::Daemon,
                // `components()` renders `root/.` (the empty-wire-path
                // form) and `root` as one key — same target, one seed
                // bucket.
                peer_key: Some(format!(
                    "{}:{}",
                    endpoint.host,
                    dest_root.components().collect::<PathBuf>().display()
                )),
            },
        }),
        stall_limit: None,
    };
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
    let mut options = options;
    // Review cr-jl1b-2: the log's facts ride their own bounded lane.
    let progress = blit_core::remote::transfer::RemoteTransferProgress::new(progress_tx);
    options.progress = Some(match job_log.audit_lane() {
        Some(audit) => progress.with_audit(audit),
        None => progress,
    });
    let progress_for_events = job_progress.clone();
    let relay_job_progress = async move {
        while let Some(event) = progress_rx.recv().await {
            progress_for_events.report_destination_event(&event);
        }
    };
    let progress_for_finish = job_progress.clone();
    let log_for_finish = job_log.clone();
    job_log.note(format!("local root: {}", dest_root.display()));
    let transfer = async move {
        let (outcome, ()) = tokio::join!(
            run_pull_session_with_client(client, &endpoint, destination, options),
            relay_job_progress,
        );
        if let Ok(outcome) = &outcome {
            progress_for_finish.finish(
                outcome.summary.files_transferred,
                outcome.summary.bytes_transferred,
                outcome.summary.in_stream_carrier_used,
            );
            progress_for_finish.note_files_failed(outcome.summary.files_failed);
            progress_for_finish.note_directories_made(outcome.summary.directories_made);
            progress_for_finish.note_links_made(outcome.summary.links_made);
            progress_for_finish.note_failed_by_kind(blit_core::entry_kind::failed_by_kind(
                outcome.summary.files_failed,
                outcome.summary.failed_paths.len(),
                &outcome.summary.failed_paths_kind,
                outcome.summary.failed_paths_truncated,
            ));
            progress_for_finish.note_not_carried(&outcome.summary.not_carried);
            log_for_finish.note_summary(&outcome.summary);
            if let Some(streams) = outcome.data_plane_streams {
                log_for_finish.note(format!("data-plane streams: {streams}"));
            }
            if outcome.files_repaired > 0 {
                log_for_finish.note(format!(
                    "metadata repaired, content already in place: {} file(s)",
                    outcome.files_repaired
                ));
            }
        }
        outcome
    };
    let outcome = relay_delegated_byte_progress(
        transfer,
        tx,
        job_progress,
        Duration::from_millis(super::core::DEFAULT_PROGRESS_TICK_MS),
    )
    .await
    .map_err(|err| {
        phased_error_from(
            session_error_phase(&err) as i32,
            format!("delegated transfer: {err:#}"),
            &err,
        )
    })?;

    // Optional manifest_batch event for symmetry with normal pull
    // progress shape (CLIs may render an aggregate count).
    let _ = tx
        .send(Ok(DelegatedPullProgress {
            payload: Some(ProgressPayload::ManifestBatch(ProtoManifestBatch {
                file_count: outcome.summary.files_transferred,
                total_bytes: outcome.summary.bytes_transferred,
            })),
        }))
        .await;

    // Summary: the session's DESTINATION-computed record IS this end's
    // authoritative account (R34-F1 by construction — the session
    // scored what this filesystem did, deletions included; the old
    // source-attested count problem cannot recur). The re-encode into
    // the RPC's own summary message is `delegated_summary_from_session`
    // (cr-pfc4-1): it lives beside the session-summary contract so a
    // future field cannot land on the session summary and silently go
    // missing on this route — which is exactly how the destination's
    // per-file failure report was lost here. `source_peer_observed` is
    // this end's diagnostic (R23-F4), not load-bearing for byte-path
    // isolation.
    let _ = tx
        .send(Ok(DelegatedPullProgress {
            payload: Some(ProgressPayload::Summary(Box::new(
                delegated_summary_from_session(&outcome.summary, resolved.to_string()),
            ))),
        }))
        .await;
    Ok(())
}

/// Test seam (TREE_FIDELITY slice 2): hooks run once a delegated pull's
/// destination is judged and held, before the connection to the source —
/// each keyed by a path the destination's starts with, for a guard to give
/// that path to something else. Production never sets it.
#[cfg(test)]
pub(crate) type AfterTheDestinationIsHeld = Arc<dyn Fn(&std::path::Path) + Send + Sync>;

#[cfg(test)]
pub(crate) static AFTER_THE_DESTINATION_IS_HELD: std::sync::Mutex<
    Vec<(PathBuf, AfterTheDestinationIsHeld)>,
> = std::sync::Mutex::new(Vec::new());

fn after_the_destination_is_held(_dest_root: &std::path::Path) {
    #[cfg(test)]
    {
        let hooks: Vec<AfterTheDestinationIsHeld> = AFTER_THE_DESTINATION_IS_HELD
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _dest_root.starts_with(under))
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dest_root);
        }
    }
}

/// A delegated request's `source_path` as the path the session to the
/// source is opened with. The request's own word for the module's root,
/// `.`, says nothing of it; `./` says it was typed as a directory
/// (cr-uv3-5); any other path is as its sender wrote it.
fn source_rel_path(source_path: &str) -> PathBuf {
    match source_path {
        "." => PathBuf::new(),
        path => PathBuf::from(path),
    }
}

#[cfg(test)]
mod source_rel_path_tests {
    use super::*;
    use blit_core::path_posix::source_path_to_posix;

    /// cr-uv3-5: what the request says of its source reaches the source's
    /// daemon unchanged — the root with nothing said, the root said to be
    /// a directory, a path with and without the mark.
    #[test]
    fn a_delegated_source_is_opened_as_its_request_wrote_it() {
        for (requested, opened) in [
            (".", ""),
            ("./", "./"),
            ("a/b", "a/b"),
            ("a/b/", "a/b/"),
            ("single.txt/", "single.txt/"),
        ] {
            assert_eq!(
                source_path_to_posix(&source_rel_path(requested)),
                opened,
                "{requested:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests pinning the contracts called out in
    //! `docs/plan/REMOTE_REMOTE_DELEGATION_PLAN.md` Phase 1.6:
    //!
    //!   * R25-F2 — `client_capabilities` is unconditionally
    //!     overridden by the destination, regardless of what the CLI
    //!     supplied.
    //!   * R21-F6 — `spec_version` rejection is explicit, not
    //!     dependent on protobuf unknown-field detection.
    //!
    //! Allowlist matching, DNS-rebinding mitigation, IDNA, and the
    //! loopback IP-form rule are tested in
    //! `crates/blit-daemon/src/delegation_gate.rs`. Spec-extraction
    //! coverage lives with the builder in
    //! `remote/transfer/operation_spec.rs` (relocated at otp-10c-2).
    //! End-to-end byte-path isolation: the remote_remote.rs pins.

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[tokio::test]
    async fn delegated_terminal_records_and_flushes_each_outcome_class() {
        for outcome in [
            TransferLifecycleOutcome::Success,
            TransferLifecycleOutcome::Refused,
            TransferLifecycleOutcome::Error,
        ] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&events);
            let flushes = Arc::new(AtomicUsize::new(0));
            let captured_flushes = Arc::clone(&flushes);
            let trace = TransferLifecycleTrace::capture_with_flush(
                "delegated-terminal-test",
                move |event| captured.lock().unwrap().push(event),
                move || {
                    captured_flushes.fetch_add(1, Ordering::Relaxed);
                },
            );

            finish_delegated_lifecycle(&trace, outcome).await;

            let events = events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event, "delegated_terminal");
            assert_eq!(events[0].outcome, Some(outcome));
            assert_eq!(flushes.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn delegated_bytes_progress_emits_while_transfer_is_running_and_at_completion() {
        let jobs = crate::active_jobs::ActiveJobs::new();
        let guard = jobs.register(
            crate::active_jobs::ActiveJobKind::DelegatedPull,
            "peer".into(),
            "module".into(),
            String::new(),
        );
        let byte_progress = guard.bytes_counter();
        let job_progress = guard.progress();
        let relay_progress = job_progress.clone();
        let (tx, mut rx) = mpsc::channel(4);
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let relay = tokio::spawn(async move {
            relay_delegated_byte_progress(
                async { finish_rx.await.expect("finish signal") },
                &tx,
                &relay_progress,
                Duration::from_millis(100),
            )
            .await
        });

        tokio::task::yield_now().await;
        job_progress.report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 1536,
            },
        );
        byte_progress.report(1024);
        job_progress.report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::FileComplete {
                path: "a".into(),
                raw: None,
            },
        );
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        let live = rx.try_recv().expect("live progress tick");
        let ProgressPayload::BytesProgress(live) = live.expect("progress item").payload.unwrap()
        else {
            panic!("expected bytes progress");
        };
        assert_eq!(live.bytes_completed, 1024);
        assert_eq!(live.bytes_total, 1536);
        assert_eq!(live.files_completed, 1);
        assert_eq!(live.files_total, 2);

        byte_progress.report(512);
        job_progress.report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::FileComplete {
                path: "b".into(),
                raw: None,
            },
        );
        finish_tx.send("done").expect("finish relay");
        assert_eq!(relay.await.expect("relay task"), "done");
        let final_update = rx.try_recv().expect("final progress update");
        let ProgressPayload::BytesProgress(final_update) =
            final_update.expect("progress item").payload.unwrap()
        else {
            panic!("expected bytes progress");
        };
        assert_eq!(final_update.bytes_completed, 1536);
        assert_eq!(final_update.files_completed, 2);
    }

    fn wire_spec() -> TransferOperationSpec {
        TransferOperationSpec {
            spec_version: blit_core::remote::transfer::operation_spec::SUPPORTED_SPEC_VERSION,
            module: "m".into(),
            source_path: ".".into(),
            filter: None,
            compare_mode: 0,
            mirror_mode: 0,
            resume: None,
            force_grpc: false,
            ignore_existing: false,
            require_complete_scan: false,
            source_removed_after: false,
            drop_windows_metadata: false,
        }
    }

    // ── R21-F6 / R25 spec_version: explicit allowlist ────────────────

    #[test]
    fn validate_spec_accepts_known_version_and_clean_fields() {
        let spec = wire_spec();
        let out = validate_spec(spec.clone()).expect("clean spec validates");
        // Wire spec must travel verbatim through validation.
        assert_eq!(out, spec);
    }

    #[test]
    fn validate_spec_rejects_unknown_spec_version_explicitly() {
        // Important: the rejection comes from the explicit
        // NormalizedTransferOperation::from_spec check, not from
        // protobuf unknown-field detection. Per R21-F6 we do not
        // rely on prost dropping unknown fields.
        let mut spec = wire_spec();
        spec.spec_version = 99;
        let err = validate_spec(spec).unwrap_err();
        assert!(
            err.contains("spec_version") && err.contains("99"),
            "expected version-rejection message mentioning 99, got: {err}"
        );
    }

    #[test]
    fn validate_spec_rejects_zero_spec_version() {
        // spec_version 0 is what proto3 sees when the sender omits
        // the field. We require explicit version setting.
        let mut spec = wire_spec();
        spec.spec_version = 0;
        let err = validate_spec(spec).unwrap_err();
        assert!(err.contains("spec_version"));
    }

    // (validate_spec_rejects_metadata_only died with the wire field at
    // otp-10c-2 — the rejected shape is unrepresentable.)

    #[test]
    fn validate_spec_rejects_contradictory_force_plus_ignore_existing() {
        // Per from_spec at operation_spec.rs:104: ignore_existing=true
        // with Force compare_mode is contradictory and rejected. The
        // delegated handler must catch this at the boundary, before
        // any DNS/connect/manifest work — exactly like push and
        // pull_sync. (R30-F3.)
        let mut spec = wire_spec();
        spec.compare_mode = blit_core::generated::ComparisonMode::Force as i32;
        spec.ignore_existing = true;
        let err = validate_spec(spec).unwrap_err();
        assert!(
            err.contains("ignore_existing") || err.contains("Force"),
            "expected contradictory-flag rejection, got: {err}"
        );
    }

    // ── R34-F1: build_summary reports only the local delete co
    // ── R32-F1: delete-list gating on validated MirrorMode ───────────

    #[test]
    fn delete_list_authorized_only_for_active_mirror_modes() {
        // The CLI gates delete_listed_paths on mirror_mode at
        // remote.rs:304. The delegated daemon handler must match —
        // otherwise a buggy or hostile source daemon attaching a
        // non-empty paths_to_delete to a plain copy would cause the
        // destination to delete in-scope files.
        assert!(!delete_list_authorized(
            blit_core::generated::MirrorMode::Unspecified as i32
        ));
        assert!(!delete_list_authorized(
            blit_core::generated::MirrorMode::Off as i32
        ));
        assert!(delete_list_authorized(
            blit_core::generated::MirrorMode::FilteredSubset as i32
        ));
        assert!(delete_list_authorized(
            blit_core::generated::MirrorMode::All as i32
        ));
    }

    #[test]
    fn delete_list_authorized_rejects_unknown_mirror_mode_value() {
        // Any other proto3 value — e.g. a future MirrorMode variant
        // we don't yet recognize — must not authorize deletes. The
        // matching is allowlist-style on the named variants we know
        // are deletion-active. (NormalizedTransferOperation::from_spec
        // rejects unknown variants outright at the validate boundary;
        // this defense-in-depth check guards against a future
        // refactor accidentally widening the set.)
        assert!(!delete_list_authorized(99));
        assert!(!delete_list_authorized(-1));
    }

    #[test]
    fn validate_spec_rejects_malformed_filter_glob() {
        // A FilterSpec with a malformed include glob must be rejected
        // by from_spec's filter normalization. This is the kind of
        // surface the handler must NOT pass through to the source
        // daemon — silently sending a malformed filter would let the
        // source's own from_spec reject it later, but only after the
        // delegation gate / outbound connect has already burned
        // resources. (R30-F3.)
        let mut spec = wire_spec();
        spec.filter = Some(blit_core::generated::FilterSpec {
            include: vec!["[invalid-glob".into()],
            exclude: vec![],
            min_size: None,
            max_size: None,
            min_age_secs: None,
            max_age_secs: None,
            files_from: vec![],
            files_from_raw: Vec::new(),
            files_from_unnamed: Vec::new(),
            files_from_root: false,
            files_from_exact: false,
            files_from_left: false,
            ignore_case: false,
            files_from_set: false,
            files_from_unread: Vec::new(),
            files_from_unread_raw: Vec::new(),
            retry_places: Vec::new(),
            files_from_directories: Vec::new(),
            files_from_directories_raw: Vec::new(),
        });
        // We deliberately do not depend on a specific message here —
        // the contract is "from_spec rejects malformed globs", and
        // its message wording can vary across glob crate versions.
        assert!(validate_spec(spec).is_err());
    }

    /// review otp-9b F3: phase classification is structural. EVERY
    /// Transfer-open failure — whatever its inner code — is NEGOTIATE
    /// (the old typed boundary's contract for pre-response failures);
    /// mid-session faults phase by code; a plain transport error is
    /// TRANSFER.
    #[test]
    fn session_error_phase_classifies_structurally() {
        use blit_core::generated::delegated_pull_error::Phase;

        // Open-time failure with a non-special inner code (e.g. the
        // peer returned Unavailable at open) → still NEGOTIATE.
        let open_err = eyre::Report::new(TransferOpenRefusal(SessionFault::refusal(
            session_error::Code::Internal,
            "opening Transfer RPC: unavailable",
        )));
        assert_eq!(session_error_phase(&open_err), Phase::Negotiate);

        // Mid-session handshake refusal → NEGOTIATE by code.
        let refusal = eyre::Report::new(SessionFault::refusal(
            session_error::Code::ReadOnly,
            "module is read-only",
        ));
        assert_eq!(session_error_phase(&refusal), Phase::Negotiate);

        // otp-10b-1: an operator-policy refusal at OPEN → NEGOTIATE.
        let checksum = eyre::Report::new(SessionFault::refusal(
            session_error::Code::ChecksumDisabled,
            "checksum comparison is disabled on this daemon",
        ));
        assert_eq!(session_error_phase(&checksum), Phase::Negotiate);

        // Mid-session abort (cancel) → TRANSFER.
        let cancel = eyre::Report::new(SessionFault::refusal(
            session_error::Code::Cancelled,
            "cancelled",
        ));
        assert_eq!(session_error_phase(&cancel), Phase::Transfer);

        // A bare transport error with no session identity → TRANSFER.
        let plain = eyre::eyre!("connection reset by peer");
        assert_eq!(session_error_phase(&plain), Phase::Transfer);
    }

    /// cr-r49-5: the phased error of a failure carries the kind of the
    /// transport failure beneath it as a field — a connection's I/O error,
    /// a session's fault, the refusal of an opening — and a refusal the
    /// source meant carries none, whatever its words say.
    #[test]
    fn a_phased_error_carries_the_kind_of_the_transport_failure_beneath_it() {
        use blit_core::generated::delegated_pull_error::Phase;
        let wire = |err: &eyre::Report| {
            TransportFailureKind::try_from(
                phased_error_from(Phase::Transfer as i32, "x", err).transport_failure,
            )
            .unwrap()
        };
        let refused = eyre::Report::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused",
        ))
        .wrap_err("connecting to http://127.0.0.1:1");
        assert_eq!(wire(&refused), TransportFailureKind::ConnectionRefused);

        let mut gone = SessionFault::refusal(session_error::Code::Internal, "peer gone");
        gone.io_kind = Some(std::io::ErrorKind::UnexpectedEof);
        assert_eq!(
            wire(&eyre::Report::new(gone)),
            TransportFailureKind::UnexpectedEof
        );

        let mut reset_at_open =
            SessionFault::refusal(session_error::Code::Internal, "opening Transfer RPC");
        reset_at_open.io_kind = Some(std::io::ErrorKind::ConnectionReset);
        assert_eq!(
            wire(&eyre::Report::new(TransferOpenRefusal(reset_at_open))),
            TransportFailureKind::ConnectionReset
        );

        for (code, said) in [
            (session_error::Code::BuildMismatch, "connection reset"),
            (session_error::Code::ModuleUnknown, "connection refused"),
            (session_error::Code::ReadOnly, "timed out"),
            (session_error::Code::DelegationRefused, "unreachable"),
        ] {
            let meant = eyre::Report::new(TransferOpenRefusal(SessionFault::refusal(code, said)));
            assert_eq!(wire(&meant), TransportFailureKind::Unspecified, "{code:?}");
        }
        assert_eq!(
            phased_error(Phase::DelegationRejected as i32, "connection refused").transport_failure,
            TransportFailureKind::Unspecified as i32
        );
    }

    /// cr-r49-5: a source whose name this daemon could not look up in
    /// time is refused with the lookup's kind as a field — a timeout, which
    /// the initiator's `--retry` runs the transfer again for; one with no
    /// address carries none.
    #[tokio::test]
    async fn a_source_name_that_did_not_resolve_says_why_as_a_field() {
        use blit_core::generated::{DelegatedPullRequest, RemoteSourceLocator};

        struct Lookup(Option<std::io::ErrorKind>);
        #[async_trait::async_trait]
        impl HostResolver for Lookup {
            async fn resolve(
                &self,
                _host: &str,
                _port: u16,
            ) -> std::io::Result<Vec<std::net::SocketAddr>> {
                match self.0 {
                    Some(kind) => Err(std::io::Error::new(kind, "lookup failed")),
                    None => Ok(Vec::new()),
                }
            }
        }

        for (lookup, carried) in [
            (
                Some(std::io::ErrorKind::TimedOut),
                TransportFailureKind::TimedOut,
            ),
            (None, TransportFailureKind::Unspecified),
        ] {
            let req = DelegatedPullRequest {
                dst_module: String::new(),
                dst_destination_path: String::new(),
                src: Some(RemoteSourceLocator {
                    host: "source.lan".to_string(),
                    port: 9031,
                }),
                spec: Some(wire_spec()),
                trace_data_plane: false,
                detach: false,
                run_id: String::new(),
                attempt: 0,
            };
            let delegation = Arc::new(crate::delegation_gate::DelegationConfig {
                allow_delegated_pull: true,
                allowed_source_hosts: Vec::new(),
            });
            let (tx, _rx) = mpsc::channel(8);
            let jobs = crate::active_jobs::ActiveJobs::new();
            let guard = jobs.register(
                crate::active_jobs::ActiveJobKind::DelegatedPull,
                "peer".into(),
                "module".into(),
                String::new(),
            );
            let error = run_delegated_pull(
                req,
                Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
                None,
                delegation,
                TransferMetrics::disabled(),
                "t-test".to_string(),
                &tx,
                &Lookup(lookup),
                &guard.bytes_counter(),
                &guard.progress(),
                &TransferLifecycleTrace::disabled(),
                None,
                &crate::job_logs::JobLog::new(None, "t-test"),
            )
            .await
            .expect_err("the source cannot be looked up");
            assert_eq!(
                error.phase,
                blit_core::generated::delegated_pull_error::Phase::DelegationRejected as i32
            );
            assert_eq!(error.transport_failure, carried as i32, "{lookup:?}");
        }
    }

    /// R-followup: `handle_delegated_pull` must return an error when
    /// the inner pipeline fails so the caller (`service/core.rs`)
    /// can `inc_error` and log `ok=false`. Pre-fix the function
    /// returned `()` and a real failure showed `ok=true` on the
    /// `--metrics` line. RELEASE_1_0 G3: the error is the failure's
    /// own reason, which the caller records on the job's row. Drive
    /// the failure with the cheapest path: a request with a blank
    /// source locator host, which trips the `DelegationRejected`
    /// phase before any DNS/connect/IO.
    #[tokio::test]
    async fn handle_delegated_pull_returns_its_reason_on_handler_failure() {
        use blit_core::generated::{
            DelegatedPullRequest, RemoteSourceLocator, TransferOperationSpec,
        };

        let req = DelegatedPullRequest {
            dst_module: String::new(),
            dst_destination_path: String::new(),
            src: Some(RemoteSourceLocator {
                host: String::new(), // blank → DelegationRejected at step 1
                port: 0,
            }),
            spec: Some(TransferOperationSpec {
                spec_version: 1,
                ..Default::default()
            }),
            trace_data_plane: false,
            detach: false,
            run_id: String::new(),
            attempt: 0,
        };
        let modules = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::<
            String,
            ModuleConfig,
        >::new()));
        let delegation = Arc::new(crate::delegation_gate::DelegationConfig::default());
        let metrics = TransferMetrics::disabled();
        let (tx, _rx) = mpsc::channel(8);
        let jobs = crate::active_jobs::ActiveJobs::new();
        let guard = jobs.register(
            crate::active_jobs::ActiveJobKind::DelegatedPull,
            "peer".into(),
            "module".into(),
            String::new(),
        );

        let outcome = handle_delegated_pull(
            req,
            modules,
            None,
            delegation,
            metrics,
            tx,
            "t-test".to_string(),
            guard.bytes_counter(),
            guard.progress(),
            None,
            crate::job_logs::JobLog::new(None, "t-test"),
        )
        .await;
        assert_eq!(
            outcome,
            Err("source locator host is empty".to_string()),
            "handler with blank source locator must return its reason so caller can inc_error \
             and record why"
        );
    }

    /// af-4 (AC-4): an unsafe `dst_destination_path` — `..`, an absolute
    /// or Windows-absolute form, a NUL byte — is refused with its own
    /// reason at the DelegationRejected phase, before the daemon-wide
    /// gate runs (the default gate would otherwise refuse this request
    /// for a different reason) and before any DNS or connection.
    #[tokio::test]
    async fn handle_delegated_pull_refuses_unsafe_destination_paths_before_the_gate() {
        use blit_core::generated::{DelegatedPullRequest, RemoteSourceLocator};

        for unsafe_path in [
            "../outside",
            "sub/../../outside",
            "/abs/outside",
            "C:\\outside",
            "sub/nul\0byte",
        ] {
            let req = DelegatedPullRequest {
                dst_module: String::new(),
                dst_destination_path: unsafe_path.to_string(),
                src: Some(RemoteSourceLocator {
                    host: "127.0.0.1".to_string(),
                    port: 1,
                }),
                spec: Some(wire_spec()),
                trace_data_plane: false,
                detach: false,
                run_id: String::new(),
                attempt: 0,
            };
            let modules = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::<
                String,
                ModuleConfig,
            >::new()));
            let delegation = Arc::new(crate::delegation_gate::DelegationConfig::default());
            let (tx, _rx) = mpsc::channel(8);
            let jobs = crate::active_jobs::ActiveJobs::new();
            let guard = jobs.register(
                crate::active_jobs::ActiveJobKind::DelegatedPull,
                "peer".into(),
                "module".into(),
                String::new(),
            );
            let outcome = handle_delegated_pull(
                req,
                modules,
                None,
                delegation,
                TransferMetrics::disabled(),
                tx,
                "t-test".to_string(),
                guard.bytes_counter(),
                guard.progress(),
                None,
                crate::job_logs::JobLog::new(None, "t-test"),
            )
            .await;
            let reason = outcome.expect_err("an unsafe destination path is refused");
            assert!(
                reason.contains("path not allowed"),
                "{unsafe_path:?} must be refused for its path, not by the gate: {reason}"
            );
        }
    }
}
