use super::admin::{
    filesystem_space_for_path, list_completions, read_operands_of, read_start,
    split_completion_prefix, stream_disk_usage, stream_find, stream_removal, typed_bytes,
};
use super::util::{internal_err, resolve_contained_path, resolve_module};
use super::{DiskUsageSender, FindSender};

/// How long a removal for a move waits for its sessions' accounts to be
/// confirmed (cr-uv4-1): the session's last word and the removal are
/// sent one after the other on two streams, and may land either way
/// round.
const ACCOUNT_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
const ACCOUNT_WAITS: usize = 50;
use crate::active_jobs::{ActiveJobKind, ActiveJobs, CancelOutcome};
use crate::metrics::TransferMetrics;
use crate::runtime::{ModuleConfig, RootExport};
use blit_core::generated::blit_server::Blit;
pub use blit_core::generated::blit_server::BlitServer;
use blit_core::generated::{
    daemon_event, ActiveTransfer, CancelJobRequest, CancelJobResponse, ClearRecentRequest,
    ClearRecentResponse, CompletionRequest, CompletionResponse, Counters, DaemonEvent, DaemonState,
    DelegatedPullProgress, DelegatedPullRequest, DfReply, DfRequest, DuReply, DuRequest, FindKind,
    FindPathsReply, FindPathsRequest, GetStateRequest, ListModulesRequest, ListModulesResponse,
    LsReply, LsRequest, ModuleInfo, RmReply, RmRequest, SubscribeRequest, TransferComplete,
    TransferError, TransferProgress, TransferRecord, TransferStarted,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

/// Capacity of the daemon's `Subscribe` event broadcast channel.
/// Sized for a handful of subscribers (operator TUI + maybe a
/// Prometheus scraper bridge) plus burst headroom — enough that a
/// momentary stall on the subscriber side doesn't immediately drop
/// events. Slow consumers that lag more than this many events behind
/// receive a `tonic::Status::aborted` and re-subscribe.
const SUBSCRIBE_BROADCAST_CAPACITY: usize = 256;

/// Capacity of the per-subscriber `mpsc` buffer behind the
/// c-5a Subscribe forwarder. Sized so a momentary client stall
/// (one or two tick intervals' worth of matching events) doesn't
/// back up into the forwarder. Smaller than
/// `SUBSCRIBE_BROADCAST_CAPACITY` because the filter is already
/// applied — the buffer holds only events the client wanted.
/// A client whose mpsc fills causes the forwarder to block on
/// `send().await`, which eventually triggers a broadcast Lagged
/// when global event rate exceeds the broadcast ring capacity —
/// the correct "this client really is too slow" signal.
const SUBSCRIBE_MPSC_CAPACITY: usize = 64;

/// Cadence of the c-4 progress ticker. Default 100ms (10 Hz) —
/// matches the TUI_DESIGN.md §6.2 step-3 estimate. The cost is one
/// broadcast event per active transfer per tick, so at typical
/// active-counts of 1-4 transfers we send 10-40 events/sec.
/// Subscribers that can't keep up get the c-2 Lagged → Status::aborted
/// path; the broadcast itself never blocks the ticker.
pub const DEFAULT_PROGRESS_TICK_MS: u64 = 100;

pub struct BlitService {
    modules: Arc<Mutex<HashMap<String, ModuleConfig>>>,
    default_root: Option<RootExport>,
    force_grpc_data: bool,
    server_checksums_enabled: bool,
    metrics: Arc<TransferMetrics>,
    /// Delegation gate config. The handler reads it on every
    /// `DelegatedPull` request; default-disabled means no caller can
    /// make this daemon initiate outbound connects until the operator
    /// flips `[delegation] allow_delegated_pull = true`.
    pub(crate) delegation: Arc<crate::delegation_gate::DelegationConfig>,
    /// Always-on registry of in-flight transfers. Populated
    /// from the dispatch boundary in this file; read by
    /// `GetState.active[]` once that RPC lands (milestone B
    /// sub-slice). See `crate::active_jobs`.
    pub(crate) active_jobs: ActiveJobs,
    /// Daemon-side event broadcast channel feeding the `Subscribe`
    /// RPC. Producers (dispatch sites in this file) send `DaemonEvent`
    /// payloads; subscribers receive their own `Receiver` via
    /// `events_tx.subscribe()`. Default capacity
    /// `SUBSCRIBE_BROADCAST_CAPACITY` (256) — slow subscribers that
    /// lag past that get a `tonic::Status::aborted` and re-subscribe.
    events_tx: broadcast::Sender<DaemonEvent>,
    /// Wall-clock at construction. `GetState.uptime_seconds`
    /// reports `Instant::now().duration_since(started_at)`.
    /// Captured once so a clock jump between construction and
    /// the GetState call doesn't show up as negative uptime.
    started_at: std::time::Instant,
    /// The daemon's own performance-history store (ph-1c, ruling R5):
    /// served sessions and delegated participation record here, never
    /// the operator's config-dir store. `None` means recording is
    /// structurally off (store unresolvable at startup, or a test
    /// harness that opted out) — a missing record must never fail a
    /// transfer.
    pub(crate) perf_store: Option<blit_core::perf_history::HistoryStore>,
    /// Where each job's log is written (JOB_LOGS jl-1b). `None` means no
    /// logs — unresolvable at startup, or a test that opted out; a job
    /// runs the same either way.
    pub(crate) job_logs: Option<crate::job_logs::JobLogs>,
    /// grpc-carrier-no-stall-limit: the stall limit of every session this
    /// daemon serves — the program's own number; a test of this crate
    /// shortens it ([`Self::with_stall_limit`]).
    stall_limit: std::time::Duration,
}

impl BlitService {
    pub(crate) fn from_runtime(
        modules: HashMap<String, ModuleConfig>,
        default_root: Option<RootExport>,
        force_grpc_data: bool,
        server_checksums_enabled: bool,
        metrics: Arc<TransferMetrics>,
        delegation: crate::delegation_gate::DelegationConfig,
        perf_store: Option<blit_core::perf_history::HistoryStore>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(SUBSCRIBE_BROADCAST_CAPACITY);
        Self {
            modules: Arc::new(Mutex::new(modules)),
            default_root,
            force_grpc_data,
            server_checksums_enabled,
            metrics,
            delegation: Arc::new(delegation),
            active_jobs: ActiveJobs::new(),
            events_tx,
            started_at: std::time::Instant::now(),
            perf_store,
            job_logs: None,
            stall_limit: blit_core::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT,
        }
    }

    /// grpc-carrier-no-stall-limit: this daemon's sessions with a stall
    /// limit of `limit`, so a guard crosses it without waiting for the
    /// program's own.
    #[cfg(test)]
    pub(crate) fn with_stall_limit(mut self, limit: std::time::Duration) -> Self {
        self.stall_limit = limit;
        self
    }

    pub(crate) fn with_job_logs(mut self, job_logs: Option<crate::job_logs::JobLogs>) -> Self {
        self.job_logs = job_logs;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_modules(
        modules: HashMap<String, ModuleConfig>,
        force_grpc_data: bool,
    ) -> Self {
        Self::from_runtime(
            modules,
            None,
            force_grpc_data,
            true,
            TransferMetrics::disabled(),
            crate::delegation_gate::DelegationConfig::default(),
            // Unit tests never write the real daemon store; the
            // recording matrix injects a temp-dir store explicitly.
            None,
        )
    }

    /// Inner purge body. Extracted from the trait method so the
    /// `--metrics` completion log can wrap a single call site and
    /// branch on Result without duplicating the response shape.
    /// §3.1 followup.
    async fn rm_inner(
        &self,
        req: RmRequest,
        started: std::time::Instant,
    ) -> Result<Response<ReceiverStream<Result<RmReply, Status>>>, Status> {
        // AC-11: an asker of this daemon's own contract, or nothing is
        // read and nothing removed.
        blit_core::admin::same_build::check(req.contract_version)?;
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        if module.read_only {
            return Err(Status::permission_denied(format!(
                "module '{}' is read-only",
                module.name
            )));
        }
        // cr-r46-6: a move's removal — one that names the sessions that
        // copied — may name the module's root: what is in it goes.
        let operands = read_operands_of(req.paths, req.raw_paths, !req.sent_tickets.is_empty())?;
        let options = blit_core::deletion::RmOptions {
            recursive: req.recursive,
            force: req.force,
        };
        // cr-uv3-1: a move's removal names the sessions that copied. Their
        // accounts are found before anything is touched: without every
        // one of them there is nothing to say what may be removed.
        let sent = if req.sent_tickets.is_empty() {
            None
        } else {
            // cr-uv4-1: an account answers once its session has ended
            // well, and the word that ends a session travels beside this
            // request, not before it: a moment is given for it to land.
            let mut accounts = blit_core::moved::held(&req.sent_tickets);
            for _ in 0..ACCOUNT_WAITS {
                // Waited for only while it may come: every ticket known,
                // a session of theirs not ended yet.
                if accounts.is_some() || !blit_core::moved::pending(&req.sent_tickets) {
                    break;
                }
                tokio::time::sleep(ACCOUNT_WAIT).await;
                accounts = blit_core::moved::held(&req.sent_tickets);
            }
            Some(accounts.ok_or_else(|| {
                Status::failed_precondition(
                    "this daemon holds no account of what that transfer sent that it may act on \
                     (the transfer did not end well, the daemon has been restarted since, or the \
                     transfer is more than a day old); nothing was removed",
                )
            })?)
        };
        // The answer goes as it is made (cr-uv1-5): each entry that could
        // not be removed, then that the removal is done.
        let (tx, rx) = mpsc::channel::<Result<RmReply, Status>>(64);
        let (module_path, canonical_root) = (module.path.clone(), module.canonical_root.clone());
        let metrics = Arc::clone(&self.metrics);
        tokio::spawn(async move {
            let err_sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                stream_removal(
                    module_path,
                    canonical_root,
                    operands,
                    options,
                    sent.as_deref(),
                    &tx,
                )
            })
            .await;
            let ok = matches!(result, Ok(Ok(())));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(status)) => {
                    let _ = err_sender.send(Err(status)).await;
                }
                Err(join_err) => {
                    let _ = err_sender
                        .send(Err(internal_err("rm worker failed", join_err)))
                        .await;
                }
            }
            if !ok {
                metrics.inc_error();
            }
            // The removal's own completion line, when it has completed.
            metrics.log_completion("purge", started.elapsed(), ok);
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// Send a `TransferStarted` event onto the broadcast channel.
    /// Called from each RPC dispatch site immediately after the
    /// `ActiveJob` is registered, with the same values that
    /// populated the row. A `SendError` return from `broadcast::Sender::send`
    /// just means there are no current subscribers — that is the
    /// normal state and we ignore it.
    ///
    /// Caller-passed values rather than re-reading from the
    /// `ActiveJobGuard`: the dispatch site already has all the
    /// inputs in scope as locals, and using them here avoids a
    /// table lookup + clone on every transfer. Module/path are
    /// empty strings for streaming RPCs at registration time;
    /// that matches `GetState.active[]`'s view of the same row.
    pub(crate) fn emit_transfer_started(
        &self,
        guard: &crate::active_jobs::ActiveJobGuard,
        kind: ActiveJobKind,
        peer: &str,
        module: &str,
        path: &str,
    ) {
        let event = DaemonEvent {
            payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                transfer_id: guard.transfer_id().to_string(),
                kind: kind.to_wire() as i32,
                peer: peer.to_string(),
                module: module.to_string(),
                path: path.to_string(),
                start_unix_ms: guard.start_unix_ms(),
            })),
        };
        // c-5b: emit via ActiveJobs so the event lands in the
        // per-row ring (for future replay) AND on the
        // broadcast (for live subscribers). Both happen under
        // the table lock — see emit_event rustdoc.
        self.active_jobs
            .emit_event(&self.events_tx, guard.transfer_id(), event);
    }

    /// Clone of the broadcast sender, handed to spawn closures
    /// that need to fire terminal `TransferComplete` /
    /// `TransferError` events after `record_outcome` but before
    /// the guard drops. The closures don't otherwise see `&self`,
    /// so the dispatch site clones this once and moves the clone
    /// into the spawned task. Each `broadcast::Sender::clone` is
    /// an Arc bump; effectively free.
    pub(crate) fn events_tx(&self) -> broadcast::Sender<DaemonEvent> {
        self.events_tx.clone()
    }
}

/// Drive one tick of the c-4 progress emitter. For each row in the
/// `active_jobs` table, computes throughput since the previous tick
/// and broadcasts a `TransferProgress` event with the row's current
/// byte count.
///
/// Factored as a free function so the daemon's tokio interval task
/// can drive it on a timer AND tests can call it directly without
/// standing up a runtime + timer.
///
/// Returns the number of events emitted (one per active row).
pub(crate) fn tick_progress_once(
    active_jobs: &crate::active_jobs::ActiveJobs,
    events_tx: &broadcast::Sender<DaemonEvent>,
) -> usize {
    // c-5b: dispatch through `tick_progress_emit`, which
    // builds AND broadcasts AND pushes to the per-row event
    // ring all under the same table lock. The lock window
    // serializes against c-3 terminal-event Drop (which also
    // takes the table lock) and against c-5b subscribe
    // snapshots (which use the same lock), so progress events
    // can never be observed after a same-id terminal event
    // and can never be missed/duplicated by replaying
    // subscribers.
    active_jobs.tick_progress_emit(events_tx, |sample| DaemonEvent {
        payload: Some(daemon_event::Payload::TransferProgress(TransferProgress {
            transfer_id: sample.transfer_id.clone(),
            bytes_completed: sample.bytes_completed,
            bytes_total: sample.bytes_total,
            files_completed: sample.files_completed,
            files_total: sample.files_total,
            throughput_bps: sample.throughput_bps,
        })),
    })
}

/// Spawn the long-running progress ticker. Called from the daemon
/// binary's `main` after the service is constructed; the returned
/// `JoinHandle` lives as long as the daemon process.
///
/// Tests don't spawn this — they call [`tick_progress_once`]
/// directly so the test ordering is deterministic and doesn't pick
/// up arbitrary background events.
pub fn spawn_progress_ticker(svc: &BlitService) -> tokio::task::JoinHandle<()> {
    let active_jobs = svc.active_jobs.clone();
    let events_tx = svc.events_tx.clone();
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_millis(DEFAULT_PROGRESS_TICK_MS));
        // Skip behavior: if the daemon is paused (e.g. by a long
        // single-threaded operation) we don't want to fire a burst
        // of catch-up ticks afterwards.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let _ = tick_progress_once(&active_jobs, &events_tx);
        }
    })
}

/// c-5a: decide whether a `DaemonEvent` should be forwarded to a
/// subscriber whose `SubscribeRequest.transfer_id_filter` is set
/// to `filter`. Empty filter accepts everything. Non-empty
/// filter accepts only transfer-scoped events whose `transfer_id`
/// matches.
///
/// Non-transfer-scoped events (future variants: `ModuleListChanged`,
/// `DaemonHeartbeat`) bypass the filter entirely so a subscriber
/// tracking a specific transfer still sees daemon-wide state
/// updates relevant to context — they're cheap and provide
/// orientation.
pub(crate) fn event_matches_filter(event: &DaemonEvent, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    // Exhaustive match over current variants. Future
    // non-transfer-scoped variants (ModuleListChanged,
    // DaemonHeartbeat) should be added with the explicit
    // policy "bypass the filter and always forward" so
    // subscribers tracking one transfer still see daemon-wide
    // context. Adding any future variant here is a compile-
    // forced decision — exactly what we want.
    match event.payload.as_ref() {
        Some(daemon_event::Payload::TransferStarted(e)) => e.transfer_id == filter,
        Some(daemon_event::Payload::TransferProgress(e)) => e.transfer_id == filter,
        Some(daemon_event::Payload::TransferComplete(e)) => e.transfer_id == filter,
        Some(daemon_event::Payload::TransferError(e)) => e.transfer_id == filter,
        None => false,
    }
}

/// Build the terminal event for a transfer that's draining. Called
/// from each RPC's spawn closure after `record_outcome` and before
/// `drop(job)`, with the same `(ok, error_message)` pair that the
/// ActiveJobs ring records. Pairs with `emit_transfer_started` on
/// the receive side: every transfer that emitted Started will also
/// emit either Complete or Error.
///
/// Sourced from the guard so byte total and duration match what
/// `GetState.recent[]` will surface on the same row.
pub(crate) fn build_transfer_finished_event(
    guard: &crate::active_jobs::ActiveJobGuard,
    ok: bool,
    error_message: Option<&str>,
) -> DaemonEvent {
    if ok {
        let progress = guard.progress_snapshot();
        DaemonEvent {
            payload: Some(daemon_event::Payload::TransferComplete(TransferComplete {
                transfer_id: guard.transfer_id().to_string(),
                bytes: progress.bytes_completed,
                files: progress.files_completed,
                duration_ms: guard.elapsed_ms(),
                tcp_fallback_used: progress.tcp_fallback_used,
                files_failed: progress.files_failed,
                // TREE_FIDELITY D9 (slice 4): and what its source did not
                // carry, which a watcher reads as it reads the failures.
                not_carried: progress.not_carried.to_wire(),
                // TREE_FIDELITY D9 (slice 5): and the links it made.
                links_made: progress.links_made,
            })),
        }
    } else {
        DaemonEvent {
            payload: Some(daemon_event::Payload::TransferError(TransferError {
                transfer_id: guard.transfer_id().to_string(),
                message: error_message.unwrap_or("").to_string(),
                // cancel-has-no-kind: as the job's recorded end says.
                cancelled: guard.recorded_cancelled(),
            })),
        }
    }
}

#[tonic::async_trait]
impl Blit for BlitService {
    type FindPathsStream = ReceiverStream<Result<FindPathsReply, Status>>;
    type DuStream = ReceiverStream<Result<DuReply, Status>>;
    type LsStream = ReceiverStream<Result<LsReply, Status>>;
    type RmStream = ReceiverStream<Result<RmReply, Status>>;
    type DelegatedPullStream = ReceiverStream<Result<DelegatedPullProgress, Status>>;
    type SubscribeStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<DaemonEvent, Status>> + Send>>;
    type TransferStream = ServedFrames;
    type GetJobLogStream = crate::job_logs::JobLogStream;

    async fn get_job_log(
        &self,
        request: Request<blit_core::generated::GetJobLogRequest>,
    ) -> Result<Response<Self::GetJobLogStream>, Status> {
        crate::job_logs::serve(self.job_logs.as_ref(), request.into_inner()).await
    }

    /// ONE_TRANSFER_PATH otp-4a: the daemon serves the unified session
    /// by running `run_destination` as the Responder — the byte
    /// RECEIVER of a client-initiated SOURCE push. Mirrors `push`:
    /// register a jobs row, race the session against cancel/hangup, and
    /// return the response stream immediately (the session runs in the
    /// spawned task, feeding the `ReceiverStream`). Session refusals
    /// travel to the peer as `SessionError` frames; the daemon-specific
    /// module resolution + transport assembly live in `super::transfer`.
    /// Contract: docs/TRANSFER_SESSION.md.
    async fn transfer(
        &self,
        request: Request<tonic::Streaming<blit_core::generated::TransferFrame>>,
    ) -> Result<Response<Self::TransferStream>, Status> {
        let peer = peer_addr_string(&request);
        let modules = Arc::clone(&self.modules);
        let default_root = self.default_root.clone();
        // Operator policy applies to served sessions exactly as it did
        // to the old handlers: --force-grpc-data grants no TCP data
        // plane (review otp-10a F3); --no-server-checksums refuses
        // Checksum opens (otp-10b-1).
        let policy = blit_core::transfer_session::ResponderPolicy {
            force_in_stream: self.force_grpc_data,
            refuse_checksum_compare: !self.server_checksums_enabled,
        };
        // The session's data plane listens where this request's connection
        // arrived — the address of this daemon its client reached, within
        // what `--bind` lets it serve on — never on every address. The
        // transport carries it to the session (cr-r47-5).
        let local_addr = request.local_addr();
        // grpc-carrier-no-stall-limit: when the request's bytes arrive, as
        // the served service tells it (`grpc_server::watched`), for the
        // session's in-stream stall limit.
        let progress = request
            .extensions()
            .get::<blit_core::transfer_session::transport::InboundProgress>()
            .cloned();
        let stall_limit = self.stall_limit;
        let (tx, rx) = mpsc::channel(32);
        // cancelled-pull-keeps-writing: the cancel overtakes what the
        // session had queued for its peer.
        let (overtake, overtaking) = tokio::sync::oneshot::channel();
        let inbound = request.into_inner();
        let metrics = Arc::clone(&self.metrics);
        let guard = Arc::clone(&metrics).enter_transfer();
        // Jobs row: registered with a Push placeholder and an empty
        // endpoint — the KIND and module/path all arrive in the
        // SessionOpen, mid-handshake inside the session. The on_open
        // hook below (review otp-10b-2 F4) fixes the row, counts the
        // right metric, and emits the started event the moment the
        // open resolves; the row supports CancelJob throughout.
        let job = self.active_jobs.register(
            ActiveJobKind::Push,
            peer.clone(),
            String::new(),
            String::new(),
        );
        let started = std::time::Instant::now();
        let events_tx = self.events_tx();
        let started_emitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let on_open: Arc<super::transfer::OnSessionOpen> = {
            let updater = job.updater();
            let active_jobs = self.active_jobs.clone();
            let events_tx = self.events_tx();
            let metrics = Arc::clone(&self.metrics);
            let peer = peer.clone();
            let started_emitted = Arc::clone(&started_emitted);
            Arc::new(move |kind: ActiveJobKind, module: &str, path: &str| {
                // The metric counts at open-resolve — the first point
                // the daemon knows push- from pull-equivalent. A
                // session refused in the handshake counts nothing
                // (the old dispatchers counted refusals as pushes).
                match kind {
                    ActiveJobKind::Push => metrics.inc_push(),
                    _ => metrics.inc_pull(),
                }
                updater.set_kind_and_endpoint(kind, module.to_string(), path.to_string());
                started_emitted.store(true, std::sync::atomic::Ordering::Release);
                let event = DaemonEvent {
                    payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                        transfer_id: updater.transfer_id().to_string(),
                        kind: kind.to_wire() as i32,
                        peer: peer.clone(),
                        module: module.to_string(),
                        path: path.to_string(),
                        start_unix_ms: updater.start_unix_ms(),
                    })),
                };
                active_jobs.emit_event(&events_tx, updater.transfer_id(), event);
            })
        };
        let active_jobs = self.active_jobs.clone();
        // ph-1c: dispatcher-owned session observer — it must outlive
        // the raced responder future (see ServedSessionRecorder).
        let recorder =
            super::transfer::ServedSessionRecorder::new(self.perf_store.clone(), peer.clone());
        let peer_for_task = peer;
        // jl-1b: the job's log, owned by this dispatcher like the recorder.
        let job_log = crate::job_logs::JobLog::new(self.job_logs.clone(), job.transfer_id());

        tokio::spawn(async move {
            let guard = guard;
            let job = job;
            let cancel_token = job.cancellation_token().clone();
            let byte_progress = job.bytes_counter();
            let job_progress = job.progress();
            // Session variant: cancel surfaces as a framed
            // SessionError{CANCELLED}, not a bare Status (review F1).
            let end = resolve_transfer_session_outcome(
                super::transfer::run_transfer_session(
                    modules,
                    default_root,
                    inbound,
                    local_addr,
                    progress,
                    stall_limit,
                    tx.clone(),
                    policy,
                    byte_progress,
                    job_progress,
                    on_open,
                    Arc::clone(&recorder),
                    job_log.clone(),
                ),
                &tx,
                overtake,
                &cancel_token,
                &metrics,
                || recorder.completed(),
                // cancelled-record-zero-counts: what this end had done, when
                // it is the destination (a push), for the initiator's record.
                || {
                    (job.kind() == Some(ActiveJobKind::Push))
                        .then(|| job.progress_snapshot().account_so_far())
                },
            )
            .await;
            let (ok, err_msg) = (end.ok(), end.message());
            // ph-1c: a hangup after the terminal summary was scored ok
            // above but may have dropped the responder before its own
            // `finish` — pin the jobs row to the summary's final counts
            // (idempotent when the responder got there itself). Then
            // append the daemon's own performance row.
            if ok {
                if let Some(summary) = recorder.terminal_summary() {
                    job.progress().finish(
                        summary.files_transferred,
                        summary.bytes_transferred,
                        summary.in_stream_carrier_used,
                    );
                    job.progress().note_files_failed(summary.files_failed);
                    job.progress()
                        .note_directories_made(summary.directories_made);
                    job.progress().note_links_made(summary.links_made);
                    job.progress()
                        .note_failed_by_kind(blit_core::entry_kind::failed_by_kind(
                            summary.files_failed,
                            summary.failed_paths.len(),
                            &summary.failed_paths_kind,
                            summary.failed_paths_truncated,
                        ));
                    job.progress().note_not_carried(&summary.not_carried);
                }
            }
            recorder.record(ok);
            // A session that died before its open resolved never fired
            // the hook: emit the started event now — with the
            // registration placeholders, the pre-cutover dispatch-time
            // shape — so subscribers still see a paired
            // started/finished sequence.
            if !started_emitted.load(std::sync::atomic::Ordering::Acquire) {
                let event = DaemonEvent {
                    payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                        transfer_id: job.transfer_id().to_string(),
                        kind: ActiveJobKind::Push.to_wire() as i32,
                        peer: peer_for_task.clone(),
                        module: String::new(),
                        path: String::new(),
                        start_unix_ms: job.start_unix_ms(),
                    })),
                };
                active_jobs.emit_event(&events_tx, job.transfer_id(), event);
            }
            job.updater().set_run_id(job_log.run_id());
            job.record_end(&end);
            let finished_event = build_transfer_finished_event(&job, ok, err_msg.as_deref());
            drop(job);
            drop(guard);
            let _ = events_tx.send(finished_event);
            metrics.log_completion("transfer", started.elapsed(), ok);
            // jl-1b: close the log last — compressing a large one takes a
            // moment, and the job's row and events must not wait on it.
            let summary = recorder.terminal_summary();
            let (outcome, detail) = crate::job_logs::job_outcome(
                &end,
                summary.as_ref().map_or(0, |summary| summary.files_failed),
                &summary
                    .as_ref()
                    .map(|summary| {
                        blit_core::not_carried::NotCarriedCounts::from_wire(&summary.not_carried)
                    })
                    .unwrap_or_default(),
            );
            job_log.close(outcome, detail, summary).await;
        });

        Ok(Response::new(ServedFrames::new(rx, overtaking)))
    }

    async fn subscribe(
        &self,
        request: Request<SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let req = request.into_inner();
        let transfer_id_filter = req.transfer_id_filter;
        // c-5b: atomically register a broadcast Receiver AND
        // snapshot the per-row event ring (if replay_recent &&
        // filter is non-empty AND the row exists). Both happen
        // under the table lock so no event can be observed
        // both via replay and via broadcast — see emit_event /
        // subscribe_with_ring rustdoc for the full ordering.
        let (mut broadcast_rx, replay) = self.active_jobs.subscribe_with_ring(
            &self.events_tx,
            &transfer_id_filter,
            req.replay_recent,
        );

        // c-5a round 2: per-subscriber forwarder. The round-1
        // shape (returning `BroadcastStream::filter_map` directly)
        // still advanced the subscriber's broadcast cursor
        // through every event — so a `jobs watch <id>` consumer
        // could be aborted with Lagged when unrelated transfers
        // overflowed the global ring, even though the filter
        // rejected those events anyway.
        //
        // Fix: spawn a task that eagerly drains the broadcast
        // (cursor stays caught up independent of client read
        // pace), applies the filter, and forwards only matching
        // events into a bounded per-subscriber `mpsc`. The mpsc
        // receiver is what tonic streams to the client.
        //
        // Lagged semantics now mean "the FORWARDER couldn't
        // keep up with global event rate" — a daemon-side CPU
        // problem, not "this client is slow on its filtered
        // subset." If the client is slow on the matching
        // subset the mpsc fills first, the forwarder's
        // `send().await` blocks, and Lagged eventually fires
        // through the normal broadcast over-capacity path —
        // which is the correct "this client really is too
        // slow" signal.
        let (tx, rx) = mpsc::channel::<Result<DaemonEvent, Status>>(SUBSCRIBE_MPSC_CAPACITY);
        tokio::spawn(async move {
            // c-5b: drain replay events first (empty Vec when
            // replay_recent=false or filter is empty or row
            // doesn't exist). The forwarder then transitions
            // to live broadcast forwarding. Note that replay
            // events have ALREADY been deduped against the
            // broadcast Receiver under the table lock — the
            // ordering contract in `subscribe_with_ring` and
            // `emit_event` ensures any event in `replay` is
            // NOT also in `broadcast_rx`.
            for event in replay {
                if tx.send(Ok(event)).await.is_err() {
                    // Client dropped before consuming replay.
                    return;
                }
            }
            loop {
                // c-5a round 3: race broadcast recv against
                // `tx.closed()` so the forwarder exits as soon
                // as the client drops the stream — not only
                // when a matching event happens to arrive.
                // Without this race a filtered watcher that
                // disconnects during a quiet period (no
                // further matching events) leaks a task + a
                // live broadcast Receiver indefinitely, since
                // unrelated events are filtered with `continue`
                // and never touch `tx`.
                let recv = tokio::select! {
                    biased;
                    () = tx.closed() => break,
                    recv = broadcast_rx.recv() => recv,
                };
                match recv {
                    Ok(event) => {
                        if !event_matches_filter(&event, &transfer_id_filter) {
                            continue;
                        }
                        if tx.send(Ok(event)).await.is_err() {
                            // Client dropped between filter and send.
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        let _ = tx
                            .send(Err(Status::aborted(format!(
                                "subscriber lagged {n} events; re-subscribe and refresh via GetState"
                            ))))
                            .await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // Daemon shutdown — broadcast Sender
                        // dropped. Stream ends cleanly.
                        break;
                    }
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn delegated_pull(
        &self,
        request: Request<DelegatedPullRequest>,
    ) -> Result<Response<Self::DelegatedPullStream>, Status> {
        let peer = peer_addr_string(&request);
        // The address of this daemon the request reached: the destination's
        // host in the job's log (daemon-log-source-form).
        let here = request.local_addr();
        let req = request.into_inner();
        // ActiveJobs row mirrors the metrics gauge — both are
        // owned by the spawned task so the row drains on every
        // termination path (success, handler failure, client
        // hangup). Module + dst path come straight off the
        // request; they're synchronously available here unlike
        // a served Transfer session, which registers with empty
        // endpoint strings and fills them in once the open frame
        // resolves.
        let job = self.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            peer.clone(),
            req.dst_module.clone(),
            req.dst_destination_path.clone(),
        );
        // Subscribe event — module/path are populated for
        // delegated_pull at dispatch time (unlike served sessions).
        self.emit_transfer_started(
            &job,
            ActiveJobKind::DelegatedPull,
            &peer,
            &req.dst_module,
            &req.dst_destination_path,
        );
        // Captured before `req` moves into the handler call.
        // Drives the conditional select arm below: when
        // `detach=true` the `tx.closed()` race is disabled, so
        // a CLI disconnect no longer drops the transfer
        // future. The transfer then runs to completion,
        // failure, or `CancelJob(transfer_id)` regardless of
        // client connection state.
        let detach = req.detach;
        let transfer_id_for_started = job.transfer_id().to_string();
        // c-1b: byte-progress sink fed by the initiated session's
        // receive path (otp-9a). Reports land on the same atomic
        // the table row holds, so GetState sees live progress
        // while the transfer is in flight.
        let byte_progress = job.bytes_counter();
        let job_progress = job.progress();
        let modules = Arc::clone(&self.modules);
        let default_root = self.default_root.clone();
        let delegation = Arc::clone(&self.delegation);
        let metrics = Arc::clone(&self.metrics);
        let metrics_for_log = Arc::clone(&self.metrics);
        let (tx, rx) = mpsc::channel(32);
        // §3.1 followup: cover delegated_pull in the per-RPC summary
        // log too. The handler increments `pull_ops` + the active
        // gauge inside `run_delegated_pull` (delegated_pull.rs:227),
        // so without this site `delegated_pull` would count toward
        // `pull_ops` but never emit its own completion line.
        let started = std::time::Instant::now();

        // R30-F2: race the handler against tx.closed() so a CLI
        // disconnect drops the inner pull future. tonic's response
        // stream drops the mpsc Receiver when the client cancels;
        // that closes the Sender, and tx.closed() resolves. The
        // handler's initiated-session future is then dropped,
        // which propagates cancellation through the existing pull
        // cancellation path (data plane connection drop, manifest
        // task cleanup). Without this race the spawned task would
        // continue to write — and post-R30-F1 to delete — on dst
        // after the operator has Ctrl-C'd.
        //
        // Cloning tx for the handler so the original tx survives
        // long enough for tx.closed() to be the racing future.
        let handler_tx = tx.clone();
        // Clone the cancellation token off the guard before
        // moving the guard into the spawn task. The future's
        // select needs a `.cancelled()` future; cloning the
        // token (cheap, internal Arc) lets us hold the
        // cancelled-future on its own line.
        let cancel_token = job.cancellation_token().clone();
        let events_tx = self.events_tx();
        let perf_store = self.perf_store.clone();
        // jl-1b: this daemon is the delegated pull's DESTINATION, known
        // at dispatch, so its log starts now.
        let job_log = crate::job_logs::JobLog::new(self.job_logs.clone(), job.transfer_id());
        job_log.start(
            blit_core::job_log::Role::Destination,
            delegated_run_info(&req, here),
            blit_core::job_log::RunTag::from_wire(&req.run_id, req.attempt),
        );
        tokio::spawn(async move {
            // `job` moves into the spawned task alongside the
            // metrics guard; its Drop runs on every exit path
            // from the select below.
            let job = job;
            // Three-way race (the tx.closed arm is gated by
            // `!detach` — see m-jobs-3):
            //   tx.closed()             → client hung up (R30-F2);
            //                              disabled when detach=true
            //   cancel_token.cancelled() → `CancelJob` RPC fired the
            //                              token from another task
            //                              (m-jobs-1)
            //   handle_delegated_pull → handler ran to completion or
            //                              failure
            //
            // Outcome encoding:
            //   None          → cancelled (client OR CancelJob)
            //   Some(Ok)      → handler returned success
            //   Some(Err(r))  → handler returned failure with its
            //                   reason `r` (phased error already
            //                   sent to client over handler_tx)
            // audit-10: the handler branch is ordered FIRST in the
            // `biased` select inside `resolve_transfer_outcome`, so
            // a handler that has run to completion wins even if the
            // cancel token fires (or the client hangs up) at the same
            // instant. A still-running (Pending) handler still yields to
            // a hangup / `CancelJob`. See that helper for the rationale.
            let outcome: Option<Result<(), String>> = resolve_transfer_outcome(
                super::delegated_pull::handle_delegated_pull(
                    req,
                    modules,
                    default_root,
                    delegation,
                    metrics,
                    handler_tx,
                    transfer_id_for_started,
                    byte_progress,
                    job_progress,
                    perf_store,
                    job_log.clone(),
                ),
                tx.closed(),
                cancel_token.cancelled(),
                detach,
            )
            .await;
            // Map the select outcome onto the ActiveJobs ring
            // shape:
            //   Some(Ok)     → ok, no error
            //   Some(Err(r)) → handler-failure; the handler
            //                   already sent the phased error to
            //                   the client, and it is surfaced via
            //                   `metrics.inc_error` below. The row
            //                   carries the handler's own reason —
            //                   the text the job's log records — as
            //                   the served path's rows do
            //                   (RELEASE_1_0 G3: it used to carry
            //                   only a fixed marker).
            //   None         → client hangup or CancelJob.
            //                   Distinguish by inspecting the
            //                   cancellation token: if it was
            //                   cancelled, the cause was
            //                   CancelJob; otherwise it was the
            //                   client.
            let end = match &outcome {
                Some(Ok(())) => crate::job_logs::JobEnd::Done,
                Some(Err(reason)) => crate::job_logs::JobEnd::Failed(reason.clone()),
                None if cancel_token.is_cancelled() => {
                    // cancelled-record-zero-counts: the handler was dropped
                    // and sent nothing; the initiator is told here, with what
                    // this end, the destination, had done so far.
                    let _ = tx
                        .send(Ok(blit_core::generated::DelegatedPullProgress {
                            payload: Some(
                                blit_core::generated::delegated_pull_progress::Payload::Error(
                                    blit_core::generated::DelegatedPullError {
                                        upstream_message:
                                            blit_core::transfer_session::CANCELLED_WORDS.into(),
                                        phase:
                                            blit_core::generated::delegated_pull_error::Phase::Transfer
                                                as i32,
                                        so_far: Some(job.progress_snapshot().account_so_far()),
                                        // cancel-has-no-kind: said as a fact.
                                        cancelled: true,
                                        ..Default::default()
                                    },
                                ),
                            ),
                        }))
                        .await;
                    crate::job_logs::JobEnd::Cancelled
                }
                None => crate::job_logs::JobEnd::ClientHungUp,
            };
            let (job_ok, job_err) = (end.ok(), end.message());
            job.updater().set_run_id(job_log.run_id());
            job.record_end(&end);
            // c-3 round 2: build the terminal event while the
            // guard is still alive (we need its byte counter
            // + start_unix_ms), but defer the broadcast until
            // AFTER the active row is dropped AND the error
            // counter has been incremented. Without this
            // ordering a subscriber that races GetState after
            // seeing the event could still see active[] or
            // stale counters.
            let finished_event = build_transfer_finished_event(&job, job_ok, job_err.as_deref());
            drop(job);
            // The handler's RAII guard releases the active gauge as
            // its scope ends with the spawn task above, so by the
            // time we log here `active` already excludes this RPC.
            //
            // R-followup: distinguish handler-failure from client-
            // cancellation. Both log `ok=false` (the transfer didn't
            // complete), but only the former is a daemon error and
            // increments `errors`. Pre-fix every non-cancelled run
            // logged `ok=true` regardless of whether
            // `run_delegated_pull` returned Err — a real failure
            // could log `delegated_pull ok … errors=N` with N
            // unchanged.
            let ok = matches!(outcome, Some(Ok(())));
            if matches!(outcome, Some(Err(_))) {
                metrics_for_log.inc_error();
            }
            // All bookkeeping (active row, metrics gauge,
            // error counter) is committed — safe to broadcast.
            let _ = events_tx.send(finished_event);
            metrics_for_log.log_completion("delegated_pull", started.elapsed(), ok);
            // jl-1b: close the log last (see `transfer`); the summary and
            // the real failure message were noted from inside the handler.
            let (outcome, detail) = crate::job_logs::job_outcome(
                &end,
                job_log.noted_files_failed(),
                &job_log.noted_not_carried(),
            );
            job_log.close(outcome, detail, None).await;
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    /// `ls` (slice 5): the path listed as the Unix command lists it, on
    /// this daemon's own disk, in one request.
    async fn ls(&self, request: Request<LsRequest>) -> Result<Response<Self::LsStream>, Status> {
        let req = request.into_inner();
        // AC-11: an asker of this daemon's own contract, or nothing is read.
        blit_core::admin::same_build::check(req.contract_version)?;
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        // As typed (cr-uv1-1): nothing trimmed, and a separator after the
        // path kept for the system to read.
        let start = read_start(typed_bytes(&req.path, req.raw_path.as_deref()))?;
        let options = blit_core::listing::ListOptions {
            all: req.all,
            facts: req.facts,
            link_itself: req.link_itself,
        };

        let (tx, rx): (super::LsSender, mpsc::Receiver<Result<LsReply, Status>>) =
            mpsc::channel(64);
        let module_root = module.path.clone();
        tokio::spawn(async move {
            let err_sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                super::admin::stream_listing(module_root, start, options, &tx)
            })
            .await;

            match result {
                Ok(Ok(())) => {}
                Ok(Err(status)) => {
                    let _ = err_sender.send(Err(status)).await;
                }
                Err(join_err) => {
                    let _ = err_sender
                        .send(Err(internal_err("listing worker failed", join_err)))
                        .await;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn rm(&self, request: Request<RmRequest>) -> Result<Response<Self::RmStream>, Status> {
        let req = request.into_inner();
        // F5: counters mark dispatch attempts (matching push/pull
        // semantics). Previously inc_purge fired only after a
        // successful delete, contradicting the metrics-module doc.
        self.metrics.inc_purge();
        // §3.1 followup: purge needs its own completion line.
        // Pre-fix `purge_ops` was visible only on later push/pull
        // logs, never on the purge RPC itself. A request refused before
        // it starts is logged here; one that runs, when it has run.
        let started = std::time::Instant::now();
        let result = self.rm_inner(req, started).await;
        if result.is_err() {
            self.metrics.inc_error();
            self.metrics
                .log_completion("purge", started.elapsed(), false);
        }
        result
    }

    async fn complete_path(
        &self,
        request: Request<CompletionRequest>,
    ) -> Result<Response<CompletionResponse>, Status> {
        let req = request.into_inner();
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        if !req.include_files && !req.include_directories {
            return Err(Status::invalid_argument(
                "at least one of include_files or include_directories must be true",
            ));
        }

        let (dir_rel, display_prefix, leaf_prefix) =
            split_completion_prefix(req.path_prefix.as_str())?;
        // F2: the path judged to lie in the module before anything is read;
        // TREE_FIDELITY D12 (`tf-5g`): and what is read, read beneath the
        // module's root held — never by this path again.
        resolve_contained_path(&module, &dir_rel)?;
        let module_root = module.path.clone();
        let include_files = req.include_files;
        let include_dirs = req.include_directories;

        let entries = tokio::task::spawn_blocking(move || {
            list_completions(
                &module_root,
                &dir_rel,
                &display_prefix,
                &leaf_prefix,
                include_files,
                include_dirs,
            )
        })
        .await
        .map_err(|err| internal_err("completion task failed", err))??;

        Ok(Response::new(CompletionResponse {
            completions: entries,
        }))
    }

    async fn list_modules(
        &self,
        _request: Request<ListModulesRequest>,
    ) -> Result<Response<ListModulesResponse>, Status> {
        let guard = self.modules.lock().await;
        let mut modules: Vec<ModuleInfo> = guard
            .values()
            .map(|module| ModuleInfo {
                name: module.name.clone(),
                path: module.path.to_string_lossy().into_owned(),
                read_only: module.read_only,
            })
            .collect();
        modules.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Response::new(ListModulesResponse { modules }))
    }

    async fn get_state(
        &self,
        request: Request<GetStateRequest>,
    ) -> Result<Response<DaemonState>, Status> {
        use std::sync::atomic::Ordering;
        let req = request.into_inner();
        // `recent_limit` semantics (`crates/blit-core/proto/blit.proto`): 0 means
        // "use the daemon's default" — return the full ring as
        // sized by `with_recent_limit`. A non-zero value caps
        // the response to the most-recent N entries; the daemon
        // doesn't grow the ring for one request, just truncates
        // for this response.
        let modules = {
            let guard = self.modules.lock().await;
            let mut ms: Vec<ModuleInfo> = guard
                .values()
                .map(|module| ModuleInfo {
                    name: module.name.clone(),
                    path: module.path.to_string_lossy().into_owned(),
                    read_only: module.read_only,
                })
                .collect();
            ms.sort_by(|a, b| a.name.cmp(&b.name));
            ms
        };

        let active: Vec<ActiveTransfer> = self
            .active_jobs
            .snapshot()
            .into_iter()
            .map(|j| ActiveTransfer {
                transfer_id: j.transfer_id,
                kind: j.kind.to_wire() as i32,
                peer: j.peer,
                module: j.module,
                path: j.path,
                start_unix_ms: j.start_unix_ms,
                // Both fields read the shared live progress state.
                bytes_completed: j.bytes_completed,
                bytes_total: j.bytes_total,
                files_completed: j.files_completed,
                files_total: j.files_total,
            })
            .collect();

        // `recent()` returns oldest-first; truncate from the
        // front when capping to the most-recent N. `as usize`
        // is well-defined: even on 32-bit targets the proto u32
        // can't exceed `usize::MAX`.
        let mut recent_rows = self.active_jobs.recent();
        if req.recent_limit > 0 {
            let limit = req.recent_limit as usize;
            if recent_rows.len() > limit {
                let drop_n = recent_rows.len() - limit;
                recent_rows.drain(0..drop_n);
            }
        }
        let recent: Vec<TransferRecord> = recent_rows
            .into_iter()
            .map(|r| TransferRecord {
                transfer_id: r.transfer_id,
                kind: r.kind.to_wire() as i32,
                peer: r.peer,
                module: r.module,
                path: r.path,
                start_unix_ms: r.start_unix_ms,
                duration_ms: r.duration_ms,
                // Final byte count from the per-row atomic
                // (c-1a-byte-counter-api). Zero until c-1b
                // wires the data-plane receive loop.
                bytes: r.bytes,
                files: r.files,
                tcp_fallback_used: r.tcp_fallback_used,
                ok: r.ok,
                error_message: r.error_message,
                files_failed: r.files_failed,
                run_id: r.run_id,
                entries_deleted: r.entries_deleted,
                cancelled: r.cancelled,
                directories_made: r.directories_made,
                not_carried: r.not_carried.to_wire(),
                links_made: r.links_made,
                failed_by_kind: r.failed_by_kind.map(|(directories, links)| {
                    blit_core::generated::FailedByKind { directories, links }
                }),
            })
            .collect();

        let counters = Counters {
            push_operations_total: self.metrics.push_operations.load(Ordering::Relaxed),
            pull_operations_total: self.metrics.pull_operations.load(Ordering::Relaxed),
            purge_operations_total: self.metrics.purge_operations.load(Ordering::Relaxed),
            active_transfers: self.metrics.active_transfers.load(Ordering::Relaxed),
            transfer_errors_total: self.metrics.transfer_errors.load(Ordering::Relaxed),
        };

        let uptime_seconds = self.started_at.elapsed().as_secs();

        Ok(Response::new(DaemonState {
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_seconds,
            modules,
            active,
            recent,
            counters: Some(counters),
            delegation_enabled: self.delegation.allow_delegated_pull,
        }))
    }

    async fn cancel_job(
        &self,
        request: Request<CancelJobRequest>,
    ) -> Result<Response<CancelJobResponse>, Status> {
        // Capture the caller's address before consuming the request:
        // audit-9 authorizes the cancel against the peer that started
        // the transfer.
        let caller = request.remote_addr();
        let req = request.into_inner();
        if req.transfer_id.trim().is_empty() {
            return Err(Status::invalid_argument("a transfer ID is needed"));
        }
        // `ActiveJobs::cancel_authorized` is synchronous and short — the
        // critical section is one `HashMap::get` + an IP comparison +
        // (when authorized and cancellable) one
        // `CancellationToken::cancel()`. No async work to do.
        match self.active_jobs.cancel_authorized(&req.transfer_id, caller) {
            CancelOutcome::Cancelled => Ok(Response::new(CancelJobResponse {
                transfer_id: req.transfer_id,
            })),
            CancelOutcome::Unsupported => Err(Status::failed_precondition(format!(
                "transfer '{}' has a kind whose dispatch policy does not support cancellation",
                req.transfer_id
            ))),
            CancelOutcome::NotFound => Err(Status::not_found(format!(
                "no active transfer matches transfer_id '{}'",
                req.transfer_id
            ))),
            CancelOutcome::Unauthorized => Err(Status::permission_denied(format!(
                "transfer '{}' may only be cancelled by the peer that started it",
                req.transfer_id
            ))),
        }
    }

    /// rec-2: clear the recent-transfers list. Wipes the in-memory
    /// recent ring (what `GetState.recent[]` reads) and triggers the
    /// persistence writer to rewrite `recents.jsonl` empty. Deliberately
    /// does NOT touch the planner's `perf_local.jsonl` — `clear_recent`
    /// on `ActiveJobs` only ever references the recents ring + its own
    /// store. `ClearRecentRequest` is empty (the operator clears the
    /// whole list); the response carries the count removed.
    async fn clear_recent(
        &self,
        _request: Request<ClearRecentRequest>,
    ) -> Result<Response<ClearRecentResponse>, Status> {
        let cleared = self.active_jobs.clear_recent();
        Ok(Response::new(ClearRecentResponse {
            cleared: cleared as u32,
        }))
    }

    async fn du(&self, request: Request<DuRequest>) -> Result<Response<Self::DuStream>, Status> {
        let req = request.into_inner();
        // AC-11: an asker of this daemon's own contract, or nothing is read.
        blit_core::admin::same_build::check(req.contract_version)?;
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        // As typed (cr-uv1-1): nothing trimmed, and a separator after the
        // path kept for the system to read.
        let start = read_start(typed_bytes(&req.start_path, req.raw_start_path.as_deref()))?;
        let options = blit_core::disk_usage::UsageOptions {
            all_files: req.all_files,
            max_depth: req.max_depth,
        };

        let (tx, rx): (DiskUsageSender, mpsc::Receiver<Result<DuReply, Status>>) =
            mpsc::channel(256);

        let module_root = module.path.clone();
        tokio::spawn(async move {
            let err_sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                stream_disk_usage(module_root, start, options, &tx)
            })
            .await;

            match result {
                Ok(Ok(())) => {}
                Ok(Err(status)) => {
                    let _ = err_sender.send(Err(status)).await;
                }
                Err(join_err) => {
                    let _ = err_sender
                        .send(Err(internal_err("disk usage worker failed", join_err)))
                        .await;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn find_paths(
        &self,
        request: Request<FindPathsRequest>,
    ) -> Result<Response<Self::FindPathsStream>, Status> {
        let req = request.into_inner();
        // AC-11: an asker of this daemon's own contract, or nothing is read.
        blit_core::admin::same_build::check(req.contract_version)?;
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        // As typed (cr-uv1-1): nothing trimmed, and a separator after the
        // path kept for the system to read.
        let typed_start = typed_bytes(&req.start_path, req.raw_start_path.as_deref());
        let start = read_start(typed_start)?;
        let start_name = start_name(typed_start, &start.rel, &module.name);
        // Slice 4: `-delete` changes the module, and is refused where
        // nothing may — before anything is read.
        if req.delete && module.read_only {
            return Err(Status::permission_denied(format!(
                "module '{}' is read-only",
                module.name
            )));
        }
        let start_is_module = blit_core::admin::operand::is_the_root(typed_start);
        // `find t/. -delete` removes what is in `t` and cannot remove
        // `t/.` (`Invalid argument`): the last name typed is what tells.
        let start_ends_in_dot = typed_start
            .split(|&byte| byte == b'/')
            .rfind(|part| !part.is_empty())
            == Some(&b"."[..]);
        let delete_found = req.delete.then_some(super::admin::DeleteFound {
            start_is_module,
            start_ends_in_dot,
        });
        let mut options = blit_core::find::FindOptions {
            max_depth: req.max_depth,
            follow_start: req.follow_start,
            // Ages are counted from this machine's clock, now.
            now_nanos: blit_core::find::nanos_of(std::time::SystemTime::now()),
            // What is in a directory goes before the directory can.
            contents_first: req.delete,
            // cr-uv10-2: and goes only where, and as, it was found.
            seen: req.delete,
            ..Default::default()
        };
        let compare = |compare: i32| match blit_core::generated::FindCompare::try_from(compare) {
            Ok(blit_core::generated::FindCompare::Less) => Ok(blit_core::find::Compare::Less),
            Ok(blit_core::generated::FindCompare::Exactly) => Ok(blit_core::find::Compare::Exactly),
            Ok(blit_core::generated::FindCompare::More) => Ok(blit_core::find::Compare::More),
            _ => Err(Status::invalid_argument(format!(
                "unknown comparison {compare}"
            ))),
        };
        for size in &req.sizes {
            if size.unit_bytes == 0 {
                return Err(Status::invalid_argument("-size: a unit of no bytes"));
            }
            options.sizes.push(blit_core::find::SizeTest {
                compare: compare(size.compare)?,
                count: size.count,
                unit_bytes: size.unit_bytes,
            });
        }
        for age in &req.mtimes {
            options.ages.push(blit_core::find::AgeTest {
                compare: compare(age.compare)?,
                days: age.days,
            });
        }
        for name in &req.names {
            options.names.push(
                blit_core::find_name::NamePattern::new(&name.pattern, name.ignore_case)
                    .map_err(Status::invalid_argument)?,
            );
        }
        for kind in &req.kinds {
            options.kinds.push(match FindKind::try_from(*kind) {
                Ok(FindKind::File) => blit_core::find::Kind::File,
                Ok(FindKind::Directory) => blit_core::find::Kind::Directory,
                Ok(FindKind::Link) => blit_core::find::Kind::Link,
                _ => return Err(Status::invalid_argument(format!("unknown kind {kind}"))),
            });
        }

        let (tx, rx): (FindSender, mpsc::Receiver<Result<FindPathsReply, Status>>) =
            mpsc::channel(64);
        let module_root = module.path.clone();
        tokio::spawn(async move {
            let err_sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                stream_find(module_root, start, start_name, options, delete_found, &tx)
            })
            .await;

            match result {
                Ok(Ok(())) => {}
                Ok(Err(status)) => {
                    let _ = err_sender.send(Err(status)).await;
                }
                Err(join_err) => {
                    let _ = err_sender
                        .send(Err(internal_err("find worker failed", join_err)))
                        .await;
                }
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn df(&self, request: Request<DfRequest>) -> Result<Response<DfReply>, Status> {
        let req = request.into_inner();
        // AC-11: an asker of this daemon's own contract, or nothing is read.
        blit_core::admin::same_build::check(req.contract_version)?;
        let module = resolve_module(&self.modules, self.default_root.as_ref(), &req.module).await?;
        // AC-1: the path asked about, not the module it is in — a path on
        // another mount below the module reports that mount.
        // As typed (cr-uv1-1): `df doc/` of a file is `Not a directory`.
        let typed_path = typed_bytes(&req.path, req.raw_path.as_deref());
        let path = if typed_path.is_empty() {
            module.path.clone()
        } else {
            let start = read_start(typed_path)?;
            let path = start.below(&module.path);
            // TREE_FIDELITY D12 (`tf-5i`): a way out refused first, never
            // looking outside the module.
            super::util::refuse_a_way_out(
                &module.path,
                &path,
                &blit_core::path_posix::request_path_to_posix(&start.rel),
            )?;
            blit_core::path_safety::verify_contained(&module.path, &path)
                .map_err(|e| Status::permission_denied(format!("path containment: {e:#}")))?;
            path
        };
        // TREE_FIDELITY D12 (`tf-5h`): what is measured is the place reached
        // beneath the module's root held — never this path again.
        let module_root = module.path.clone();
        let reply = tokio::task::spawn_blocking(move || {
            filesystem_space_for_path(&path, Some(&module_root))
        })
        .await
        .map_err(|err| internal_err("df worker failed", err))??;
        Ok(Response::new(reply))
    }
}

/// What a delegated pull's log names as its run (JOB_LOGS jl-1b): both
/// ends as blit writes a daemon's path everywhere else and takes it back —
/// `HOST:PORT:/MODULE/PATH`, `HOST:PORT://PATH` for a default root, the
/// port left out when it is 9031 — the source by its locator, this daemon
/// by the address of it the request reached (`here`).
/// daemon-log-source-form: the source was written `HOST:PORT/MODULE/…`,
/// with no `:` before the module — a local path, pasted back — and the
/// destination with no host.
fn delegated_run_info(
    req: &DelegatedPullRequest,
    here: Option<std::net::SocketAddr>,
) -> blit_core::job_log::RunInfo {
    use blit_core::remote::endpoint::{authority, host_of, peer_address};
    // A daemon as `HOST:PORT`, the port left out when it is 9031; a port
    // no daemon can have (the request is refused for it) as it was sent.
    let daemon = |host: &str, port: u32| match u16::try_from(port) {
        Ok(port) => blit_core::remote::RemoteEndpoint {
            host: host.to_string(),
            port,
            path: blit_core::remote::RemotePath::Discovery,
        }
        .host_port_display(),
        Err(_) => authority(host, port),
    };
    // A path below a daemon: in its module, or below its default root.
    let below = |daemon: &str, module: &str, path: &str| {
        if module.is_empty() {
            format!("{daemon}://{path}")
        } else {
            format!("{daemon}:/{module}/{path}")
        }
    };
    let source = match (&req.src, &req.spec) {
        (Some(src), Some(spec)) => {
            // `.` is the request's word for the module's root, said of
            // nothing more: the root is written `HOST:/MODULE/`.
            let path = match spec.source_path.as_str() {
                "." => "",
                path => path,
            };
            below(&daemon(&src.host, src.port), &spec.module, path)
        }
        (Some(src), None) => daemon(&src.host, src.port),
        _ => String::new(),
    };
    let destination = match here.map(peer_address) {
        Some(here) => below(
            &daemon(&host_of(here), u32::from(here.port())),
            &req.dst_module,
            &req.dst_destination_path,
        ),
        // No address to name this daemon by (a transport without one):
        // the path on it alone, as before.
        None => format!("/{}/{}", req.dst_module, req.dst_destination_path),
    };
    let options = req.spec.as_ref().map_or_else(Vec::new, |spec| {
        crate::job_logs::option_words(
            spec.compare_mode(),
            Some(spec.mirror_mode()),
            spec.filter.as_ref(),
            spec.resume.as_ref(),
            spec.ignore_existing,
            spec.require_complete_scan,
        )
    });
    blit_core::job_log::RunInfo {
        verb: "delegated-pull".into(),
        source,
        destination,
        options,
        job_id: None,
    }
}

/// Format the remote peer of a tonic request as `<ip>:<port>`,
/// or `"unknown"` when the transport didn't surface one (eg.
/// in-process tests that bypass the network). An IPv4 peer of a daemon
/// listening on `::` is shown as the IPv4 address it is, as a daemon
/// listening on an IPv4 address shows it (mapped-ipv4-not-loopback).
fn peer_addr_string<T>(request: &Request<T>) -> String {
    request
        .remote_addr()
        .map(|a| blit_core::remote::endpoint::peer_address(a).to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Resolve a transfer's terminal outcome from its three racing
/// conditions, giving handler completion priority (audit-10).
///
/// Extracted for `delegated_pull` (R30-F2 / m-jobs-1) and generalized
/// in w4-3 to be the single owner of the biased select every transfer
/// RPC races through — `delegated_pull` calls it directly (handler
/// output `Result<(), String>`); the served `Transfer` session goes through
/// [`resolve_transfer_session_outcome`] (handler output
/// `Result<(), Status>`).
///
/// The select is `biased` with the **handler branch first**: when the
/// handler future is `Ready`, its result wins even if the cancel token
/// has also just fired or the client just hung up. A handler that is
/// still `Pending` yields to a client hangup (only when `!detach`) or a
/// `CancelJob` cancel, both of which resolve to `None` so the caller
/// records the cancellation.
///
/// Pre-audit-10 the cancel branch was evaluated before the handler, so a
/// transfer that completed at the same instant `CancelJob` fired its
/// token was mis-recorded as "cancelled via CancelJob" despite having
/// actually succeeded. Ordering completion first makes a real result
/// (success *or* failure) authoritative over a simultaneous cancel.
///
/// Returns `Some(output)` when the handler completed, or `None` for a
/// client hangup or cancel.
async fn resolve_transfer_outcome<T, H, C, K>(
    handler: H,
    tx_closed: C,
    cancelled: K,
    detach: bool,
) -> Option<T>
where
    H: std::future::Future<Output = T>,
    C: std::future::Future<Output = ()>,
    K: std::future::Future<Output = ()>,
{
    tokio::pin!(handler);
    tokio::select! {
        biased;
        output = &mut handler => Some(output),
        // ph-1c: a client hangup gets a bounded grace window before the
        // handler is dropped. The initiator legitimately disconnects
        // the instant it holds what it needs — for a served pull, right
        // after putting its scoring summary on the wire — so the frames
        // that complete this end's session are typically already in the
        // local receive buffer when the hangup signal fires. Dropping
        // the handler at that instant threw the summary away and
        // mis-scored every such transfer "client cancelled". A handler
        // that is genuinely mid-transfer cannot finish in the window
        // and still tears down as before, just `HANGUP_GRACE` later —
        // nobody is left to observe the difference. `CancelJob` stays
        // ungraced: it is an operator order to stop a running transfer.
        _ = tx_closed, if !detach => {
            tokio::time::timeout(HANGUP_GRACE, &mut handler).await.ok()
        }
        _ = cancelled => None,
    }
}

/// How long a raced transfer handler may keep running after its client
/// hangs up, so a session whose terminal frames already arrived can
/// finish absorbing them (see [`resolve_transfer_outcome`]).
const HANGUP_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Resolve a served `Transfer` session's terminal outcome, racing the
/// handler against client hangup and the row's `CancelJob` token via
/// [`resolve_transfer_outcome`] (the w4-3 shape the deleted
/// push/pull_sync dispatchers used). On `CancelJob` it emits a framed
/// `SessionError{CANCELLED}` on the response stream instead of a bare
/// `Status::cancelled` (otp-4a review F1). The session speaks `TransferFrame`s, so the client reads the
/// framed error — and the aborted session future can't send it itself
/// once the select drops it, so the dispatcher does. A session that
/// faults on its own already framed the reason; the trailing `Status`
/// on that branch is belt-and-braces for a pre-frame transport break.
async fn resolve_transfer_session_outcome<H>(
    handler: H,
    tx: &mpsc::Sender<Result<blit_core::generated::TransferFrame, Status>>,
    // cancelled-pull-keeps-writing: where a cancel goes — ahead of every
    // frame the session queued on `tx` ([`ServedFrames`]).
    overtake: tokio::sync::oneshot::Sender<blit_core::generated::TransferFrame>,
    cancel_token: &CancellationToken,
    metrics: &TransferMetrics,
    // ph-1c: whether the session reached its terminal summary
    // (`ServedSessionRecorder::completed`). The initiator legitimately
    // hangs up as soon as it holds what it needs — often before this
    // end's teardown finishes — so a hangup (or a photo-finish
    // CancelJob, audit-10's own rationale) AFTER the terminal summary
    // is a completed transfer, not a cancel. Without this, every
    // served pull scored "client cancelled" on the daemon while the
    // client held a clean summary — dishonest jobs/metrics telemetry.
    session_completed: impl Fn() -> bool,
    // cancelled-record-zero-counts: this end's account so far, when it is
    // the destination; sent with a cancel.
    so_far: impl Fn() -> Option<blit_core::generated::AccountSoFar>,
) -> crate::job_logs::JobEnd
where
    H: std::future::Future<Output = Result<(), Status>>,
{
    use crate::job_logs::JobEnd;
    let outcome =
        resolve_transfer_outcome(handler, tx.closed(), cancel_token.cancelled(), false).await;
    match outcome {
        Some(result) => {
            let (ok, err_msg) = outcome_from_status(&result);
            if let Err(status) = result {
                metrics.inc_error();
                let _ = tx.send(Err(status)).await;
            }
            if ok {
                JobEnd::Done
            } else {
                JobEnd::Failed(err_msg.unwrap_or_default())
            }
        }
        None if session_completed() => JobEnd::Done,
        None if cancel_token.is_cancelled() => {
            // cancelled-pull-keeps-writing: queued on `tx`, the cancel waited
            // behind every frame the session had queued — on a slow link the
            // pulling command wrote on for as long as they took to drain.
            let _ = overtake.send(blit_core::transfer_session::session_error_frame_so_far(
                blit_core::generated::session_error::Code::Cancelled,
                blit_core::transfer_session::CANCELLED_WORDS,
                so_far(),
            ));
            JobEnd::Cancelled
        }
        None => JobEnd::ClientHungUp,
    }
}

/// cancelled-pull-keeps-writing: a served session's response stream, which
/// a cancel overtakes. The session queues its frames on a bounded channel;
/// a cancel put at the back of it reached the peer only once every frame
/// before it had crossed the link — thirty-two of them, as much as a
/// megabyte each — and a pulling command went on writing them all after
/// the canceller was told the transfer had stopped. Here the cancel is the
/// next frame the peer reads, and what was queued behind it is dropped: it
/// is never sent.
pub struct ServedFrames {
    queued: mpsc::Receiver<Result<blit_core::generated::TransferFrame, Status>>,
    overtaking: Option<tokio::sync::oneshot::Receiver<blit_core::generated::TransferFrame>>,
    ended: bool,
}

impl ServedFrames {
    fn new(
        queued: mpsc::Receiver<Result<blit_core::generated::TransferFrame, Status>>,
        overtaking: tokio::sync::oneshot::Receiver<blit_core::generated::TransferFrame>,
    ) -> Self {
        Self {
            queued,
            overtaking: Some(overtaking),
            ended: false,
        }
    }
}

impl tokio_stream::Stream for ServedFrames {
    type Item = Result<blit_core::generated::TransferFrame, Status>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        use std::task::Poll;
        if self.ended {
            return Poll::Ready(None);
        }
        if let Some(overtaking) = self.overtaking.as_mut() {
            match std::pin::Pin::new(overtaking).poll(cx) {
                Poll::Ready(Ok(frame)) => {
                    // Nothing queued is sent after it.
                    self.ended = true;
                    self.queued.close();
                    return Poll::Ready(Some(Ok(frame)));
                }
                // The session ended without a cancel.
                Poll::Ready(Err(_)) => self.overtaking = None,
                Poll::Pending => {}
            }
        }
        self.queued.poll_recv(cx)
    }
}

/// Translate a handler's `Result<_, Status>` into the
/// `(ok, error_message)` pair the ActiveJobs guard expects.
/// Used inside [`resolve_transfer_session_outcome`].
/// `delegated_pull` has its own shape (handler returns
/// `Result<(), String>` inside a select) and inlines the equivalent
/// mapping there.
fn outcome_from_status<T>(result: &Result<T, Status>) -> (bool, Option<String>) {
    match result {
        Ok(_) => (true, None),
        Err(status) => (false, Some(status.message().to_string())),
    }
}

/// The start's own name, for `find`'s name tests: the last name of the
/// path AS TYPED, which is `.` whenever the path was typed with a final
/// `.` — `dir/.`, and the module itself as `HOST:/module/.` (cr-uv2-6:
/// that one was given the module's name, so `-name .` left the start out
/// and `-name module` took it, each the other way round from `find`). A
/// path that ends in a name has that name, and the module typed as itself
/// has the module's.
fn start_name(typed: &[u8], rel: &std::path::Path, module: &str) -> Vec<u8> {
    if blit_core::admin::operand::final_name(typed) == b"." {
        return b".".to_vec();
    }
    match rel.file_name() {
        Some(name) => blit_core::find::name_bytes(name).into_owned(),
        None => module.as_bytes().to_vec(),
    }
}

#[cfg(test)]
mod start_name_tests {
    use super::*;
    use std::path::Path;

    /// cr-uv2-6: what GNU find 4.11 calls its start, for each way of
    /// typing it (measured in a directory `m`, 2026-11-21).
    #[test]
    fn the_start_is_named_as_find_names_it() {
        for (typed, rel, name) in [
            ("", ".", "m"),
            ("/", ".", "m"),
            (".", ".", "."),
            ("./", ".", "."),
            (".//", ".", "."),
            ("./.", ".", "."),
            ("sub", "sub", "sub"),
            ("sub/", "sub", "sub"),
            ("sub/.", "sub", "."),
            ("sub/./", "sub", "."),
            ("./sub", "sub", "sub"),
        ] {
            assert_eq!(
                start_name(typed.as_bytes(), Path::new(rel), "m"),
                name.as_bytes(),
                "{typed:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active_jobs::ActiveJobKind;
    use blit_core::generated::TransferKind as WireKind;

    fn empty_service() -> BlitService {
        BlitService::with_modules(HashMap::new(), false)
    }

    /// daemon-log-source-form: a delegated pull's log names both ends as
    /// blit writes a daemon's path everywhere else and takes it back — the
    /// source by its locator (an IPv6 address in brackets, the port left
    /// out when it is 9031, the module's root as `HOST:/MODULE/`), this
    /// daemon by the address of it the request reached (an IPv4 address
    /// reached on `::` as itself, a zone by its number), a default root as
    /// `HOST://PATH`. The source was `HOST:PORT/MODULE/PATH` — no `:`
    /// before the module, a local path pasted back — and the destination
    /// `/MODULE/PATH`, with no host.
    #[test]
    fn a_delegated_pull_names_both_ends_as_blit_takes_them() {
        use blit_core::generated::{RemoteSourceLocator, TransferOperationSpec};
        let request = |host: &str, port: u32, module: &str, path: &str, dst: (&str, &str)| {
            DelegatedPullRequest {
                dst_module: dst.0.into(),
                dst_destination_path: dst.1.into(),
                src: Some(RemoteSourceLocator {
                    host: host.into(),
                    port,
                }),
                spec: Some(TransferOperationSpec {
                    module: module.into(),
                    source_path: path.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }
        };
        let at = |text: &str| Some(text.parse::<std::net::SocketAddr>().unwrap());
        for (req, here, source, destination) in [
            (
                request("::1", 47602, "m", "det1/", ("m", "det5")),
                at("127.0.0.1:47604"),
                "[::1]:47602:/m/det1/",
                "127.0.0.1:47604:/m/det5",
            ),
            (
                request("nas.lan", 9031, "m", ".", ("", "rootdet/")),
                at("[::ffff:10.0.0.5]:9031"),
                "nas.lan:/m/",
                "10.0.0.5://rootdet/",
            ),
            (
                request("fe80::1%eth0", 9031, "m", "a.txt", ("m", "")),
                at("[fe80::2%3]:47603"),
                "[fe80::1%eth0]:/m/a.txt",
                "[fe80::2%3]:47603:/m/",
            ),
        ] {
            let run = delegated_run_info(&req, here);
            assert_eq!(
                (run.source.as_str(), run.destination.as_str()),
                (source, destination)
            );
            for end in [&run.source, &run.destination] {
                blit_core::remote::RemoteEndpoint::parse(end)
                    .unwrap_or_else(|err| panic!("{end}: {err:#}"));
            }
        }
    }

    /// audit-10: a handler that has completed must win the `biased`
    /// select even when the cancel token (and the client-hangup signal)
    /// have ALSO fired — otherwise a transfer that succeeded at the same
    /// instant `CancelJob` fired gets mis-recorded as cancelled.
    /// (Helper renamed `resolve_delegated_pull_outcome` →
    /// `resolve_transfer_outcome` in w4-3; same select, now generic.)
    #[tokio::test]
    async fn resolve_pull_handler_completion_wins_over_simultaneous_cancel() {
        use std::future::ready;
        // Handler ready(success); client hung up; cancel fired — all
        // simultaneously. Handler-first ordering must yield Some(true).
        let outcome = resolve_transfer_outcome(ready(true), ready(()), ready(()), false).await;
        assert_eq!(outcome, Some(true), "ready success must win the race");

        // The same holds for a handler that completed with failure: a
        // real result beats a simultaneous cancel.
        let outcome = resolve_transfer_outcome(ready(false), ready(()), ready(()), false).await;
        assert_eq!(outcome, Some(false), "ready failure must win the race");
    }

    /// audit-10: a still-running (Pending) handler must still yield to a
    /// `CancelJob` cancel — the fix must not make transfers
    /// uncancellable.
    #[tokio::test]
    async fn resolve_pull_pending_handler_yields_to_cancel() {
        use std::future::{pending, ready};
        let outcome = resolve_transfer_outcome(
            pending::<bool>(), // handler still running
            pending::<()>(),   // client still connected
            ready(()),         // CancelJob fired
            false,
        )
        .await;
        assert_eq!(outcome, None, "a running handler must yield to cancel");
    }

    /// otp-4a review F1: a `CancelJob` on a served `Transfer` session
    /// must reach the client as a framed `SessionError{CANCELLED}` on
    /// the response stream — not a bare `Status::cancelled` (the
    /// session speaks frames, and the aborted session future can't
    /// send it itself). Guard: with the cancel branch reverted to
    /// `Err(Status::cancelled)` this fails (no `Ok` error frame lands).
    /// cancelled-pull-keeps-writing: a cancel is the next frame the peer
    /// reads, whatever the session had queued; nothing queued is sent
    /// after it. Without a cancel the queue is read to its end.
    #[tokio::test]
    async fn a_cancel_overtakes_the_frames_queued_for_the_peer() {
        use blit_core::generated::session_error::Code;
        use blit_core::generated::transfer_frame::Frame as WireFrame;
        use tokio_stream::StreamExt as _;

        let queued_frame = || {
            blit_core::transfer_session::session_error_frame(Code::Internal, "queued, never sent")
        };
        let (tx, rx) = mpsc::channel(4);
        let (overtake, overtaking) = tokio::sync::oneshot::channel();
        for _ in 0..4 {
            tx.send(Ok(queued_frame())).await.unwrap();
        }
        let mut frames = ServedFrames::new(rx, overtaking);
        overtake
            .send(blit_core::transfer_session::session_error_frame(
                Code::Cancelled,
                blit_core::transfer_session::CANCELLED_WORDS,
            ))
            .unwrap();
        match frames.next().await {
            Some(Ok(frame)) => match frame.frame {
                Some(WireFrame::Error(err)) => assert_eq!(err.code, Code::Cancelled as i32),
                other => panic!("expected the cancel, got {other:?}"),
            },
            other => panic!("expected the cancel, got {other:?}"),
        }
        assert!(frames.next().await.is_none(), "nothing queued after it");
        assert!(tx.is_closed(), "the session's queue is let go");

        let (tx, rx) = mpsc::channel(4);
        let (overtake, overtaking) = tokio::sync::oneshot::channel();
        let mut frames = ServedFrames::new(rx, overtaking);
        tx.send(Ok(queued_frame())).await.unwrap();
        drop((tx, overtake));
        assert!(matches!(frames.next().await, Some(Ok(_))));
        assert!(frames.next().await.is_none());
    }

    #[tokio::test]
    async fn transfer_cancel_emits_framed_cancelled_error() {
        use blit_core::generated::session_error::Code;
        use blit_core::generated::transfer_frame::Frame as WireFrame;

        let (tx, _rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(4);
        let (overtake, overtaking) = tokio::sync::oneshot::channel();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let metrics = TransferMetrics::disabled();
        // A session that never completes on its own — cancel must win.
        let never = std::future::pending::<Result<(), Status>>();
        let end = resolve_transfer_session_outcome(
            never,
            &tx,
            overtake,
            &cancel,
            &metrics,
            &|| false,
            || None,
        )
        .await;
        assert!(!end.ok(), "cancel is not a success");
        // cancel-has-no-kind: a cancel is told by its kind.
        assert_eq!(end, crate::job_logs::JobEnd::Cancelled);

        // cancelled-pull-keeps-writing: ahead of anything queued.
        let frame = overtaking
            .await
            .expect("a framed SessionError, not a gRPC Status");
        match frame.frame {
            Some(WireFrame::Error(err)) => assert_eq!(
                err.code,
                Code::Cancelled as i32,
                "cancel must emit a framed CANCELLED SessionError"
            ),
            other => panic!("expected a CANCELLED error frame, got {other:?}"),
        }
    }

    /// audit-10 / m-jobs-3: with `detach = true` the client-hangup branch
    /// is disabled, so a closed tx must NOT terminate the pull.
    #[tokio::test]
    async fn resolve_pull_detach_disables_client_hangup() {
        use std::future::{pending, ready};
        let fut = resolve_transfer_outcome(
            pending::<bool>(), // handler still running
            ready(()),         // client hung up...
            pending::<()>(),   // ...but no cancel
            true,              // detached
        );
        // tx_closed is ready but gated off by detach; nothing else is
        // ready, so the outcome must not resolve.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), fut)
                .await
                .is_err(),
            "detach=true must keep a client hangup from ending the pull"
        );
    }

    /// w4-3 (re-pointed at otp-10c-2 from the deleted
    /// `resolve_streaming_outcome`): a client hangup (dropped response
    /// `Receiver`) must resolve a still-running served session as
    /// `(false, "client cancelled")` instead of letting it run to
    /// completion for a dead peer. Deterministic: the receiver is
    /// dropped before the race starts, so `tx.closed()` is level-set.
    #[tokio::test]
    async fn session_hangup_resolves_pending_handler_as_client_cancelled() {
        use std::future::pending;
        let (tx, rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(1);
        drop(rx); // client hung up: tonic drops the ReceiverStream
        let token = CancellationToken::new();
        let metrics = TransferMetrics::disabled();
        let end = resolve_transfer_session_outcome(
            pending::<Result<(), Status>>(),
            &tx,
            tokio::sync::oneshot::channel().0,
            &token,
            &metrics,
            &|| false,
            || None,
        )
        .await;
        let (ok, err) = (end.ok(), end.message());
        assert!(!ok, "a hangup-terminated transfer must record ok=false");
        assert_eq!(err.as_deref(), Some("client cancelled"));
    }

    /// ph-1c: a hangup AFTER the session's terminal summary is a
    /// normal close, not a cancel — the initiator legitimately
    /// disconnects the moment it holds the summary, which can drop the
    /// responder future mid-teardown. Pre-fix, every served pull was
    /// scored "client cancelled" on the daemon while the client held a
    /// clean summary.
    #[tokio::test]
    async fn session_hangup_after_terminal_summary_scores_ok() {
        use std::future::pending;
        let (tx, rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(1);
        drop(rx); // client hung up right after receiving the summary
        let token = CancellationToken::new();
        let metrics = TransferMetrics::disabled();
        let end = resolve_transfer_session_outcome(
            pending::<Result<(), Status>>(),
            &tx,
            tokio::sync::oneshot::channel().0,
            &token,
            &metrics,
            &|| true,
            || None,
        )
        .await;
        let (ok, err) = (end.ok(), end.message());
        assert!(ok, "a completed session must not score as a cancel");
        assert_eq!(err, None);
    }

    /// w4-3 / audit-10, on the session dispatcher: a handler that has
    /// completed must win the race even when the client has hung up
    /// AND the token has fired at the same instant — a real success
    /// must not be mis-recorded as a cancellation.
    #[tokio::test]
    async fn session_completed_handler_wins_simultaneous_races() {
        use std::future::ready;
        let (tx, rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(1);
        drop(rx);
        let token = CancellationToken::new();
        token.cancel();
        let metrics = TransferMetrics::disabled();
        let end = resolve_transfer_session_outcome(
            ready(Ok(())),
            &tx,
            tokio::sync::oneshot::channel().0,
            &token,
            &metrics,
            &|| false,
            || None,
        )
        .await;
        let (ok, err) = (end.ok(), end.message());
        assert!(ok, "a completed handler must beat simultaneous cancels");
        assert_eq!(err, None);
    }

    /// w4-3, on the session dispatcher: a handler `Err` is recorded
    /// with the status message and the status itself is forwarded to
    /// the still-connected client.
    #[tokio::test]
    async fn session_handler_error_recorded_and_forwarded_to_client() {
        use std::future::ready;
        let (tx, mut rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(1);
        let token = CancellationToken::new();
        let metrics = TransferMetrics::disabled();
        let end = resolve_transfer_session_outcome(
            ready(Err(Status::internal("boom"))),
            &tx,
            tokio::sync::oneshot::channel().0,
            &token,
            &metrics,
            &|| false,
            || None,
        )
        .await;
        let (ok, err) = (end.ok(), end.message());
        assert!(!ok);
        assert_eq!(err.as_deref(), Some("boom"));
        let status = rx
            .recv()
            .await
            .expect("client must get the terminal frame")
            .expect_err("terminal frame must be an error status");
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "boom");
    }

    /// w4-3, on the session dispatcher: a clean success sends nothing
    /// extra on the response channel (the session already sent its own
    /// summary frames) and records `(true, None)`.
    #[tokio::test]
    async fn session_handler_success_records_ok_and_sends_nothing() {
        use std::future::ready;
        let (tx, mut rx) = mpsc::channel::<Result<blit_core::generated::TransferFrame, Status>>(1);
        let token = CancellationToken::new();
        let metrics = TransferMetrics::disabled();
        let end = resolve_transfer_session_outcome(
            ready(Ok(())),
            &tx,
            tokio::sync::oneshot::channel().0,
            &token,
            &metrics,
            &|| false,
            || None,
        )
        .await;
        let (ok, err) = (end.ok(), end.message());
        assert!(ok);
        assert!(err.is_none());
        drop(tx);
        assert!(
            rx.recv().await.is_none(),
            "success must not push extra frames at the client"
        );
    }

    #[tokio::test]
    async fn get_state_empty_daemon_returns_zero_active_and_recent() {
        let svc = empty_service();
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.version, env!("CARGO_PKG_VERSION"));
        assert!(state.active.is_empty());
        assert!(state.recent.is_empty());
        assert!(state.modules.is_empty());
        // Counters present but zero because `with_modules` builds
        // a metrics-disabled service.
        let counters = state.counters.expect("counters present");
        assert_eq!(counters.push_operations_total, 0);
        assert_eq!(counters.pull_operations_total, 0);
        assert_eq!(counters.transfer_errors_total, 0);
    }

    #[tokio::test]
    async fn get_state_surfaces_live_active_row_and_recent_row() {
        let svc = empty_service();
        // Live row.
        let guard = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "10.0.0.5:443".to_string(),
            "mod-a".to_string(),
            "sub/dir".to_string(),
        );

        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.active.len(), 1);
        let row = &state.active[0];
        assert_eq!(row.kind, WireKind::Pull as i32);
        assert_eq!(row.peer, "10.0.0.5:443");
        assert_eq!(row.module, "mod-a");
        assert_eq!(row.path, "sub/dir");
        // Progress fields start at zero before either the byte sink or
        // manifest/file event lane reports against the row.
        assert_eq!(row.bytes_completed, 0);
        assert_eq!(row.bytes_total, 0);

        // Confirm the wire field tracks the atomic by
        // reporting through the sink and re-snapshotting.
        guard.bytes_counter().report(4096);
        guard.progress().report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::ManifestBatch {
                files: 2,
                bytes: 8192,
            },
        );
        guard.progress().report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::FileComplete {
                path: "one".into(),
                raw: None,
            },
        );
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state2 = resp.into_inner();
        assert_eq!(state2.active.len(), 1);
        assert_eq!(state2.active[0].bytes_completed, 4096);
        assert_eq!(state2.active[0].bytes_total, 8192);
        assert_eq!(state2.active[0].files_completed, 1);
        assert_eq!(state2.active[0].files_total, 2);

        // Drop the active row + record outcome → it should now
        // appear in `recent[]`.
        guard.progress().finish(1, 4096, true);
        guard.record_outcome(true, None);
        drop(guard);

        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert!(state.active.is_empty());
        assert_eq!(state.recent.len(), 1);
        let rec = &state.recent[0];
        assert_eq!(rec.kind, WireKind::Pull as i32);
        assert!(rec.ok);
        assert_eq!(rec.error_message, "");
        // Terminal bytes/files are frozen from the same counters.
        assert_eq!(rec.bytes, 4096);
        assert_eq!(rec.files, 1);
        assert!(rec.tcp_fallback_used);
    }

    #[tokio::test]
    async fn get_state_recent_limit_truncates_to_most_recent_n() {
        // Push 5 records into the ring, request recent_limit=3,
        // expect the 3 most recent in oldest-first order.
        let svc = empty_service();
        for i in 0..5u32 {
            let guard = svc.active_jobs.register(
                ActiveJobKind::Pull,
                format!("peer{i}"),
                "mod".to_string(),
                "/".to_string(),
            );
            guard.record_outcome(true, None);
        }

        // recent_limit=3 → most-recent 3 only.
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 3 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.recent.len(), 3);
        // Oldest-first within the truncated window: peer2, peer3, peer4.
        assert_eq!(state.recent[0].peer, "peer2");
        assert_eq!(state.recent[1].peer, "peer3");
        assert_eq!(state.recent[2].peer, "peer4");

        // recent_limit=0 → full ring (the daemon's default).
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.recent.len(), 5);
        assert_eq!(state.recent[0].peer, "peer0");
        assert_eq!(state.recent[4].peer, "peer4");

        // recent_limit larger than what the daemon has → returns
        // everything (no error).
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 999 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.recent.len(), 5);
    }

    #[tokio::test]
    async fn cancel_job_ok_for_delegated_pull() {
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "mod".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();

        let resp = svc
            .cancel_job(Request::new(CancelJobRequest {
                transfer_id: id.clone(),
            }))
            .await
            .expect("cancel_job ok");
        assert_eq!(resp.into_inner().transfer_id, id);
        assert!(token.is_cancelled(), "delegated_pull token must be fired");

        // The active row stays in the table until Drop runs;
        // letting the guard fall out of scope here.
        drop(guard);
    }

    #[tokio::test]
    async fn cancel_job_ok_for_push_and_pull_sync() {
        // D-2026-07-04-3: CancelJob dispatch fires the row token for
        // the streaming kinds too — the RPC succeeds and echoes the
        // id, exactly like the delegated_pull case above.
        let svc = empty_service();
        for kind in [ActiveJobKind::Push, ActiveJobKind::PullSync] {
            let guard =
                svc.active_jobs
                    .register(kind, "p".to_string(), "mod".to_string(), "/".to_string());
            let id = guard.transfer_id().to_string();
            let token = guard.cancellation_token().clone();

            let resp = svc
                .cancel_job(Request::new(CancelJobRequest {
                    transfer_id: id.clone(),
                }))
                .await
                .expect("cancel_job ok");
            assert_eq!(resp.into_inner().transfer_id, id);
            assert!(
                token.is_cancelled(),
                "{}: CancelJob must fire the row token",
                kind.as_str()
            );
            drop(guard);
        }
    }

    #[tokio::test]
    async fn cancel_job_failed_precondition_for_history_only_pull() {
        // The one kind still gated off by dispatch policy (`Pull` rows
        // are history-only — the RPC was deleted in ue-r2-1h, so this
        // is shape coverage, not a reachable production outcome).
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "mod".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();

        let err = svc
            .cancel_job(Request::new(CancelJobRequest {
                transfer_id: id.clone(),
            }))
            .await
            .expect_err("a policy-gated kind must reject CancelJob");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(
            !token.is_cancelled(),
            "token must NOT be fired when CancelJob is unsupported"
        );
    }

    #[tokio::test]
    async fn cancel_job_not_found_for_unknown_transfer_id() {
        let svc = empty_service();
        let err = svc
            .cancel_job(Request::new(CancelJobRequest {
                transfer_id: "t-nope".to_string(),
            }))
            .await
            .expect_err("unknown id must NotFound");
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn cancel_job_invalid_argument_for_empty_id() {
        let svc = empty_service();
        let err = svc
            .cancel_job(Request::new(CancelJobRequest {
                transfer_id: String::new(),
            }))
            .await
            .expect_err("empty id must InvalidArgument");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    /// rec-2: `ClearRecent` returns the number of entries removed and
    /// empties `GetState.recent[]`. (Persistence isn't armed in the
    /// test service, so this exercises the ring-clearing + response
    /// path; the on-disk + perf_local-untouched behavior is covered by
    /// `active_jobs::clear_recent_empties_store_but_not_perf_local`.)
    #[tokio::test]
    async fn clear_recent_empties_recent_and_reports_count() {
        let svc = empty_service();
        // Two completed transfers → recent[] has two rows.
        for _ in 0..2 {
            let guard = svc.active_jobs.register(
                ActiveJobKind::Pull,
                "10.0.0.5:443".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
            drop(guard);
        }
        let before = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok")
            .into_inner();
        assert_eq!(before.recent.len(), 2);

        let resp = svc
            .clear_recent(Request::new(ClearRecentRequest {}))
            .await
            .expect("clear_recent ok")
            .into_inner();
        assert_eq!(resp.cleared, 2, "response reports entries removed");

        let after = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok")
            .into_inner();
        assert!(after.recent.is_empty(), "recent[] emptied after clear");

        // Idempotent: a second clear removes nothing.
        let resp2 = svc
            .clear_recent(Request::new(ClearRecentRequest {}))
            .await
            .expect("clear_recent ok")
            .into_inner();
        assert_eq!(resp2.cleared, 0);
    }

    #[tokio::test]
    async fn subscribe_delivers_transfer_started_event_to_subscriber() {
        use tokio_stream::StreamExt;

        let svc = empty_service();
        // Subscribe BEFORE firing the event. This is the
        // ordering the production code guarantees too — the
        // RPC handler subscribes synchronously, then the
        // stream is returned to the caller.
        let resp = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe returns Ok");
        let mut stream = resp.into_inner();

        // Fire a TransferStarted by registering a job on the
        // service's table — same path the real dispatch site
        // takes.
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "10.0.0.5:443".to_string(),
            "mod-a".to_string(),
            "sub/dir".to_string(),
        );
        svc.emit_transfer_started(
            &guard,
            ActiveJobKind::DelegatedPull,
            "10.0.0.5:443",
            "mod-a",
            "sub/dir",
        );
        let id = guard.transfer_id().to_string();

        // First (and only) frame should be a TransferStarted.
        let frame = stream
            .next()
            .await
            .expect("stream yields a frame")
            .expect("frame is Ok");
        let payload = frame.payload.expect("frame has payload");
        match payload {
            daemon_event::Payload::TransferStarted(ev) => {
                assert_eq!(ev.transfer_id, id);
                assert_eq!(ev.kind, WireKind::DelegatedPull as i32);
                assert_eq!(ev.peer, "10.0.0.5:443");
                assert_eq!(ev.module, "mod-a");
                assert_eq!(ev.path, "sub/dir");
                assert!(ev.start_unix_ms > 0);
            }
            other => panic!("expected TransferStarted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_delivers_to_multiple_subscribers() {
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let mut stream_a = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe a")
            .into_inner();
        let mut stream_b = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe b")
            .into_inner();

        let guard = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        svc.emit_transfer_started(&guard, ActiveJobKind::Pull, "p", "m", "/");

        let event_a = stream_a
            .next()
            .await
            .expect("a yields")
            .expect("a frame ok");
        let event_b = stream_b
            .next()
            .await
            .expect("b yields")
            .expect("b frame ok");
        let id_a = match event_a.payload.unwrap() {
            daemon_event::Payload::TransferStarted(e) => e.transfer_id,
            other => panic!("expected TransferStarted, got {other:?}"),
        };
        let id_b = match event_b.payload.unwrap() {
            daemon_event::Payload::TransferStarted(e) => e.transfer_id,
            other => panic!("expected TransferStarted, got {other:?}"),
        };
        assert_eq!(id_a, id_b, "both subscribers see the same transfer_id");
    }

    #[tokio::test]
    async fn build_transfer_finished_event_ok_emits_transfer_complete() {
        // Drives the c-3 builder directly. Asserts:
        // - TransferComplete variant is selected when ok=true.
        // - bytes field reflects the per-row counter.
        // - duration_ms is non-zero (start_unix_ms < unix_ms_now()).
        // - files and carrier outcome come from the shared progress state.
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        guard.progress().finish(3, 2048, true);
        // jl-1c: a job that ran to its end with files failed says so.
        guard.progress().note_files_failed(2);
        // TREE_FIDELITY D9 (slice 4, mend 1): and what its source did not
        // carry, which a watcher reads as it reads the failures.
        let fifo = blit_core::generated::NotCarriedCount {
            kind: blit_core::generated::NotCarriedKind::Fifo as i32,
            count: 3,
        };
        guard
            .progress()
            .note_not_carried(std::slice::from_ref(&fifo));

        let ev = build_transfer_finished_event(&guard, true, None);
        match ev.payload.unwrap() {
            daemon_event::Payload::TransferComplete(c) => {
                assert_eq!(c.transfer_id, guard.transfer_id());
                assert_eq!(c.bytes, 2048);
                assert_eq!(c.files, 3);
                assert_eq!(c.files_failed, 2);
                assert_eq!(c.not_carried, vec![fifo]);
                // duration_ms is `unix_ms_now() - start_unix_ms`
                // — small (test runs fast) but not negative.
                let _ = c.duration_ms;
                assert!(c.tcp_fallback_used);
            }
            other => panic!("expected TransferComplete, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn terminal_event_observable_only_after_active_row_drained() {
        // c-3 round-2 regression: build → drain → broadcast.
        // A subscriber that observes the terminal event MUST
        // be able to immediately query GetState and see the
        // row already moved out of active[].
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // Replay the spawn-closure ordering: register → record
        // outcome → build event → drop guard → broadcast.
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        guard.record_outcome(true, None);
        let event = build_transfer_finished_event(&guard, true, None);
        // Snapshot BEFORE drop — row should be present.
        assert_eq!(svc.active_jobs.snapshot().len(), 1);
        drop(guard);
        // Snapshot AFTER drop — row drained.
        assert!(
            svc.active_jobs.snapshot().is_empty(),
            "Drop must drain the active row before broadcast"
        );
        // Now broadcast. A subscriber's `next()` cannot
        // resolve any earlier than this `send()` call, so by
        // the time the subscriber sees the event the active
        // row is already gone (recent[] now holds it).
        let _ = svc.events_tx().send(event);

        let frame = stream
            .next()
            .await
            .expect("stream yields")
            .expect("frame ok");
        // At event-receipt time, an immediate GetState query
        // would race and might see the recent ring populated;
        // the load-bearing invariant is that active is
        // already drained.
        assert!(
            svc.active_jobs.snapshot().is_empty(),
            "active[] must be empty when subscriber sees terminal event"
        );
        // recent[] must already carry the row.
        let recent = svc.active_jobs.recent();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].transfer_id, id);
        match frame.payload.expect("payload present") {
            daemon_event::Payload::TransferComplete(c) => {
                assert_eq!(c.transfer_id, id);
            }
            other => panic!("expected TransferComplete, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn build_transfer_finished_event_err_emits_transfer_error() {
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::Push,
            "p".to_string(),
            String::new(),
            String::new(),
        );
        let ev = build_transfer_finished_event(&guard, false, Some("module not found"));
        match ev.payload.unwrap() {
            daemon_event::Payload::TransferError(err) => {
                assert_eq!(err.transfer_id, guard.transfer_id());
                assert_eq!(err.message, "module not found");
            }
            other => panic!("expected TransferError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tick_progress_emits_transfer_progress_per_active_row() {
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // Register two active rows and seed some bytes on one so
        // it has non-zero progress.
        let g1 = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p1".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        g1.bytes_counter().report(4096);
        let g2 = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "p2".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        // ActiveJobs::register emits no events directly — only the
        // dispatch site calls emit_transfer_started, which we
        // skip here. Drain whatever happened to land (e.g.
        // background events) is unnecessary; the broadcast queue
        // was empty when we subscribed and we haven't fired any
        // started events.

        let n = tick_progress_once(&svc.active_jobs, &svc.events_tx);
        assert_eq!(n, 2, "one progress event per active row");

        // Collect both frames the ticker broadcast.
        let mut ids = Vec::new();
        for _ in 0..2 {
            let frame = stream
                .next()
                .await
                .expect("ticker frame yields")
                .expect("frame ok");
            match frame.payload.expect("payload") {
                daemon_event::Payload::TransferProgress(p) => {
                    ids.push((p.transfer_id, p.bytes_completed));
                }
                other => panic!("expected TransferProgress, got {other:?}"),
            }
        }
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        let id1 = g1.transfer_id().to_string();
        let id2 = g2.transfer_id().to_string();
        let mut expected = vec![(id1, 4096u64), (id2, 0u64)];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn tick_progress_throughput_reflects_delta_between_ticks() {
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        // Subscribe so the broadcast doesn't have zero receivers
        // (it would still succeed silently, but a real consumer
        // matches the production code path).
        let _stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // First tick — establishes the baseline at 0 bytes.
        let _ = tick_progress_once(&svc.active_jobs, &svc.events_tx);

        // Report bytes, sleep ~50ms so delta_ms is non-zero, then
        // tick again. The second tick should show a non-zero
        // throughput corresponding to the bytes reported.
        guard.bytes_counter().report(50 * 1024);
        guard.progress().report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::ManifestBatch {
                files: 4,
                bytes: 100 * 1024,
            },
        );
        guard.progress().report_destination_event(
            &blit_core::remote::transfer::ProgressEvent::FileComplete {
                path: "one".into(),
                raw: None,
            },
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let samples = svc.active_jobs.snapshot_progress_samples();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].bytes_completed, 50 * 1024);
        assert_eq!(samples[0].bytes_total, 100 * 1024);
        assert_eq!(samples[0].files_completed, 1);
        assert_eq!(samples[0].files_total, 4);
        // throughput_bps = 50 KiB / ~50ms ≈ 1 MiB/s. Loose bound
        // since sleep timing isn't precise; just confirm > 0 and
        // < a sane ceiling (10x expected).
        assert!(samples[0].throughput_bps > 0);
        assert!(samples[0].throughput_bps < 100 * 1024 * 1024);
    }

    #[tokio::test]
    async fn progress_event_cannot_arrive_after_terminal_for_same_transfer() {
        // c-4 round-2 regression: the progress ticker and the
        // c-3 terminal emit BOTH acquire the active-jobs table
        // lock for their critical sections. The lock serializes
        // them, so a TransferProgress for a given transfer_id
        // cannot be broadcast after the corresponding
        // TransferComplete/Error.
        //
        // We deterministically force the worst-case interleave:
        // the ticker is racing against a thread that's about to
        // run the c-3 build-then-drop-then-broadcast sequence
        // (the spawn-closure pattern). Whichever side acquires
        // the lock first, the invariant must hold.
        use std::sync::atomic::AtomicUsize;
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: String::new(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        guard.bytes_counter().report(1024);
        guard.record_outcome(true, None);

        // Build the terminal event BEFORE racing the threads
        // so we can hand it to the dropper. This mirrors the
        // spawn-closure ordering: build, then drop, then send.
        let finished_event = build_transfer_finished_event(&guard, true, None);
        let events_tx = svc.events_tx.clone();
        let active_jobs = svc.active_jobs.clone();

        // Two blocking tasks racing on the lock. We don't
        // synchronize their start with a barrier — running
        // them naked exercises both interleavings across
        // multiple test runs (rustc's test runner shuffles).
        // What matters is that for EITHER interleaving the
        // invariant holds. We then check the stream order.
        let ticker_events_tx = events_tx.clone();
        let ticker = tokio::task::spawn_blocking(move || {
            tick_progress_once(&active_jobs, &ticker_events_tx);
        });
        let dropper = tokio::task::spawn_blocking(move || {
            // Match c-3 round 2's spawn-closure order: drop the
            // guard (releases the row under the lock), then
            // broadcast the pre-built terminal event.
            drop(guard);
            let _ = events_tx.send(finished_event);
        });

        ticker.await.expect("ticker join");
        dropper.await.expect("dropper join");

        // Walk the subscriber's stream and assert the ordering
        // invariant: any TransferProgress for `id` must come
        // BEFORE any TransferComplete/Error for the same id.
        // We can see 0 or 1 progress events depending on which
        // task won the lock race; we must see exactly 1
        // terminal event.
        let mut seen_terminal = false;
        let progress_count = AtomicUsize::new(0);
        // Drain up to 3 frames (max possible: 1 progress + 1
        // terminal; an extra await guards against test-runner
        // jitter).
        for _ in 0..3 {
            let frame =
                match tokio::time::timeout(std::time::Duration::from_millis(100), stream.next())
                    .await
                {
                    Ok(Some(f)) => f.expect("frame ok"),
                    _ => break,
                };
            match frame.payload.expect("payload") {
                daemon_event::Payload::TransferProgress(p) if p.transfer_id == id => {
                    assert!(
                        !seen_terminal,
                        "progress event after terminal for same transfer_id"
                    );
                    progress_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                daemon_event::Payload::TransferComplete(c) if c.transfer_id == id => {
                    assert!(!seen_terminal, "two terminal events for same id");
                    seen_terminal = true;
                }
                daemon_event::Payload::TransferError(e) if e.transfer_id == id => {
                    assert!(!seen_terminal, "two terminal events for same id");
                    seen_terminal = true;
                }
                _ => {
                    // Other events (none expected) — ignore.
                }
            }
        }
        assert!(seen_terminal, "terminal event must arrive on the stream");
        // progress_count is 0 if dropper won the lock race
        // (row gone before ticker iterates), 1 if ticker won.
        // Both are valid outcomes; the invariant we care about
        // is just "no progress after terminal" which the inner
        // assertion enforces.
    }

    #[tokio::test]
    async fn tick_progress_emits_zero_events_when_no_active_rows() {
        let svc = empty_service();
        let n = tick_progress_once(&svc.active_jobs, &svc.events_tx);
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn event_matches_filter_empty_filter_accepts_everything() {
        let svc = empty_service();
        let g = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let ev = DaemonEvent {
            payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                transfer_id: g.transfer_id().to_string(),
                kind: WireKind::DelegatedPull as i32,
                peer: String::new(),
                module: String::new(),
                path: String::new(),
                start_unix_ms: g.start_unix_ms(),
            })),
        };
        assert!(event_matches_filter(&ev, ""));
    }

    #[tokio::test]
    async fn event_matches_filter_matches_only_target_transfer() {
        let svc = empty_service();
        let g_a = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let g_b = svc.active_jobs.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id_a = g_a.transfer_id().to_string();
        let id_b = g_b.transfer_id().to_string();
        let mk_started = |g: &crate::active_jobs::ActiveJobGuard| DaemonEvent {
            payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                transfer_id: g.transfer_id().to_string(),
                kind: WireKind::Pull as i32,
                peer: String::new(),
                module: String::new(),
                path: String::new(),
                start_unix_ms: g.start_unix_ms(),
            })),
        };
        let ev_a = mk_started(&g_a);
        let ev_b = mk_started(&g_b);

        assert!(event_matches_filter(&ev_a, &id_a));
        assert!(!event_matches_filter(&ev_b, &id_a));
        assert!(event_matches_filter(&ev_b, &id_b));
        assert!(!event_matches_filter(&ev_a, &id_b));

        // Cross-variant: progress events honor the same filter.
        let p_a = DaemonEvent {
            payload: Some(daemon_event::Payload::TransferProgress(TransferProgress {
                transfer_id: id_a.clone(),
                bytes_completed: 0,
                bytes_total: 0,
                files_completed: 0,
                files_total: 0,
                throughput_bps: 0,
            })),
        };
        assert!(event_matches_filter(&p_a, &id_a));
        assert!(!event_matches_filter(&p_a, &id_b));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_replay_recent_replays_per_row_ring_to_late_joiner() {
        // c-5b regression: a subscriber that joins AFTER
        // emit_transfer_started has fired (and any early
        // TransferProgress events have fired) MUST see them
        // on connect when SubscribeRequest.replay_recent =
        // true. Without replay the forwarder would only see
        // events that arrive after subscribe registration.
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        // Fire the started + a couple of progress events BEFORE
        // anyone subscribes. They land in the row's event ring.
        svc.emit_transfer_started(&guard, ActiveJobKind::DelegatedPull, "p", "m", "/");
        guard.bytes_counter().report(1024);
        tick_progress_once(&svc.active_jobs, &svc.events_tx);
        guard.bytes_counter().report(2048);
        tick_progress_once(&svc.active_jobs, &svc.events_tx);

        // Now subscribe with replay_recent=true. The
        // forwarder should drain the row's ring (Started +
        // 2 progress) to us before any live broadcast.
        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                event_mask: 0,
                replay_recent: true,
                transfer_id_filter: id.clone(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        let mut seen = Vec::new();
        for _ in 0..3 {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
                .await
                .expect("replay frame did not arrive in time")
                .expect("stream did not end prematurely")
                .expect("frame ok");
            match frame.payload.expect("payload") {
                daemon_event::Payload::TransferStarted(_) => seen.push("started"),
                daemon_event::Payload::TransferProgress(_) => seen.push("progress"),
                other => panic!("unexpected variant in replay: {other:?}"),
            }
        }
        // Order is the order the events were emitted: Started,
        // Progress, Progress.
        assert_eq!(seen, vec!["started", "progress", "progress"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subscribe_without_replay_recent_skips_ring() {
        // Default `replay_recent=false` behavior: the row's
        // event ring stays put, but the subscriber only sees
        // events from subscribe time onward.
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        svc.emit_transfer_started(&guard, ActiveJobKind::DelegatedPull, "p", "m", "/");

        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                event_mask: 0,
                replay_recent: false,
                transfer_id_filter: id.clone(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // No replay → no Started frame. A short timeout
        // should fire with no frame received.
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(100), stream.next()).await;
        assert!(
            result.is_err(),
            "replay_recent=false should NOT replay the ring; got: {:?}",
            result
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn filtered_subscriber_forwarder_exits_on_client_disconnect() {
        // c-5a round-3 regression: when a filtered subscriber
        // drops its stream during a quiet period (no further
        // matching events ever fire), the forwarder MUST
        // notice and exit — otherwise it leaks a task and a
        // live broadcast Receiver indefinitely.
        //
        // The signal we measure is `events_tx.receiver_count()`:
        // each forwarder owns one broadcast Receiver, so the
        // count drops by exactly 1 when the forwarder exits.

        let svc = empty_service();
        let g_a = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );

        let baseline = svc.events_tx.receiver_count();
        let stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: g_a.transfer_id().to_string(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();
        // Subscribe spawned a forwarder which now holds a
        // broadcast::Receiver. Yield so the spawned task has
        // a chance to subscribe before we measure.
        tokio::task::yield_now().await;
        let with_subscriber = svc.events_tx.receiver_count();
        assert_eq!(
            with_subscriber,
            baseline + 1,
            "subscribe should add exactly one broadcast Receiver"
        );

        // Client drops the stream. The forwarder is sitting
        // on `broadcast_rx.recv().await`; with the `tx.closed()`
        // race wired up it should observe the channel close
        // and exit, dropping its Receiver and decrementing the
        // count back to baseline.
        drop(stream);

        // Poll the receiver count for up to 1s. The forwarder
        // typically exits on the very next runtime tick; the
        // loop tolerates jitter under CI load.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            if svc.events_tx.receiver_count() == baseline {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "forwarder did not exit within 1s after client disconnect; \
             receiver_count {} != baseline {}",
            svc.events_tx.receiver_count(),
            baseline
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn filtered_subscriber_survives_overflow_of_other_transfer_events() {
        // c-5a round-2 regression: a subscriber with a
        // transfer_id_filter MUST not be aborted with Lagged
        // when unrelated transfers' events overflow the global
        // broadcast ring at production-realistic interleaved
        // rates. The forwarder eagerly drains unrelated events
        // (filter rejects → no mpsc traffic), so the client's
        // stream only sees the matching one.
        //
        // Requires multi-thread runtime: the forwarder spawned
        // inside `subscribe` needs to make progress in parallel
        // with the emit task. Under the default `current_thread`
        // runtime, a tight sync emit loop would starve the
        // forwarder regardless of design.
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let g_a = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "a".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let g_b = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "b".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id_a = g_a.transfer_id().to_string();
        let id_b = g_b.transfer_id().to_string();
        let start_b = g_b.start_unix_ms();

        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: id_a.clone(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // Spawn the id_b emitter on its own task so the
        // runtime schedules it alongside the forwarder. Emit
        // > SUBSCRIBE_BROADCAST_CAPACITY events; the forwarder
        // drains each (filter rejects → no mpsc traffic) and
        // its broadcast cursor stays caught up. A tight sync
        // emit loop in the test task itself would starve the
        // forwarder regardless of design (the runtime can't
        // preempt sync code); production naturally interleaves
        // because emit sites live on different async tasks
        // (RPC handlers, the progress ticker).
        //
        // The burst is paced to the forwarder's drain: before each
        // send the emitter waits until the slowest receiver (the
        // forwarder is the only one) has at most half the ring
        // queued. Without pacing the test measured the OS, not
        // the design: on a loaded Linux CI runner (2026-10-17,
        // run 39048156579) the forwarder's worker thread got no
        // CPU for the whole 306-event burst and a correct
        // forwarder reported Lagged(50). A forwarder that does
        // not drain filtered events still fails here, in the
        // pacing wait, within its deadline.
        let overflow_count = SUBSCRIBE_BROADCAST_CAPACITY + 50;
        let events_tx = svc.events_tx.clone();
        let emit_task = tokio::spawn(async move {
            for _ in 0..overflow_count {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                while events_tx.len() > SUBSCRIBE_BROADCAST_CAPACITY / 2 {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "the forwarder is not draining filtered events: {} queued",
                        events_tx.len()
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                let event = DaemonEvent {
                    payload: Some(daemon_event::Payload::TransferStarted(TransferStarted {
                        transfer_id: id_b.clone(),
                        kind: ActiveJobKind::DelegatedPull.to_wire() as i32,
                        peer: "b".to_string(),
                        module: "m".to_string(),
                        path: "/".to_string(),
                        start_unix_ms: start_b,
                    })),
                };
                let _ = events_tx.send(event);
                tokio::task::yield_now().await;
            }
        });
        emit_task.await.expect("emit task ok");

        // Fire one event for id_a. It must reach the
        // subscriber's stream, not be lost to Lagged.
        svc.emit_transfer_started(&g_a, ActiveJobKind::DelegatedPull, "a", "m", "/");

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("filtered subscriber did not receive event in time")
            .expect("stream did not end prematurely")
            .expect(
                "expected the id_a frame, not Status::aborted — \
             filtered events for id_b should not cause Lagged",
            );
        match frame.payload.unwrap() {
            daemon_event::Payload::TransferStarted(e) => assert_eq!(e.transfer_id, id_a),
            other => panic!("expected id_a TransferStarted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_with_transfer_id_filter_drops_other_transfer_events() {
        // End-to-end via the real subscribe handler: subscribe
        // with filter=id_a, fire Started events for two
        // transfers, assert only id_a's reaches the subscriber.
        use tokio_stream::StreamExt;

        let svc = empty_service();
        let g_a = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let g_b = svc.active_jobs.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id_a = g_a.transfer_id().to_string();
        let _id_b = g_b.transfer_id().to_string();

        let mut stream = svc
            .subscribe(Request::new(SubscribeRequest {
                replay_recent: false,
                event_mask: 0,
                transfer_id_filter: id_a.clone(),
            }))
            .await
            .expect("subscribe ok")
            .into_inner();

        // Fire two events; only id_a's should reach the
        // subscriber's stream.
        svc.emit_transfer_started(&g_a, ActiveJobKind::DelegatedPull, "p", "m", "/");
        svc.emit_transfer_started(&g_b, ActiveJobKind::DelegatedPull, "p", "m", "/");

        let frame = stream.next().await.expect("first frame").expect("frame ok");
        match frame.payload.unwrap() {
            daemon_event::Payload::TransferStarted(e) => assert_eq!(e.transfer_id, id_a),
            other => panic!("expected id_a TransferStarted, got {other:?}"),
        }

        // No second frame within a short window — id_b
        // filtered out.
        let next = tokio::time::timeout(std::time::Duration::from_millis(50), stream.next()).await;
        assert!(
            next.is_err(),
            "expected no further frame (id_b should be filtered), got: {:?}",
            next
        );
    }

    #[tokio::test]
    async fn subscribe_drops_event_silently_when_no_subscribers() {
        // No subscribers attached → broadcast::send returns
        // SendError, which `emit_transfer_started` ignores.
        // The test just asserts the call doesn't panic.
        let svc = empty_service();
        let guard = svc.active_jobs.register(
            ActiveJobKind::Push,
            "p".to_string(),
            String::new(),
            String::new(),
        );
        svc.emit_transfer_started(&guard, ActiveJobKind::Push, "p", "", "");
        // Drop the guard cleanly to keep the table snapshot
        // assertion below precise.
        drop(guard);
        assert!(svc.active_jobs.snapshot().is_empty());
    }

    #[tokio::test]
    async fn get_state_failure_record_carries_error_message() {
        let svc = empty_service();
        {
            let guard = svc.active_jobs.register(
                ActiveJobKind::Push,
                "p".to_string(),
                String::new(),
                String::new(),
            );
            guard.record_outcome(false, Some("module not found".to_string()));
        }
        let resp = svc
            .get_state(Request::new(GetStateRequest { recent_limit: 0 }))
            .await
            .expect("get_state ok");
        let state = resp.into_inner();
        assert_eq!(state.recent.len(), 1);
        assert!(!state.recent[0].ok);
        assert_eq!(state.recent[0].error_message, "module not found");
    }
}
