//! Session-side TCP data-plane orchestration (otp-4b).
//!
//! The unified session reuses blit-core's data-plane byte plumbing —
//! [`DataPlaneSession`] record framing, [`execute_receive_pipeline`],
//! [`execute_sink_pipeline_streaming`], [`dial_data_plane`] — but owns
//! its OWN choreography here. The per-direction drivers (the old
//! daemon push service loop and `remote::push::client` send driver)
//! were deleted at cutover (otp-10c-2); this file is the one
//! choreography.
//!
//! Two orthogonal axes (otp-5b): the **connection role** — the RESPONDER
//! binds+accepts, the INITIATOR dials (NAT reality) — and the **byte
//! role** — the SOURCE sends, the DESTINATION receives. otp-4b wired the
//! push pair (DESTINATION responder accepts+receives; SOURCE initiator
//! dials+sends); otp-5b adds the pull pair (SOURCE responder accepts+
//! sends via [`accept_source_data_plane`]; DESTINATION initiator dials+
//! receives via [`dial_destination_data_plane`]). The byte machinery is
//! shared — send is `DataPlaneSession`/`DataPlaneSink`/the elastic
//! pipeline, receive is `execute_receive_pipeline` — only socket
//! acquisition differs per byte role.
//!
//! Every TCP SOURCE starts at the same conservative floor clamped by the
//! DESTINATION's advertised receiver ceiling. One [`TransferDial`], one
//! probe registry, and one telemetry tuner then propose one-step ADD or
//! REMOVE epochs. The control records and membership settlement are
//! identical in both layouts; only the transport action flips (the
//! connection initiator dials and the responder accepts). Workload shape
//! selects payload strategy, never a worker target.

use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use eyre::Result;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::buffer::BufferPool;
#[cfg(test)]
use crate::dial::{blocked_ratio, DialSampleInput};
use crate::dial::{
    receiver_initial_streams, receiver_stream_ceiling, spawn_dial_tuner_with_resize,
    DialObservationEvent, DialObserver, ResizeProposal, TransferDial,
};
use crate::entry_name::EntryName;
use crate::generated::{
    session_error::Code, CapacityProfile, DataPlaneGrant, DataPlaneResizeOp, FileHeader,
};
use crate::remote::transfer::payload::{PreparedPayload, TransferPayload};
use crate::remote::transfer::pipeline::execute_receive_pipeline_with_phase;
use crate::remote::transfer::session_phase::{BoundSessionPhaseTrace, SessionPhaseFields};
use crate::remote::transfer::sink::{DataPlaneSink, SinkOutcome, TransferSink};
use crate::remote::transfer::small_file_probe::{BoundSmallFileProbe, SmallFileCarrier};
use crate::remote::transfer::socket::{
    configure_data_socket, dial_data_plane, DATA_PLANE_ACCEPT_TIMEOUT, DATA_PLANE_TOKEN_TIMEOUT,
};
use crate::remote::transfer::source::TransferSource;
use crate::remote::transfer::stall_guard::{RecordInFlight, SessionOwed, StallGuard};
use crate::remote::transfer::{
    execute_sink_pipeline_elastic, generate_sub_token, AbortOnDrop, DataPlaneSession,
    ElasticPipelineControl, ElasticPipelineOutcome, FaultedPath, LiveProbe, MembershipOutcome,
    RemoteTransferProgress, SharedStreamProbes, SinkMember, StreamId, StreamProbe,
    StreamProbeRegistry, SUB_TOKEN_LEN,
};

use super::need_ledger::{Lane, NeedLedger, SharedNeedLedger};
use super::{SessionFault, SourceInstruments};
use crate::remote::transfer::sink::RecordWriter;

/// D-2026-11-27-1: what every receive worker's stall guard counts
/// against — the session's account of owed bytes, published by its need
/// ledger — and the limit it counts to.
#[derive(Clone)]
pub(super) struct ReceiveStall {
    pub(super) owed: SessionOwed,
    /// [`TRANSFER_STALL_TIMEOUT`](crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT);
    /// in-crate tests shorten it to cross it without wall-clock waits.
    pub(super) limit: std::time::Duration,
}

/// otp-7b: the resume half of the data-plane receive contract — present
/// only when the session negotiated resume. The grants themselves live
/// in the shared [`NeedLedger`] (contract v7); `resumed` is the
/// destination's `files_resumed` counter, incremented here because the
/// control loop never sees data-plane block records.
pub(super) struct ResumeRecv {
    pub(super) resumed: Arc<AtomicU64>,
}

/// cr-r49-3: one end's knowledge that a worker of its data plane has
/// failed — a receive worker (its socket given up at the stall limit, a
/// record it refused, a write it could not make), the responder's accept
/// loop, or the SOURCE's send pipeline. Every wait the session makes is
/// raced against it (`worker_failure` in the session driver), so a
/// worker's failure ends the session wherever it is waiting: for a control
/// frame, in a control send the peer is not reading, in the settlement of a
/// resize, in a long step of its own. It says only THAT a worker failed;
/// the failure itself is the plane's to give (`DestRecvPlane::failed`,
/// `SourceDataPlane::stopped_error`). Cheap to clone, and independent of
/// the plane's borrow, so a wait that holds the plane can still be cut
/// short.
#[derive(Clone)]
pub(super) struct WorkerFailed(watch::Receiver<bool>);

impl WorkerFailed {
    /// Resolves once a worker has failed; never while the plane runs, nor
    /// once it has ended without one failing. Cancel-safe.
    pub(super) async fn wait(&self) {
        let mut seen = self.0.clone();
        if seen.wait_for(|failed| *failed).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The DESTINATION's side of [`WorkerFailed`]: every receive worker and the
/// responder's accept loop hold one, and trip it when they fail — before
/// they return, so the session sees the failure no later than the plane
/// can give it.
#[derive(Clone)]
pub(super) struct WorkerTrip(Arc<watch::Sender<bool>>);

impl WorkerTrip {
    fn new() -> Self {
        Self(Arc::new(watch::channel(false).0))
    }

    fn trip(&self) {
        self.0.send_replace(true);
    }

    fn watch(&self) -> WorkerFailed {
        WorkerFailed(self.0.subscribe())
    }
}

/// Trips a [`WorkerTrip`] when the worker holding it unwinds from a panic
/// (a panic ends its task without returning an error to look at).
struct TripOnPanic(WorkerTrip);

impl Drop for TripOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.trip();
        }
    }
}

fn dp_fault(msg: impl Into<String>) -> eyre::Report {
    eyre::Report::new(SessionFault::refusal(Code::DataPlaneFailed, msg))
}

/// [`dp_fault`] for failures that stringify an underlying I/O-bearing
/// report (socket dials): carry the `io::ErrorKind` so the retry
/// classifier still sees a transient transport condition (review
/// otp-10a F5).
fn dp_fault_io(err: &eyre::Report, msg: impl Into<String>) -> eyre::Report {
    let fault = SessionFault::refusal(Code::DataPlaneFailed, msg).with_io_kind_from(err);
    let fault = match err.downcast_ref::<FaultedPath>() {
        Some(FaultedPath(path)) => fault.with_path(path.clone()),
        None => fault,
    };
    eyre::Report::new(fault)
}

pub(super) fn validate_epoch0_streams(
    granted: u32,
    receiver_capacity: Option<&CapacityProfile>,
) -> Result<usize> {
    let expected = receiver_initial_streams(receiver_capacity);
    if granted as usize != expected {
        return Err(eyre::Report::new(SessionFault::protocol_violation(
            format!(
                "data-plane grant initial_streams {granted}, expected receiver-bounded floor {expected}"
            ),
        )));
    }
    Ok(expected)
}

// ---------------------------------------------------------------------------
// Responder (DESTINATION) — bind, grant, accept, receive
// ---------------------------------------------------------------------------

/// A bound data-plane listener plus the credentials the responder
/// advertises in its `SessionAccept`. Held by the responder driver
/// across the handshake so the accept loop can run after establish.
pub(super) struct ResponderDataPlane {
    listener: TcpListener,
    session_token: Vec<u8>,
    epoch0_sub_token: Vec<u8>,
    initial_streams: u32,
    ceiling: usize,
    port: u16,
}

/// The address a session's data-plane listener binds, given the local
/// address its control connection arrived on: that same IP, on a port
/// the system picks — so the data plane is reachable exactly where the
/// session already is, and never on an address the operator did not let
/// the daemon serve on. The initiator dials the host it reached the
/// control plane on plus the granted port, which lands here.
///
/// An IPv4 client reaching a dual-stack (`[::]`) control listener
/// arrives on an IPv4-mapped address (`::ffff:a.b.c.d`); the listener
/// binds the plain IPv4 address, which the client — dialing the same
/// IPv4 host — reaches, and which binds whatever the platform's
/// `IPV6_V6ONLY` default. An IPv6 address keeps its scope (a link-local
/// address cannot be bound without it).
///
/// `None` for the unspecified address: a responder never opens its data
/// plane on every address. An accepted connection's local address is
/// never unspecified, so only a caller passing one reaches this.
pub(super) fn data_plane_bind_addr(control_local: SocketAddr) -> Option<SocketAddr> {
    let bind = match control_local {
        SocketAddr::V4(v4) => SocketAddr::V4(SocketAddrV4::new(*v4.ip(), 0)),
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::V4(SocketAddrV4::new(v4, 0)),
            None => SocketAddr::V6(SocketAddrV6::new(*v6.ip(), 0, v6.flowinfo(), v6.scope_id())),
        },
    };
    (!bind.ip().is_unspecified()).then_some(bind)
}

/// Bind a data-plane listener on the address the session's control
/// connection arrived on ([`data_plane_bind_addr`]) and mint credentials
/// for the grant. Any failure (an unspecified address, bind, addr, RNG)
/// logs and returns `None` — the caller then issues a grant-less
/// `SessionAccept` and the session falls back to the in-stream carrier
/// (contract §Transport selection: a responder that cannot bind grants no
/// data plane).
pub(super) async fn prepare_responder_data_plane(
    control_local: SocketAddr,
    receiver_capacity: Option<&CapacityProfile>,
) -> Option<ResponderDataPlane> {
    let Some(bind) = data_plane_bind_addr(control_local) else {
        log::warn!(
            "session data plane not opened on the unspecified address {control_local}, \
             using in-stream carrier"
        );
        return None;
    };
    let listener = match TcpListener::bind(bind).await {
        Ok(listener) => listener,
        Err(err) => {
            log::warn!(
                "session data-plane bind on {bind} failed, using in-stream carrier: {err:#}"
            );
            return None;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            log::warn!("session data-plane local_addr failed, using in-stream carrier: {err:#}");
            return None;
        }
    };
    // Two independent 16-byte credentials (contract §Transport: a socket
    // opens with session_token ‖ epoch0_sub_token). `generate_sub_token`
    // is the fallible-RNG minter — a missing system RNG is an error, not
    // a weaker credential.
    let session_token = match generate_sub_token() {
        Ok(token) => token,
        Err(err) => {
            log::warn!("session data-plane token RNG failed, using in-stream carrier: {err:#}");
            return None;
        }
    };
    let epoch0_sub_token = match generate_sub_token() {
        Ok(token) => token,
        Err(err) => {
            log::warn!("session data-plane sub-token RNG failed, using in-stream carrier: {err:#}");
            return None;
        }
    };
    // Epoch 0 is the one conservative floor, bounded by the actual byte
    // receiver's advertised limit. It never depends on manifest shape.
    let ceiling = receiver_stream_ceiling(receiver_capacity);
    let initial_streams = receiver_initial_streams(receiver_capacity) as u32;
    Some(ResponderDataPlane {
        listener,
        session_token,
        epoch0_sub_token,
        initial_streams,
        ceiling,
        port,
    })
}

/// Aggregated destination-side receive result. Logical membership belongs to
/// the control-lane resize state; counting sockets opened is wrong after a
/// REMOVE.
pub(super) struct ReceiveTotals {
    pub(super) outcome: SinkOutcome,
}

/// Live handle to a running responder data plane. The control loop arms
/// resize credentials through [`Self::arm`] and joins the accept loop at
/// `SourceDone` via [`Self::finish`].
pub(super) struct ResponderDataPlaneRun {
    arm_tx: Option<mpsc::UnboundedSender<ResizeArm>>,
    shutdown: watch::Sender<bool>,
    task: Option<AbortOnDrop<Result<ReceiveTotals>>>,
    /// cr-r46-3: the accept loop's totals when [`Self::failed`] saw it end
    /// cleanly, kept for [`Self::finish`].
    ended: Option<Box<ReceiveTotals>>,
    /// cr-r49-3: tripped by every receive worker and by the accept loop
    /// when one fails.
    trip: WorkerTrip,
    /// The receiver's advertised `max_streams` — the control loop refuses
    /// a resize that would grow past it (defense in depth; the source's
    /// dial already clamps to the same ceiling).
    pub(super) ceiling: usize,
}

struct ResizeArm {
    epoch: u32,
    sub_token: Vec<u8>,
}

impl ResponderDataPlane {
    pub(super) fn session_token(&self) -> &[u8] {
        &self.session_token
    }

    /// Where the listener is bound — what a guard asserts directly.
    #[cfg(test)]
    pub(super) fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("bound listener address")
    }

    /// The `DataPlaneGrant` this responder advertises in `SessionAccept`.
    pub(super) fn grant(&self) -> DataPlaneGrant {
        DataPlaneGrant {
            tcp_port: self.port as u32,
            session_token: self.session_token.clone(),
            initial_streams: self.initial_streams,
            epoch0_sub_token: self.epoch0_sub_token.clone(),
        }
    }

    /// The receiver-bounded epoch-0 floor this responder granted. The
    /// control loop seeds its logical resize count from this exact value.
    pub(super) fn initial_streams(&self) -> u32 {
        self.initial_streams
    }

    /// Spawn the accept+receive loop and return a live handle. The loop
    /// accepts the epoch-0 socket(s) immediately, then accepts one more
    /// socket per armed resize credential until the control loop signals
    /// `SourceDone` (drops the arm sender) and every receive worker has
    /// drained its END. Runs concurrently with the control-stream diff
    /// loop; the DESTINATION is the scorer, so it returns the totals.
    /// `stall` is what every receive worker's stall guard counts against
    /// (D-2026-11-27-1).
    pub(super) fn spawn(
        self,
        sink: Arc<dyn TransferSink>,
        progress: Option<RemoteTransferProgress>,
        phase_trace: Option<BoundSessionPhaseTrace>,
        small_file_probe: Option<BoundSmallFileProbe>,
        stall: ReceiveStall,
    ) -> ResponderDataPlaneRun {
        let ceiling = self.ceiling;
        let (arm_tx, arm_rx) = mpsc::unbounded_channel::<ResizeArm>();
        let (shutdown, shutdown_rx) = watch::channel(false);
        let trip = WorkerTrip::new();
        let accept = self.accept_loop(
            sink,
            progress,
            phase_trace,
            small_file_probe,
            stall,
            trip.clone(),
            arm_rx,
            shutdown_rx,
        );
        let loop_trip = trip.clone();
        let task = AbortOnDrop::new(tokio::spawn(async move {
            // cr-r49-3: the accept loop's own failure (an accept that timed
            // out, a credential refused, a worker's failure it collected)
            // is the plane's failure too.
            let _on_panic = TripOnPanic(loop_trip.clone());
            let accepted = accept.await;
            if accepted.is_err() {
                loop_trip.trip();
            }
            accepted
        }));
        ResponderDataPlaneRun {
            arm_tx: Some(arm_tx),
            shutdown,
            task: Some(task),
            ended: None,
            trip,
            ceiling,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn accept_loop(
        self,
        sink: Arc<dyn TransferSink>,
        progress: Option<RemoteTransferProgress>,
        phase_trace: Option<BoundSessionPhaseTrace>,
        small_file_probe: Option<BoundSmallFileProbe>,
        stall: ReceiveStall,
        trip: WorkerTrip,
        arm_rx: mpsc::UnboundedReceiver<ResizeArm>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<ReceiveTotals> {
        // Epoch-0 socket credential: session_token ‖ epoch0_sub_token.
        let mut epoch0 = self.session_token.clone();
        epoch0.extend_from_slice(&self.epoch0_sub_token);

        let mut receives: JoinSet<Result<SinkOutcome>> = JoinSet::new();
        let mut total = SinkOutcome::default();
        // Accept the receiver-bounded epoch-0 floor first. cr-r49-3: each
        // accept races the workers already running, so one that fails ends
        // the plane now, not once the last first socket has come (or the
        // accept has timed out).
        for socket_id in 0..self.initial_streams {
            if let Some(trace) = &phase_trace {
                trace.event(
                    "socket_accept_begin",
                    SessionPhaseFields {
                        epoch: Some(0),
                        socket: Some(socket_id),
                        ..Default::default()
                    },
                );
            }
            let socket = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    abort_receive_workers(&mut receives).await;
                    return Err(dp_fault("data-plane receive aborted"));
                }
                error = a_receive_failed(&mut receives, &mut total) => {
                    abort_receive_workers(&mut receives).await;
                    return Err(error);
                }
                socket = accept_authenticated(&self.listener, &epoch0) => match socket {
                    Ok(socket) => socket,
                    Err(error) => {
                        abort_receive_workers(&mut receives).await;
                        return Err(error);
                    }
                },
            };
            if let Some(trace) = &phase_trace {
                trace.event(
                    "socket_accept_end",
                    SessionPhaseFields {
                        epoch: Some(0),
                        socket: Some(socket_id),
                        ..Default::default()
                    },
                );
            }
            spawn_receive(
                &mut receives,
                socket,
                &sink,
                progress.clone(),
                phase_trace.clone(),
                small_file_probe.clone(),
                stall.clone(),
                &trip,
                0,
                socket_id,
            );
        }

        // Resize ADDs: each arms a `session_token ‖ sub_token` credential
        // whose socket the SOURCE dials right after its ack. `no_more` is
        // set when the control loop drops the arm sender at `SourceDone`;
        // the loop then drains the last armed sockets and workers. Because
        // the SOURCE only dials a credential it was acked for (and a dial
        // failure faults the whole session, aborting this task via
        // AbortOnDrop), an armed slot is always consumed — no orphan hang.
        let mut armed: Vec<ResizeArm> = Vec::new();
        let mut arm_rx = Some(arm_rx);
        let mut no_more = false;
        loop {
            if no_more && armed.is_empty() && receives.is_empty() {
                break;
            }
            // A closed arm channel resolves `recv()` instantly to `None`
            // every poll; parking it on `pending()` once closed keeps the
            // biased select from starving the accept/join arms (otherwise
            // the None arm wins every race and the loop spins without ever
            // collecting a finished worker).
            let arm_recv = async {
                match arm_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    abort_receive_workers(&mut receives).await;
                    return Err(dp_fault("data-plane receive aborted"));
                }
                // Control FIRST: an arm must register before its socket
                // (which the SOURCE dials only after the ack the control
                // loop sends right after arming), so the accept arm below
                // always sees a populated `armed` set.
                arm = arm_recv => match arm {
                    Some(arm) => {
                        if let Some(trace) = &phase_trace {
                            trace.event(
                                "resize_arm_ready",
                                SessionPhaseFields {
                                    epoch: Some(arm.epoch),
                                    ..Default::default()
                                },
                            );
                            trace.event(
                                "socket_accept_begin",
                                SessionPhaseFields {
                                    epoch: Some(arm.epoch),
                                    socket: Some(0),
                                    ..Default::default()
                                },
                            );
                        }
                        armed.push(arm);
                    }
                    // Arm sender dropped at SourceDone: no more resizes.
                    None => {
                        arm_rx = None;
                        no_more = true;
                    }
                },
                // Accept only when a resize credential is armed. `accept`
                // is cancel-safe, so losing this arm to another (its
                // pending connection stays queued) drops no socket. The
                // credential read happens OUTSIDE the select (below) so a
                // select cancel can never truncate a half-read socket.
                accepted = accept_raw(&self.listener), if !armed.is_empty() => {
                    let socket = match accepted {
                        Ok(socket) => socket,
                        Err(error) => {
                            abort_receive_workers(&mut receives).await;
                            return Err(error);
                        }
                    };
                    let (socket, epoch) = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => {
                            abort_receive_workers(&mut receives).await;
                            return Err(dp_fault("data-plane receive aborted"));
                        }
                        // cr-r49-3: as at the first sockets — a worker's
                        // failure is not put off by a credential read.
                        error = a_receive_failed(&mut receives, &mut total) => {
                            abort_receive_workers(&mut receives).await;
                            return Err(error);
                        }
                        authenticated = authenticate_resize(
                            socket,
                            &self.session_token,
                            &mut armed,
                        ) => match authenticated {
                            Ok(authenticated) => authenticated,
                            Err(error) => {
                                abort_receive_workers(&mut receives).await;
                                return Err(error);
                            }
                        },
                    };
                    if let Some(trace) = &phase_trace {
                        trace.event(
                            "socket_accept_end",
                            SessionPhaseFields {
                                epoch: Some(epoch),
                                socket: Some(0),
                                ..Default::default()
                            },
                        );
                    }
                    spawn_receive(
                        &mut receives,
                        socket,
                        &sink,
                        progress.clone(),
                        phase_trace.clone(),
                        small_file_probe.clone(),
                        stall.clone(),
                        &trip,
                        epoch,
                        0,
                    );
                }
                joined = receives.join_next(), if !receives.is_empty() => {
                    let outcome = match joined
                        .expect("join_next is None only when empty, guarded above")
                        .map_err(|err| dp_fault(format!("receive task panicked: {err}")))
                        .and_then(|outcome| outcome)
                    {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            abort_receive_workers(&mut receives).await;
                            return Err(error);
                        }
                    };
                    total.merge(&outcome);
                }
            }
        }
        Ok(ReceiveTotals { outcome: total })
    }
}

impl ResponderDataPlaneRun {
    /// Arm a resize credential so the next socket presenting
    /// `session_token ‖ sub_token` is accepted. Returns false if the
    /// accept loop is gone (its receiver dropped) — the control loop then
    /// acks the resize as refused.
    pub(super) fn arm(&self, epoch: u32, sub_token: Vec<u8>) -> bool {
        self.arm_tx
            .as_ref()
            .is_some_and(|tx| tx.send(ResizeArm { epoch, sub_token }).is_ok())
    }

    /// cr-r46-3: resolves with the receive plane's error once it has
    /// failed — a receive worker's failure (a stall among them) ends the
    /// accept loop, which aborts the other workers first — and never while
    /// it runs, or once it has ended cleanly (those totals are kept for
    /// [`Self::finish`]). Cancel-safe: the control loop races it against
    /// the next control frame.
    pub(super) async fn failed(&mut self) -> eyre::Report {
        if let Some(task) = self.task.as_mut() {
            let joined = task.join_mut().await;
            self.task = None;
            match joined {
                Err(err) => return dp_fault(format!("data-plane receive task panicked: {err}")),
                Ok(Err(error)) => return error,
                Ok(Ok(totals)) => self.ended = Some(Box::new(totals)),
            }
        }
        std::future::pending().await
    }

    /// Signal `SourceDone` (no more resizes) and join the accept loop for
    /// the aggregated receive totals.
    pub(super) async fn finish(&mut self) -> Result<ReceiveTotals> {
        // Dropping the arm sender is the "no more resizes" signal.
        drop(self.arm_tx.take());
        if let Some(totals) = self.ended.take() {
            return Ok(*totals);
        }
        let task = self
            .task
            .as_mut()
            .expect("ResponderDataPlaneRun::finish called once");
        let joined = task
            .join_mut()
            .await
            .map_err(|err| dp_fault(format!("data-plane receive task panicked: {err}")));
        self.task = None;
        joined?
    }

    pub(super) async fn abort_and_join(&mut self) {
        drop(self.arm_tx.take());
        let _ = self.shutdown.send(true);
        if let Some(task) = self.task.as_mut() {
            let _ = task.join_mut().await;
            self.task = None;
        }
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        if shutdown.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn abort_receive_workers(receives: &mut JoinSet<Result<SinkOutcome>>) {
    receives.abort_all();
    while receives.join_next().await.is_some() {}
}

/// Spawn one receive worker draining `socket` into `sink` via the shared
/// receive pipeline, guarded by the transfer stall timeout (carried REV4
/// RELIABLE invariant, matching the old push receive: a peer that
/// authenticates then stalls mid-record trips the stall timeout rather
/// than pinning the task until TCP keepalive).
///
/// D-2026-11-27-1: the timeout counts only while bytes are owed — while a
/// record is in flight on this socket, or while `stall.owed` (the
/// session's account, published by its need ledger) says the session is
/// owed bytes no record has begun to carry. With nothing owed the worker waits for
/// its next record or its END without a limit; it ends when the session
/// does, which aborts every receive worker (`abort_and_join`, or the
/// owner's drop).
///
/// cr-r49-3: a worker that fails — returns an error or panics — trips
/// `trip` before its task ends, so every wait of the session sees it.
#[allow(clippy::too_many_arguments)]
fn spawn_receive<S>(
    receives: &mut JoinSet<Result<SinkOutcome>>,
    socket: S,
    sink: &Arc<dyn TransferSink>,
    progress: Option<RemoteTransferProgress>,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
    stall: ReceiveStall,
    trip: &WorkerTrip,
    epoch: u32,
    socket_id: u32,
) where
    S: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    struct ReceiveTaskStopped {
        trace: Option<BoundSessionPhaseTrace>,
        epoch: u32,
        socket_id: u32,
    }

    impl Drop for ReceiveTaskStopped {
        fn drop(&mut self) {
            if let Some(trace) = &self.trace {
                trace.event(
                    "receive_task_stopped",
                    SessionPhaseFields {
                        epoch: Some(self.epoch),
                        socket: Some(self.socket_id),
                        ..Default::default()
                    },
                );
            }
        }
    }

    if let Some(trace) = &phase_trace {
        trace.event(
            "socket_trace_attached",
            SessionPhaseFields {
                epoch: Some(epoch),
                socket: Some(socket_id),
                ..Default::default()
            },
        );
    }
    // Contract v7: each inbound connection is its own ledger lane, so
    // the need-list sink hands out a view bound to this socket.
    let sink = sink
        .for_lane(epoch, socket_id)
        .unwrap_or_else(|| Arc::clone(sink));
    // Construct the sentinel before spawning. A JoinSet task can be aborted
    // before its first poll; keeping the sentinel in the future's captured
    // state makes that path observable too.
    let stopped = ReceiveTaskStopped {
        trace: phase_trace.clone(),
        epoch,
        socket_id,
    };
    let trip = trip.clone();
    receives.spawn(async move {
        let _stopped = stopped;
        let _on_panic = TripOnPanic(trip.clone());
        let record = RecordInFlight::new();
        let mut guarded = StallGuard::while_owed(socket, stall.limit, record.clone(), stall.owed);
        let received = execute_receive_pipeline_with_phase(
            &mut guarded,
            sink,
            progress.as_ref(),
            phase_trace,
            small_file_probe,
            Some(&record),
            epoch,
            socket_id,
        )
        .await;
        if received.is_err() {
            trip.trip();
        }
        received
    });
}

/// cr-r49-3: the first of `receives` to fail, with its error — those that
/// end cleanly meanwhile are folded into `total` — and never while every
/// worker runs, or once none is left. Cancel-safe: the accept loop races it
/// against each socket it waits for.
async fn a_receive_failed(
    receives: &mut JoinSet<Result<SinkOutcome>>,
    total: &mut SinkOutcome,
) -> eyre::Report {
    while let Some(joined) = receives.join_next().await {
        match joined
            .map_err(|err| dp_fault(format!("receive task panicked: {err}")))
            .and_then(|outcome| outcome)
        {
            Ok(outcome) => total.merge(&outcome),
            Err(error) => return error,
        }
    }
    std::future::pending().await
}

/// Accept one data socket under the shared bounded-accept timeout and
/// apply the data-plane socket policy. Cancel-safe (the accept itself is;
/// no bytes are read here).
async fn accept_raw(listener: &TcpListener) -> Result<TcpStream> {
    let accept = tokio::time::timeout(DATA_PLANE_ACCEPT_TIMEOUT, listener.accept()).await;
    let socket = match accept {
        Ok(Ok((socket, _peer))) => socket,
        Ok(Err(err)) => return Err(dp_fault(format!("data-plane accept failed: {err}"))),
        Err(_) => {
            return Err(dp_fault(format!(
            "data-plane accept timed out after {DATA_PLANE_ACCEPT_TIMEOUT:?} (source never dialed)"
        )))
        }
    };
    configure_data_socket(&socket, None)
        .map_err(|err| dp_fault(format!("configuring accepted data socket: {err}")))?;
    Ok(socket)
}

/// Read the fixed-length epoch-0 credential and verify it whole. A socket
/// presenting anything else is a `DATA_PLANE_FAILED` fault (the session
/// arms exactly the sockets it dials, so a mismatch is fatal here).
async fn accept_authenticated(listener: &TcpListener, expected: &[u8]) -> Result<TcpStream> {
    let mut socket = accept_raw(listener).await?;
    let mut buf = vec![0u8; expected.len()];
    let read = tokio::time::timeout(DATA_PLANE_TOKEN_TIMEOUT, socket.read_exact(&mut buf)).await;
    match read {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => return Err(dp_fault(format!("reading data-plane credential: {err}"))),
        Err(_) => {
            return Err(dp_fault(format!(
                "data-plane credential read timed out after {DATA_PLANE_TOKEN_TIMEOUT:?}"
            )))
        }
    }
    // Constant-time comparison is not required: the tokens are 16 random
    // bytes read once per socket, single-session; a timing oracle buys
    // nothing against per-transfer secrets (same posture as the old push
    // acceptor's `token == expected_token`).
    if buf != expected {
        return Err(dp_fault(
            "data-plane socket presented an invalid credential",
        ));
    }
    Ok(socket)
}

/// Read a resize socket's `session_token ‖ sub_token(16)` credential
/// (bounded), verify the session token, and match the sub-token against
/// an armed credential — removing it so each arm is consumed once. Runs
/// in the accept loop body (never a select arm), so a select cancel can
/// never truncate a half-read socket.
async fn authenticate_resize(
    socket: TcpStream,
    session_token: &[u8],
    armed: &mut Vec<ResizeArm>,
) -> Result<(TcpStream, u32)> {
    let mut socket = socket;
    let mut buf = vec![0u8; session_token.len() + SUB_TOKEN_LEN];
    let read = tokio::time::timeout(DATA_PLANE_TOKEN_TIMEOUT, socket.read_exact(&mut buf)).await;
    match read {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            return Err(dp_fault(format!(
                "reading resize data-plane credential: {err}"
            )))
        }
        Err(_) => {
            return Err(dp_fault(format!(
                "resize data-plane credential read timed out after {DATA_PLANE_TOKEN_TIMEOUT:?}"
            )))
        }
    }
    if buf[..session_token.len()] != *session_token {
        return Err(dp_fault(
            "resize data socket presented a wrong session token",
        ));
    }
    let sub = &buf[session_token.len()..];
    match armed.iter().position(|arm| arm.sub_token.as_slice() == sub) {
        Some(idx) => {
            let epoch = armed.swap_remove(idx).epoch;
            Ok((socket, epoch))
        }
        None => Err(dp_fault(
            "resize data socket presented an unarmed credential",
        )),
    }
}

// ---------------------------------------------------------------------------
// Initiator (DESTINATION) — dial, receive (otp-5b-1)
// ---------------------------------------------------------------------------

/// Live handle to a DESTINATION **initiator** receive data plane (the
/// pull direction): the initiator dials the granted epoch-0 socket(s) and
/// drains each into the sink through the shared receive pipeline — the
/// same byte machinery the DESTINATION responder uses, only the socket is
/// dialed instead of accepted. Resize (otp-5b-2): on a `DataPlaneResize`
/// the control loop dials one more epoch-N socket via
/// [`Self::add_dialed_stream`] (the pull mirror of the SOURCE responder's
/// accept). [`Self::finish`] joins the workers for the aggregated write
/// outcome.
pub(super) struct InitiatorReceivePlaneRun {
    receives: JoinSet<Result<SinkOutcome>>,
    /// The responder host+port and session token, retained so a resize can
    /// dial another receive socket to the same listener (otp-5b-2). The
    /// DESTINATION initiator always dials; the SOURCE responder accepts.
    host: String,
    tcp_port: u32,
    session_token: Vec<u8>,
    /// The shared need-list receive sink each dialed worker drains into.
    sink: Arc<dyn TransferSink>,
    /// w6-1 progress lane each receive worker reports into (otp-10b-2);
    /// cloned per worker, including resize-added ones.
    progress: Option<RemoteTransferProgress>,
    /// `[data-plane-client]` connect traces (`--trace-data-plane`,
    /// otp-10b-2). Applied to the epoch-0 dials at construction and to
    /// each epoch-N resize dial in [`Self::add_dialed_stream`].
    trace: bool,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
    /// What each receive worker's stall guard counts against, resize-added
    /// ones included (D-2026-11-27-1).
    stall: ReceiveStall,
    /// cr-r46-3: the outcomes of receive workers that ended cleanly before
    /// [`Self::finish`] (a REMOVE retires a socket mid-session), collected
    /// by [`Self::failed`] and folded into the totals.
    ended: SinkOutcome,
    /// cr-r49-3: tripped by every receive worker, resize-added ones
    /// included, when one fails.
    trip: WorkerTrip,
    /// cr-r49-3: the first worker's failure [`Self::finish`] has collected
    /// and not yet returned — it reaps the others first, and the session
    /// may stop waiting for it then (a worker's failure ends every wait):
    /// [`Self::failed`] gives it instead.
    failure: Option<eyre::Report>,
}

/// Dial the granted epoch-0 socket(s) and spawn one receive worker per
/// socket. `host` is the responder's host (the initiator reached the
/// control plane there; the data plane rides the same host on the granted
/// port — contract §Transport: the initiator always dials). Each worker
/// drains its socket into `sink` (a [`NeedListSink`], same strictness the
/// in-stream carrier applies inline).
pub(super) async fn dial_destination_data_plane(
    host: &str,
    grant: &DataPlaneGrant,
    receiver_capacity: Option<&CapacityProfile>,
    sink: Arc<dyn TransferSink>,
    progress: Option<RemoteTransferProgress>,
    trace: bool,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
    stall: ReceiveStall,
) -> Result<InitiatorReceivePlaneRun> {
    let initial = validate_epoch0_streams(grant.initial_streams, receiver_capacity)?;
    // Epoch-0 handshake: session_token ‖ epoch0_sub_token.
    let mut handshake = grant.session_token.clone();
    handshake.extend_from_slice(&grant.epoch0_sub_token);
    let addr = crate::remote::endpoint::dial_target(host, grant.tcp_port);

    let trip = WorkerTrip::new();
    let mut receives: JoinSet<Result<SinkOutcome>> = JoinSet::new();
    for socket_id in 0..initial {
        // `dial_data_plane` connects, applies the data-socket policy, and
        // writes the handshake credential — the same bounded dial the
        // SOURCE initiator uses (design-3: one owner for every client-side
        // data-plane dial, both directions).
        if trace {
            eprintln!("[data-plane-client] connecting to {addr} (receive)");
        }
        if let Some(phase) = &phase_trace {
            phase.event(
                "socket_dial_begin",
                SessionPhaseFields {
                    epoch: Some(0),
                    socket: Some(socket_id as u32),
                    ..Default::default()
                },
            );
        }
        let socket = match dial_data_plane(&addr, &handshake, None).await {
            Ok(socket) => socket,
            Err(err) => {
                abort_receive_workers(&mut receives).await;
                return Err(dp_fault_io(
                    &err,
                    format!("dialing session data plane (receive): {err:#}"),
                ));
            }
        };
        if let Some(phase) = &phase_trace {
            phase.event(
                "socket_dial_end",
                SessionPhaseFields {
                    epoch: Some(0),
                    socket: Some(socket_id as u32),
                    ..Default::default()
                },
            );
        }
        spawn_receive(
            &mut receives,
            socket,
            &sink,
            progress.clone(),
            phase_trace.clone(),
            small_file_probe.clone(),
            stall.clone(),
            &trip,
            0,
            socket_id as u32,
        );
    }
    Ok(InitiatorReceivePlaneRun {
        receives,
        host: host.to_string(),
        tcp_port: grant.tcp_port,
        session_token: grant.session_token.clone(),
        sink,
        progress,
        trace,
        phase_trace,
        small_file_probe,
        stall,
        ended: SinkOutcome::default(),
        trip,
        failure: None,
    })
}

impl InitiatorReceivePlaneRun {
    /// Dial one epoch-N resize socket to the responder and spawn its
    /// receive worker (otp-5b-2 — the pull mirror of the SOURCE
    /// responder's accept). Credential `session_token ‖ sub_token`. A dial
    /// failure is FATAL, matching the SOURCE initiator's `add_stream`: a
    /// same-build peer that granted+bound epoch-0 failing an epoch-N dial
    /// is a transport fault worth surfacing (the DESTINATION dials before
    /// it acks, so a failure faults the session before the SOURCE
    /// responder commits to accepting the socket).
    pub(super) async fn add_dialed_stream(&mut self, epoch: u32, sub_token: &[u8]) -> Result<()> {
        let mut handshake = self.session_token.clone();
        handshake.extend_from_slice(sub_token);
        let addr = crate::remote::endpoint::dial_target(&self.host, self.tcp_port);
        if self.trace {
            eprintln!("[data-plane-client] connecting to {addr} (receive resize)");
        }
        if let Some(phase) = &self.phase_trace {
            phase.event(
                "socket_dial_begin",
                SessionPhaseFields {
                    epoch: Some(epoch),
                    socket: Some(0),
                    ..Default::default()
                },
            );
        }
        let socket = dial_data_plane(&addr, &handshake, None)
            .await
            .map_err(|err| {
                dp_fault_io(
                    &err,
                    format!("dialing resize data plane (receive): {err:#}"),
                )
            })?;
        if let Some(phase) = &self.phase_trace {
            phase.event(
                "socket_dial_end",
                SessionPhaseFields {
                    epoch: Some(epoch),
                    socket: Some(0),
                    ..Default::default()
                },
            );
        }
        spawn_receive(
            &mut self.receives,
            socket,
            &self.sink,
            self.progress.clone(),
            self.phase_trace.clone(),
            self.small_file_probe.clone(),
            self.stall.clone(),
            &self.trip,
            epoch,
            0,
        );
        Ok(())
    }

    /// cr-r46-3: resolves with the first receive worker's error once one
    /// has failed (a stall among them), aborting the others; never while
    /// they run. A worker that ends cleanly does not resolve it: its
    /// outcome is kept for [`Self::finish`]. Cancel-safe: the control loop
    /// races it against the next control frame, and a worker a resize
    /// adds is seen by the next call.
    async fn failed(&mut self) -> eyre::Report {
        if let Some(error) = self.failure.take() {
            return error;
        }
        while let Some(joined) = self.receives.join_next().await {
            match joined
                .map_err(|err| dp_fault(format!("receive task panicked: {err}")))
                .and_then(|outcome| outcome)
            {
                Ok(outcome) => self.ended.merge(&outcome),
                Err(error) => {
                    // The session ends with this error; its epilogue
                    // (`abort_and_join`) reaps the aborted workers.
                    self.receives.abort_all();
                    return error;
                }
            }
        }
        std::future::pending().await
    }

    /// Join every receive worker for the aggregated write totals. A worker
    /// error (receive failure / stall) surfaces here; each drains to its
    /// socket's END record on a clean transfer.
    async fn finish(&mut self) -> Result<ReceiveTotals> {
        let mut total = std::mem::take(&mut self.ended);
        while let Some(joined) = self.receives.join_next().await {
            let outcome = match joined
                .map_err(|err| dp_fault(format!("receive task panicked: {err}")))
                .and_then(|outcome| outcome)
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.failure = Some(error);
                    abort_receive_workers(&mut self.receives).await;
                    return Err(self
                        .failure
                        .take()
                        .expect("the failure kept while the others were reaped"));
                }
            };
            total.merge(&outcome);
        }
        Ok(ReceiveTotals { outcome: total })
    }

    async fn abort_and_join(&mut self) {
        abort_receive_workers(&mut self.receives).await;
    }
}

/// The DESTINATION end's receive data plane, tagged by connection role.
/// Both drain socket bytes into the sink through the same receive
/// pipeline; they differ only in how sockets are obtained (accept vs dial)
/// for epoch 0 and ADD. REMOVE is a shared logical membership transition.
pub(super) enum DestRecvPlane {
    /// DESTINATION responder: accepts epoch-0 sockets; ADD arms a credential
    /// for one more accept, while REMOVE changes only logical membership.
    Responder(ResponderDataPlaneRun),
    /// DESTINATION initiator: dials epoch-0 sockets; ADD dials one more
    /// epoch-N socket, while REMOVE changes only logical membership.
    /// Boxed: it holds the dial state the responder's accept task keeps
    /// on its own task, and one session holds one plane.
    Initiator(Box<InitiatorReceivePlaneRun>),
}

impl DestRecvPlane {
    /// Drain the data plane to completion and report its write outcome. The
    /// shared control-lane resize state owns final logical membership.
    pub(super) async fn finish(&mut self) -> Result<ReceiveTotals> {
        match self {
            DestRecvPlane::Responder(run) => run.finish().await,
            DestRecvPlane::Initiator(run) => run.finish().await,
        }
    }

    pub(super) async fn abort_and_join(&mut self) {
        match self {
            DestRecvPlane::Responder(run) => run.abort_and_join().await,
            DestRecvPlane::Initiator(run) => run.abort_and_join().await,
        }
    }

    /// cr-r46-3: resolves with the receive plane's error once a receive
    /// worker has failed — in either layout — and never while the plane
    /// runs or after a worker ends cleanly. Cancel-safe, so the control
    /// loop races it against the next control frame: a socket given up
    /// while the control stream stays open ends the session.
    pub(super) async fn failed(&mut self) -> eyre::Report {
        match self {
            DestRecvPlane::Responder(run) => run.failed().await,
            DestRecvPlane::Initiator(run) => run.failed().await,
        }
    }

    /// cr-r49-3: what every wait of the destination is raced against — a
    /// receive worker (or the responder's accept loop) has failed, in
    /// either layout; [`Self::failed`] then gives the failure.
    pub(super) fn worker_failed(&self) -> WorkerFailed {
        match self {
            DestRecvPlane::Responder(run) => run.trip.watch(),
            DestRecvPlane::Initiator(run) => run.trip.watch(),
        }
    }
}

// ---------------------------------------------------------------------------
// Initiator (SOURCE) — dial, authenticate, send, resize
// ---------------------------------------------------------------------------

/// One SOURCE proposal awaiting the peer's ACK and local membership
/// settlement. ADD alone carries a fresh socket credential; REMOVE carries
/// none. At most one epoch is in flight.
pub(super) struct PendingResize {
    pub(super) epoch: u32,
    pub(super) target_streams: u32,
    pub(super) op: DataPlaneResizeOp,
    pub(super) sub_token: Option<Vec<u8>>,
}

/// How the SOURCE acquires epoch-0 and ADD data sockets. Byte direction,
/// tuning policy, pipeline, and settlement are identical; only socket
/// acquisition follows connection topology.
enum SourceSockets {
    /// SOURCE **initiator** (push, otp-4b-2): dials each epoch-N socket to
    /// the granted host:port.
    Dial { host: String, tcp_port: u32 },
    /// SOURCE **responder** (pull, otp-5b-2): accepts each epoch-N socket
    /// off the listener it already bound for epoch-0, credential
    /// `session_token ‖ sub_token`.
    Accept { listener: TcpListener },
}

fn dial_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn dial_action(add: bool) -> &'static str {
    if add {
        "ADD"
    } else {
        "REMOVE"
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TerminalProbeTotals {
    payload_bytes: u64,
    blocked_ns: u64,
    streams: u32,
}

fn terminal_probe_totals(probes: &[StreamProbe]) -> TerminalProbeTotals {
    let (payload_bytes, blocked_ns) =
        probes
            .iter()
            .fold((0_u64, 0_u64), |(payload_bytes, blocked_ns), probe| {
                let snapshot = probe.snapshot();
                (
                    payload_bytes.saturating_add(snapshot.bytes_sent),
                    blocked_ns.saturating_add(snapshot.write_blocked_nanos),
                )
            });
    TerminalProbeTotals {
        payload_bytes,
        blocked_ns,
        streams: dial_u32(probes.len()),
    }
}

fn retain_terminal_probe(
    terminal_probes: &Option<StdMutex<Vec<StreamProbe>>>,
    probe: &StreamProbe,
) {
    if let Some(probes) = terminal_probes {
        probes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(probe.clone());
    }
}

fn phase_dial_observer(phase: &BoundSessionPhaseTrace) -> DialObserver {
    let phase = phase.clone();
    DialObserver::new(move |event| match event {
        DialObservationEvent::Sample(sample) => {
            let proposal = sample.proposal;
            phase.event(
                "dial_sample",
                SessionPhaseFields {
                    action: proposal.map(|proposal| dial_action(proposal.add)),
                    reason: Some(sample.reason.as_str()),
                    epoch: Some(
                        proposal
                            .map(|proposal| proposal.epoch)
                            .unwrap_or(sample.settled_epoch),
                    ),
                    target_streams: proposal.map(|proposal| dial_u32(proposal.target_streams)),
                    live_streams: Some(dial_u32(sample.live_streams)),
                    sample_bytes: Some(sample.input.delta_bytes),
                    sample_blocked_ns: Some(sample.input.delta_blocked_nanos),
                    sample_elapsed_ns: Some(sample.input.elapsed_nanos),
                    sample_streams: Some(dial_u32(sample.input.sampled_streams)),
                    sample_valid: Some(sample.input.valid),
                    blocked_ratio: Some(sample.input.blocked_ratio),
                    chunk_bytes: Some(sample.chunk_bytes as u64),
                    prefetch_count: Some(dial_u32(sample.prefetch_count)),
                    tcp_buffer_bytes: Some(sample.tcp_buffer_bytes as u64),
                    receiver_ceiling: Some(dial_u32(sample.receiver_ceiling)),
                    peak_streams: Some(dial_u32(sample.peak_streams)),
                    ..Default::default()
                },
            );
        }
        DialObservationEvent::Pending {
            proposal,
            reason,
            live_streams,
            peak_streams,
            receiver_ceiling,
        } => phase.event(
            "dial_pending",
            SessionPhaseFields {
                action: Some(dial_action(proposal.add)),
                reason: Some(reason.as_str()),
                epoch: Some(proposal.epoch),
                target_streams: Some(dial_u32(proposal.target_streams)),
                live_streams: Some(dial_u32(live_streams)),
                receiver_ceiling: Some(dial_u32(receiver_ceiling)),
                peak_streams: Some(dial_u32(peak_streams)),
                ..Default::default()
            },
        ),
        DialObservationEvent::Settlement {
            proposal,
            reason,
            accepted,
            live_streams,
            peak_streams,
            receiver_ceiling,
        } => phase.event(
            "dial_settlement",
            SessionPhaseFields {
                action: Some(dial_action(proposal.add)),
                reason: Some(reason.as_str()),
                epoch: Some(proposal.epoch),
                target_streams: Some(dial_u32(proposal.target_streams)),
                live_streams: Some(dial_u32(live_streams)),
                accepted: Some(accepted),
                receiver_ceiling: Some(dial_u32(receiver_ceiling)),
                peak_streams: Some(dial_u32(peak_streams)),
                ..Default::default()
            },
        ),
    })
}

/// A running source-side data plane: dialed or accepted sockets wrapped in
/// one elastic sink pipeline whose acknowledged membership grows or shrinks
/// from SOURCE telemetry. Planned payloads are fed via [`Self::queue`];
/// closing via [`Self::finish`] drains the pipeline, emits each socket's END,
/// and returns the bytes this end sent.
pub(super) struct SourceDataPlane {
    payload_tx: Option<mpsc::Sender<TransferPayload>>,
    control: Option<ElasticPipelineControl>,
    // The queue path must be able to take and drain a failed pipeline through
    // `&self`, because its send future is selected alongside resize/control
    // work. The mutex is ownership coordination, not hot-path data: it is
    // touched only after the payload receiver closes or during teardown.
    pipeline: tokio::sync::Mutex<HeldPipeline>,
    tuner: Option<AbortOnDrop<()>>,
    resize_rx: Option<mpsc::UnboundedReceiver<ResizeProposal>>,
    // The byte SENDER owns the live dial, bounded by the byte RECEIVER's
    // advertised capacity (contract §Invariants 5). Cheap values are read
    // when queues/sockets are built; live stream membership is settled here.
    dial: Arc<TransferDial>,
    next_member_id: AtomicU32,
    source: Arc<dyn TransferSource>,
    session_token: Vec<u8>,
    pool: Arc<BufferPool>,
    /// `[data-plane-client]` connect traces (`--trace-data-plane`,
    /// otp-10a). Applied to the epoch-0 sockets at construction and to
    /// each epoch-N resize socket in [`Self::add_stream`].
    trace: bool,
    /// How each epoch-N resize socket is acquired (dial for the SOURCE
    /// initiator, accept for the SOURCE responder). The data plane grows
    /// mid-transfer in both cases; the control-lane resize choreography is
    /// identical — only this transport action flips (otp-5b-2).
    sockets: SourceSockets,
    phase_trace: Option<BoundSessionPhaseTrace>,
    /// Diagnostic-only clones of every initial and accepted ADD probe.
    /// Unlike the live registry, retirement never removes these handles.
    /// The collection exists only when session-phase tracing is active.
    terminal_probes: Option<StdMutex<Vec<StreamProbe>>>,
    small_file_probe: Option<BoundSmallFileProbe>,
    queue_trace_armed: AtomicBool,
}

/// The send pipeline as its plane holds it — and, once it has been joined,
/// the failure it ended with.
///
/// send-worker-cause-lost: the first asker to join a failed pipeline was
/// given its failure and the slot was left empty. An asker is one step of
/// the source's send half, and the whole send half is raced against the
/// worker's failure ([`SourceDataPlane::worker_failed`]): where that race
/// was decided while the asker, its failure in hand, waited at its next
/// step, the failure was dropped with it, and the session — asking again
/// ([`SourceDataPlane::stopped_error`]) — was told only that the pipeline
/// was missing. The failure is kept here, and every later asker is given
/// the same cause.
#[derive(Default)]
struct HeldPipeline {
    /// The pipeline's task, until it is joined.
    running: Option<AbortOnDrop<Result<ElasticPipelineOutcome>>>,
    /// What it ended with, when it failed.
    failed: Option<SessionFault>,
}

impl HeldPipeline {
    fn running(pipeline: AbortOnDrop<Result<ElasticPipelineOutcome>>) -> Self {
        Self {
            running: Some(pipeline),
            failed: None,
        }
    }
}

/// Preserve the first worker failure instead of replacing it with the
/// producer-side symptom that the payload receiver closed. This restores the
/// pipeline error contract the pre-session sender already enforced.
///
/// cr-r49-3: joined where it is held — under the lock, never moved out of
/// it — so a drain the session stops waiting for (a worker's failure ends
/// every wait of the source) leaves the pipeline, and its first error, for
/// the next caller ([`SourceDataPlane::stopped_error`]). `None` once the
/// pipeline has been joined.
async fn drain_send_pipeline_outcome(
    slot: &tokio::sync::Mutex<HeldPipeline>,
) -> Option<Result<ElasticPipelineOutcome>> {
    let mut held = slot.lock().await;
    let joined = held.running.as_mut()?.join_mut().await;
    held.running = None;
    let outcome = match joined {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(error)) => Err(dp_fault_io(
            &error,
            format!("data-plane send pipeline failed: {error:#}"),
        )),
        Err(join) => Err(dp_fault(format!(
            "data-plane send pipeline panicked: {join}"
        ))),
    };
    // send-worker-cause-lost: kept where the pipeline was held, before the
    // asker is given it — the asker's own wait may be dropped at its next
    // step, and what it was given with it.
    if let Err(error) = &outcome {
        held.failed = error.downcast_ref::<SessionFault>().cloned();
    }
    Some(outcome)
}

/// send-worker-cause-lost: the failure a joined send pipeline ended with,
/// for an asker that comes after the one it was first given to.
async fn kept_send_pipeline_failure(
    slot: &tokio::sync::Mutex<HeldPipeline>,
) -> Option<eyre::Report> {
    slot.lock().await.failed.clone().map(eyre::Report::new)
}

async fn drain_send_pipeline_error(slot: &tokio::sync::Mutex<HeldPipeline>) -> eyre::Report {
    match drain_send_pipeline_outcome(slot).await {
        Some(Ok(_)) => {
            dp_fault("data-plane send pipeline closed cleanly before all payloads were admitted")
        }
        Some(Err(error)) => error,
        // Joined already. send-worker-cause-lost: by an asker that was given
        // its failure — the same failure again, never the symptom that the
        // pipeline is gone.
        None => match kept_send_pipeline_failure(slot).await {
            Some(failure) => failure,
            None => dp_fault("data-plane send pipeline handle missing after payload queue closed"),
        },
    }
}

fn start_source_tuner(
    _instruments: &SourceInstruments,
    dial: &Arc<TransferDial>,
    probes: SharedStreamProbes,
    resize_tx: mpsc::UnboundedSender<ResizeProposal>,
) -> Result<AbortOnDrop<()>> {
    #[cfg(test)]
    if let Some(samples) = &_instruments.dial_test_samples {
        let mut samples = samples
            .lock()
            .expect("dial test sample source lock poisoned")
            .take()
            .ok_or_else(|| dp_fault("dial test sample source already consumed"))?;
        let dial = Arc::clone(dial);
        let proposal_gate = _instruments.dial_proposal_test_gate.clone();
        let handle = tokio::spawn(async move {
            while let Some(sample) = samples.recv().await {
                // The injected values replace only the clock/kernel read. The
                // real registry still has to match settled membership, so a
                // constructor or ADD accidentally changed back to NoProbe
                // makes the role guard stop producing decisions.
                let observed_streams = probes.lock().expect("probe registry poisoned").len();
                let membership_aligned = observed_streams == dial.live_streams();
                let decision = if membership_aligned {
                    let elapsed_nanos = 1_000_000_000_u64;
                    let blocked_capacity =
                        (elapsed_nanos as u128).saturating_mul(observed_streams as u128);
                    let delta_blocked_nanos = (sample.blocked_ratio.clamp(0.0, 1.0)
                        * blocked_capacity as f64)
                        .round()
                        .min(u64::MAX as f64) as u64;
                    dial.apply_sample_input(DialSampleInput {
                        delta_bytes: sample.delta_bytes,
                        delta_blocked_nanos,
                        elapsed_nanos,
                        sampled_streams: observed_streams,
                        blocked_ratio: blocked_ratio(
                            delta_blocked_nanos,
                            std::time::Duration::from_nanos(elapsed_nanos),
                            observed_streams,
                        ),
                        valid: true,
                    })
                } else {
                    dial.apply_sample_input(DialSampleInput {
                        delta_bytes: 0,
                        delta_blocked_nanos: 0,
                        elapsed_nanos: 0,
                        sampled_streams: observed_streams,
                        blocked_ratio: 0.0,
                        valid: false,
                    })
                };
                let proposal = decision.and_then(|decision| decision.proposal);
                if let Some(proposal) = proposal {
                    if let Some(gate) = &proposal_gate {
                        gate.hold().await;
                    }
                    if resize_tx.send(proposal).is_err() {
                        dial.resize_settled(proposal.epoch, dial.live_streams(), false);
                    } else {
                        dial.wait_for_resize_settlement(proposal.epoch).await;
                    }
                }
                let refused = dial.resize_refused();
                let _ = sample.reply.send(super::DialTestObservation {
                    proposal,
                    live_streams: dial.live_streams(),
                    settled_epoch: dial.resize_epoch(),
                });
                if refused {
                    return;
                }
            }
        });
        return Ok(AbortOnDrop::new(handle));
    }

    let handle = spawn_dial_tuner_with_resize(dial, probes, Some(resize_tx));
    Ok(AbortOnDrop::new(handle))
}

#[allow(clippy::too_many_arguments)]
async fn start_source_data_plane(
    sockets: SourceSockets,
    session_token: Vec<u8>,
    epoch0_sub_token: Vec<u8>,
    granted_initial: u32,
    receiver_capacity: Option<&CapacityProfile>,
    source: Arc<dyn TransferSource>,
    instruments: &SourceInstruments,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
) -> Result<SourceDataPlane> {
    let initial = validate_epoch0_streams(granted_initial, receiver_capacity)?;
    let observer = phase_trace.as_ref().map(phase_dial_observer);
    let dial = TransferDial::conservative_within(receiver_capacity)
        .with_observer(observer)
        .with_settled_mirror(instruments.settled_streams_out.clone())
        .shared();
    dial.set_negotiated_streams(initial);
    // ph-5: arm the route-seeded accelerated ramp. The dial clamps the
    // seed into the receiver-advertised ceiling; a poisoned seed dies on
    // the first unhealthy tick or clamped settle (dial.rs guards).
    if let Some(seed) = instruments.stream_seed {
        dial.seed_streams(seed as usize);
    }

    let mut epoch0_handshake = session_token.clone();
    epoch0_handshake.extend_from_slice(&epoch0_sub_token);
    let pool = Arc::new(BufferPool::for_data_plane(
        dial.chunk_bytes(),
        dial.ceiling_max_streams().max(1),
    ));
    let trace = instruments.trace_data_plane;
    let probes: SharedStreamProbes = Arc::new(StdMutex::new(StreamProbeRegistry::default()));
    let terminal_probes = phase_trace
        .as_ref()
        .map(|_| StdMutex::new(Vec::with_capacity(initial)));
    let mut sinks = Vec::with_capacity(initial);

    for socket_id in 0..initial {
        let member_id = StreamId(socket_id as u32);
        let probe = StreamProbe::new(member_id);
        retain_terminal_probe(&terminal_probes, &probe);
        let (begin_event, end_event) = match &sockets {
            SourceSockets::Dial { .. } => ("socket_dial_begin", "socket_dial_end"),
            SourceSockets::Accept { .. } => ("socket_accept_begin", "socket_accept_end"),
        };
        if let Some(phase) = &phase_trace {
            phase.event(
                begin_event,
                SessionPhaseFields {
                    epoch: Some(0),
                    socket: Some(socket_id as u32),
                    ..Default::default()
                },
            );
        }

        // The explicit type is a structural guard: every TransferSession
        // SOURCE socket must carry real telemetry. Replacing any dial or
        // accept branch with the probe-free constructor must not compile.
        let session: DataPlaneSession<LiveProbe> = match &sockets {
            SourceSockets::Dial { host, tcp_port } => DataPlaneSession::connect_with_probe(
                host,
                *tcp_port,
                &epoch0_handshake,
                dial.chunk_bytes(),
                dial.prefetch_count(),
                trace,
                dial.tcp_buffer_bytes(),
                Arc::clone(&pool),
                LiveProbe(probe.clone()),
            )
            .await
            .map_err(|err| dp_fault_io(&err, format!("dialing session data plane: {err:#}")))?,
            SourceSockets::Accept { listener } => {
                let socket = accept_authenticated(listener, &epoch0_handshake).await?;
                configure_data_socket(&socket, dial.tcp_buffer_bytes()).map_err(|err| {
                    dp_fault(format!("configuring accepted source socket: {err}"))
                })?;
                DataPlaneSession::from_stream_with_probe(
                    socket,
                    trace,
                    dial.chunk_bytes(),
                    dial.prefetch_count(),
                    Arc::clone(&pool),
                    LiveProbe(probe.clone()),
                )
                .await
            }
        };
        debug_assert!(
            session.uses_probe(&probe),
            "epoch-0 session and member registry must share one probe"
        );

        if let Some(phase) = &phase_trace {
            phase.event(
                end_event,
                SessionPhaseFields {
                    epoch: Some(0),
                    socket: Some(socket_id as u32),
                    ..Default::default()
                },
            );
        }
        let session = session.with_session_phase_trace(phase_trace.clone(), 0, socket_id as u32);
        let sink: Arc<dyn TransferSink> = Arc::new(DataPlaneSink::new(
            session,
            Arc::clone(&source),
            PathBuf::new(),
        ));
        sinks.push(SinkMember::with_probe(member_id, sink, probe));
    }

    let prefetch = dial.prefetch_count().max(1);
    let (payload_tx, payload_rx) = mpsc::channel::<TransferPayload>(prefetch);
    let (control, commands) = ElasticPipelineControl::channel();
    let pipe_source = Arc::clone(&source);
    let pipe_progress = instruments.progress.clone();
    let pipeline_probes = Arc::clone(&probes);
    let pipeline = AbortOnDrop::new(tokio::spawn(async move {
        execute_sink_pipeline_elastic(
            pipe_source,
            sinks,
            payload_rx,
            prefetch,
            pipe_progress.as_ref(),
            Some(commands),
            pipeline_probes,
        )
        .await
    }));
    let admitted = control
        .logical_count()
        .await
        .map_err(|err| dp_fault(format!("awaiting epoch-0 member admission: {err:#}")))?;
    if admitted != initial {
        return Err(dp_fault(format!(
            "epoch-0 pipeline admitted {admitted} members, expected {initial}"
        )));
    }

    let (resize_tx, resize_rx) = mpsc::unbounded_channel();
    let tuner = start_source_tuner(instruments, &dial, Arc::clone(&probes), resize_tx)?;
    let queue_trace_armed = phase_trace.is_some();
    Ok(SourceDataPlane {
        payload_tx: Some(payload_tx),
        control: Some(control),
        pipeline: tokio::sync::Mutex::new(HeldPipeline::running(pipeline)),
        tuner: Some(tuner),
        resize_rx: Some(resize_rx),
        dial,
        next_member_id: AtomicU32::new(initial as u32),
        source,
        session_token,
        pool,
        trace,
        sockets,
        phase_trace,
        terminal_probes,
        small_file_probe,
        queue_trace_armed: AtomicBool::new(queue_trace_armed),
    })
}

/// Dial the granted data plane and start the elastic send pipeline.
/// `host` is the responder's host (the initiator connected the control
/// plane to it; the data plane rides the same host on the granted port —
/// contract §Transport: the initiator always dials). `receiver_capacity`
/// is the DESTINATION's advertised profile from `SessionAccept`; it
/// bounds the sender's dial ceiling (0/absent fields ⇒ conservative,
/// never unlimited).
pub(super) async fn dial_source_data_plane(
    host: &str,
    grant: &DataPlaneGrant,
    receiver_capacity: Option<&CapacityProfile>,
    source: Arc<dyn TransferSource>,
    instruments: &SourceInstruments,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
) -> Result<SourceDataPlane> {
    start_source_data_plane(
        SourceSockets::Dial {
            host: host.to_string(),
            tcp_port: grant.tcp_port,
        },
        grant.session_token.clone(),
        grant.epoch0_sub_token.clone(),
        grant.initial_streams,
        receiver_capacity,
        source,
        instruments,
        phase_trace,
        small_file_probe,
    )
    .await
}

/// Accept the granted epoch-0 socket(s) off a bound responder listener and
/// start the elastic SEND pipeline over them — the SOURCE **responder**
/// half of the pull data plane (otp-5b-1). Symmetric with
/// [`dial_source_data_plane`] (the SOURCE **initiator** half): both return
/// a [`SourceDataPlane`] the send half drives via `queue`/`finish`; only
/// socket acquisition differs (accept here, dial there).
/// `DataPlaneSession::from_stream` builds a send session from an already-
/// accepted socket — the same primitive the old `pull_sync` daemon-send
/// path uses. `receiver_capacity` is the DESTINATION initiator's advertised
/// profile from its `SessionOpen` (the byte RECEIVER advertises capacity,
/// wherever it initiates). The bound listener is retained so each epoch-N
/// resize socket is accepted off it (otp-5b-2): the DESTINATION initiator
/// dials, this end accepts, the control-lane frames identical to push.
pub(super) async fn accept_source_data_plane(
    bound: ResponderDataPlane,
    receiver_capacity: Option<&CapacityProfile>,
    source: Arc<dyn TransferSource>,
    instruments: &SourceInstruments,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
) -> Result<SourceDataPlane> {
    start_source_data_plane(
        SourceSockets::Accept {
            listener: bound.listener,
        },
        bound.session_token,
        bound.epoch0_sub_token,
        bound.initial_streams,
        receiver_capacity,
        source,
        instruments,
        phase_trace,
        small_file_probe,
    )
    .await
}

impl SourceDataPlane {
    pub(super) fn phase_trace(&self) -> Option<&BoundSessionPhaseTrace> {
        self.phase_trace.as_ref()
    }

    /// The live dial (the byte sender owns it). The driver reads
    /// `live_streams()` for observability and calls `resize_settled` as
    /// each proposal completes.
    pub(super) fn dial(&self) -> &Arc<TransferDial> {
        &self.dial
    }

    pub(super) fn take_resize_proposals(
        &mut self,
    ) -> Result<mpsc::UnboundedReceiver<ResizeProposal>> {
        self.resize_rx
            .take()
            .ok_or_else(|| dp_fault("data-plane resize proposal receiver already consumed"))
    }

    pub(super) async fn stop_tuner(&mut self) -> Result<()> {
        let Some(tuner) = self.tuner.as_mut() else {
            return Ok(());
        };
        let joined = tuner.abort_and_join_mut().await;
        self.tuner = None;
        match joined {
            Ok(()) => Ok(()),
            Err(err) if err.is_cancelled() => Ok(()),
            Err(err) => Err(dp_fault(format!("live dial tuner panicked: {err}"))),
        }
    }

    /// Turn one claimed dial proposal into its wire record. ADD alone mints
    /// a socket credential. If credential generation fails before anything
    /// reaches the peer, settle unchanged and stop resizing while the
    /// already-live workers continue the transfer.
    pub(super) fn prepare_resize(&self, proposal: ResizeProposal) -> Result<Option<PendingResize>> {
        let live = self.dial.live_streams();
        let expected_target = if proposal.add {
            live.checked_add(1)
        } else {
            live.checked_sub(1)
        };
        if expected_target != Some(proposal.target_streams) || proposal.epoch == 0 {
            self.dial
                .resize_settled(proposal.epoch, self.dial.live_streams(), false);
            return Err(dp_fault(format!(
                "dial proposed inconsistent resize epoch={} live={live} target={} add={}",
                proposal.epoch, proposal.target_streams, proposal.add
            )));
        }
        let target_streams = u32::try_from(proposal.target_streams)
            .map_err(|_| dp_fault("data-plane resize target exceeds the wire range"))?;
        let op = if proposal.add {
            DataPlaneResizeOp::Add
        } else {
            DataPlaneResizeOp::Remove
        };
        let sub_token = if proposal.add {
            match generate_sub_token() {
                Ok(token) => Some(token),
                Err(err) => {
                    log::warn!(
                        "data-plane resize disabled after sub-token generation failed: {err:#}"
                    );
                    self.dial.resize_settled(proposal.epoch, live, false);
                    return Ok(None);
                }
            }
        } else {
            None
        };
        Ok(Some(PendingResize {
            epoch: proposal.epoch,
            target_streams,
            op,
            sub_token,
        }))
    }

    pub(super) fn refuse_unsent_resize(&self, proposal: ResizeProposal) {
        self.dial
            .resize_settled(proposal.epoch, self.dial.live_streams(), false);
    }

    pub(super) async fn retire_stream(&self) -> Result<MembershipOutcome> {
        self.control
            .as_ref()
            .ok_or_else(|| dp_fault("data-plane membership control already closed"))?
            .retire_one()
            .await
            .map_err(|err| dp_fault(format!("retiring data-plane member: {err:#}")))
    }

    /// Acquire the epoch-N data socket for an accepted resize and hand it
    /// to the running pipeline through acknowledged membership. The SOURCE initiator
    /// (push) DIALS it; the SOURCE responder (pull, otp-5b-2) ACCEPTS the
    /// socket the DESTINATION initiator dials after its ack, off the same
    /// listener epoch-0 came in on. A dial/accept failure is FATAL
    /// (fail-fast): a same-build peer that established epoch-0 failing an
    /// epoch-N socket is a transport fault worth surfacing — and faulting
    /// the session aborts the peer's counterpart via AbortOnDrop, so no
    /// slot orphans. (Old push recovers non-fatally via an arm TTL; the
    /// session trades that for simplicity — noted in the finding doc.) If
    /// the pipeline is already gone (transfer completing under the ADD),
    /// the just-acquired socket is closed cleanly so the peer's worker sees
    /// its END, not a reset.
    ///
    /// The accept is bounded and unambiguous: at most one resize is in
    /// flight (the driver's `pending_resize`) and epoch-0 is already
    /// accepted, so the next connection off the listener is exactly this
    /// resize's socket — verified against `session_token ‖ sub_token`.
    pub(super) async fn add_stream(
        &self,
        epoch: u32,
        sub_token: &[u8],
    ) -> Result<MembershipOutcome> {
        // Allocate before transport acquisition. A failed socket burns the
        // identity rather than reusing it for a different authenticated
        // connection later in the session.
        let member_id = StreamId(
            self.next_member_id
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .map_err(|_| dp_fault("data-plane stream member id exhausted"))?,
        );
        let probe = StreamProbe::new(member_id);
        let session: DataPlaneSession<LiveProbe> = match &self.sockets {
            SourceSockets::Dial { host, tcp_port } => {
                let mut handshake = self.session_token.clone();
                handshake.extend_from_slice(sub_token);
                if let Some(phase) = &self.phase_trace {
                    phase.event(
                        "socket_dial_begin",
                        SessionPhaseFields {
                            epoch: Some(epoch),
                            socket: Some(0),
                            ..Default::default()
                        },
                    );
                }
                let session = DataPlaneSession::connect_with_probe(
                    host,
                    *tcp_port,
                    &handshake,
                    self.dial.chunk_bytes(),
                    self.dial.prefetch_count(),
                    self.trace,
                    self.dial.tcp_buffer_bytes(),
                    Arc::clone(&self.pool),
                    LiveProbe(probe.clone()),
                )
                .await
                .map_err(|err| dp_fault_io(&err, format!("dialing resize data socket: {err:#}")))?;
                if let Some(phase) = &self.phase_trace {
                    phase.event(
                        "socket_dial_end",
                        SessionPhaseFields {
                            epoch: Some(epoch),
                            socket: Some(0),
                            ..Default::default()
                        },
                    );
                }
                session.with_session_phase_trace(self.phase_trace.clone(), epoch, 0)
            }
            SourceSockets::Accept { listener } => {
                let mut expected = self.session_token.clone();
                expected.extend_from_slice(sub_token);
                if let Some(phase) = &self.phase_trace {
                    phase.event(
                        "socket_accept_begin",
                        SessionPhaseFields {
                            epoch: Some(epoch),
                            socket: Some(0),
                            ..Default::default()
                        },
                    );
                }
                let socket = accept_authenticated(listener, &expected).await?;
                configure_data_socket(&socket, self.dial.tcp_buffer_bytes()).map_err(|err| {
                    dp_fault(format!("configuring accepted resize source socket: {err}"))
                })?;
                if let Some(phase) = &self.phase_trace {
                    phase.event(
                        "socket_accept_end",
                        SessionPhaseFields {
                            epoch: Some(epoch),
                            socket: Some(0),
                            ..Default::default()
                        },
                    );
                }
                DataPlaneSession::from_stream_with_probe(
                    socket,
                    self.trace,
                    self.dial.chunk_bytes(),
                    self.dial.prefetch_count(),
                    Arc::clone(&self.pool),
                    LiveProbe(probe.clone()),
                )
                .await
                .with_session_phase_trace(self.phase_trace.clone(), epoch, 0)
            }
        };
        debug_assert!(
            session.uses_probe(&probe),
            "ADD session and member registry must share one probe"
        );
        retain_terminal_probe(&self.terminal_probes, &probe);
        let sink: Arc<dyn TransferSink> = Arc::new(DataPlaneSink::new(
            session,
            Arc::clone(&self.source),
            PathBuf::new(),
        ));
        self.control
            .as_ref()
            .ok_or_else(|| dp_fault("data-plane membership control already closed"))?
            .add(SinkMember::with_probe(member_id, sink, probe))
            .await
            .map_err(|err| dp_fault(format!("admitting data-plane member: {err:#}")))
    }

    /// Feed one planned payload into the bounded send pipeline. The caller
    /// selects this send against control events so resize acknowledgements
    /// keep growing the same work-stealing queue under backpressure.
    pub(super) async fn queue(&self, payload: TransferPayload) -> Result<()> {
        let tar_probe = self.small_file_probe.as_ref().and_then(|probe| {
            if let TransferPayload::TarShard { headers } = &payload {
                Some((probe, headers.len(), probe.start()))
            } else {
                None
            }
        });
        let tx = self.payload_tx.as_ref().ok_or_else(|| {
            eyre::Report::new(SessionFault::internal("data plane already finished"))
        })?;
        let result =
            if self.phase_trace.is_none() || !self.queue_trace_armed.load(Ordering::Relaxed) {
                tx.send(payload).await.map_err(|_| ())
            } else {
                match tx.reserve().await {
                    Ok(permit) => {
                        let queued_at = if self.queue_trace_armed.load(Ordering::Relaxed)
                            && self
                                .queue_trace_armed
                                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Relaxed)
                                .is_ok()
                        {
                            self.phase_trace.as_ref().map(BoundSessionPhaseTrace::stamp)
                        } else {
                            None
                        };
                        permit.send(payload);
                        if let (Some(trace), Some(queued_at)) = (&self.phase_trace, queued_at) {
                            trace.first_payload_queued_at(queued_at);
                        }
                        Ok(())
                    }
                    Err(_) => Err(()),
                }
            };
        if result.is_err() {
            return Err(drain_send_pipeline_error(&self.pipeline).await);
        }
        if let Some((probe, members, started)) = tar_probe {
            probe.note_tar_queue(started.elapsed(), members);
        }
        Ok(())
    }

    /// cr-r49-3 (cr-r46-3, the source's side): what every wait of the
    /// source is raced against — the send pipeline has met its first
    /// error: a send worker failed (its socket given up at the write-stall
    /// limit, a payload it could not prepare among them). Unlike the
    /// payload queue closing, which it replaces, it says so after this end
    /// has sealed the queue too, while a resize settles.
    /// [`Self::stopped_error`] then gives the failure.
    pub(super) fn worker_failed(&self) -> WorkerFailed {
        match &self.control {
            Some(control) => WorkerFailed(control.failure_watch()),
            // The pipeline's control is gone only once it has been joined;
            // a watch whose sender is gone never fires.
            None => WorkerFailed(watch::channel(false).1),
        }
    }

    /// The error a failed pipeline ended with: its first worker's, as
    /// [`Self::queue`] surfaces it.
    pub(super) async fn stopped_error(&self) -> eyre::Report {
        drain_send_pipeline_error(&self.pipeline).await
    }

    /// Declare that every payload has been queued without waiting for the
    /// elastic workers to finish. Closing the input lets idle workers emit
    /// END promptly while the control lane settles any remaining resize
    /// epochs; a late ADD likewise sees a closed queue and emits END rather
    /// than waiting under the receiver's StallGuard.
    pub(super) fn close_payloads(&mut self) -> Result<()> {
        let first_close = self.payload_tx.is_some();
        // The control command is sent first. Because this handle is the
        // sole command producer, every accepted late membership operation
        // is ordered after Seal even if its worker races the payload sender
        // being dropped below.
        let sealed = self
            .control
            .as_ref()
            .ok_or_else(|| dp_fault("data-plane membership control already closed"))?
            .seal();
        self.payload_tx = None;
        sealed.map_err(|err| dp_fault(format!("sealing data-plane membership: {err:#}")))?;
        if first_close {
            if let Some(trace) = &self.phase_trace {
                trace.event(
                    "membership_sealed",
                    SessionPhaseFields {
                        live_streams: Some(dial_u32(self.dial.live_streams())),
                        receiver_ceiling: Some(dial_u32(self.dial.ceiling_max_streams())),
                        peak_streams: Some(dial_u32(self.dial.peak_streams())),
                        ..Default::default()
                    },
                );
            }
        }
        Ok(())
    }

    /// Seal payload admission without replacing a worker failure that already
    /// closed the membership command lane. The supervisor owns the structured
    /// file/IO cause; a failed `Seal` send is only the producer-side symptom.
    pub(super) async fn close_payloads_preserving_pipeline_error(&mut self) -> Result<()> {
        let close_error = match self.close_payloads() {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        match drain_send_pipeline_outcome(&self.pipeline).await {
            Some(Err(worker_error)) => Err(worker_error),
            Some(Ok(_)) => Err(close_error),
            // send-worker-cause-lost: joined already, by an asker given its
            // failure — that failure, not the seal's symptom.
            None => Err(kept_send_pipeline_failure(&self.pipeline)
                .await
                .unwrap_or(close_error)),
        }
    }

    /// Signal end-of-stream, drain the pipeline (each worker emits its
    /// socket's END record on drain), and return the bytes sent. Must be
    /// awaited before `SourceDone` goes out so the destination's receive
    /// pipeline sees END and completes.
    pub(super) async fn finish(&mut self) -> Result<SinkOutcome> {
        self.stop_tuner().await?;
        if let Some(mut proposals) = self.resize_rx.take() {
            proposals.close();
            while let Ok(proposal) = proposals.try_recv() {
                self.refuse_unsent_resize(proposal);
            }
        }
        // Seal before dropping the payload sender, then explicitly mark the
        // command stream finished. The endpoint stays owned until the join
        // completes so a peer fault that cancels this future can still send a
        // cooperative Abort and wait for every nested worker to be reaped.
        let close_result = self.close_payloads();
        let resize_pending = self.dial.resize_pending();
        let finish_result = self
            .control
            .as_ref()
            .ok_or_else(|| dp_fault("data-plane membership control already closed"))?
            .finish()
            .map_err(|err| dp_fault(format!("finishing data-plane membership: {err:#}")));
        let joined = drain_send_pipeline_outcome(&self.pipeline)
            .await
            .expect("SourceDataPlane::finish called once");
        self.control = None;
        let elastic = joined?;
        close_result?;
        finish_result?;
        if resize_pending {
            return Err(dp_fault(
                "data-plane membership sealed with a resize epoch still pending",
            ));
        }
        if elastic.logical_count != self.dial.live_streams() {
            return Err(dp_fault(format!(
                "data-plane membership ended at {} but dial settled {}",
                elastic.logical_count,
                self.dial.live_streams()
            )));
        }
        if let Some(trace) = &self.phase_trace {
            let totals = self
                .terminal_probes
                .as_ref()
                .map(|probes| {
                    let probes = probes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    terminal_probe_totals(&probes)
                })
                .unwrap_or(TerminalProbeTotals {
                    payload_bytes: 0,
                    blocked_ns: 0,
                    streams: 0,
                });
            trace.event(
                "dial_terminal_sample",
                SessionPhaseFields {
                    live_streams: Some(dial_u32(self.dial.live_streams())),
                    terminal_payload_bytes: Some(totals.payload_bytes),
                    terminal_blocked_ns: Some(totals.blocked_ns),
                    terminal_streams: Some(totals.streams),
                    receiver_ceiling: Some(dial_u32(self.dial.ceiling_max_streams())),
                    peak_streams: Some(dial_u32(self.dial.peak_streams())),
                    ..Default::default()
                },
            );
            trace.event(
                "data_plane_complete",
                SessionPhaseFields {
                    live_streams: Some(dial_u32(self.dial.live_streams())),
                    receiver_ceiling: Some(dial_u32(self.dial.ceiling_max_streams())),
                    peak_streams: Some(dial_u32(self.dial.peak_streams())),
                    ..Default::default()
                },
            );
        }
        Ok(elastic.outcome)
    }

    /// Error/cancellation teardown: stop the sampler, ask the elastic
    /// supervisor to abort and reap every nested worker, then join the outer
    /// task. A pending accepted epoch is intentionally not rewritten as a
    /// refusal; the session fault owns that outcome.
    pub(super) async fn abort_and_join(&mut self) {
        let _ = self.stop_tuner().await;
        self.resize_rx = None;
        self.payload_tx = None;
        let supervisor_drained = match self.control.as_ref() {
            Some(control) => control.abort_and_drain().await.is_ok(),
            None => false,
        };
        self.control = None;
        let pipeline = self.pipeline.lock().await.running.take();
        if let Some(pipeline) = pipeline {
            let joined = if supervisor_drained {
                pipeline.join().await
            } else {
                pipeline.abort_and_join().await
            };
            if let Err(err) = joined {
                if !err.is_cancelled() {
                    log::debug!("data-plane pipeline teardown join failed: {err}");
                }
            }
        }
        if let Some(trace) = &self.phase_trace {
            trace.event(
                "data_plane_aborted",
                SessionPhaseFields {
                    live_streams: Some(dial_u32(self.dial.live_streams())),
                    receiver_ceiling: Some(dial_u32(self.dial.ceiling_max_streams())),
                    peak_streams: Some(dial_u32(self.dial.peak_streams())),
                    ..Default::default()
                },
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Need-list enforcement for the data-plane receive
// ---------------------------------------------------------------------------

/// The data-plane receive's need-list guard (review otp-4b-1 F1): every
/// record that lands on a socket is checked against the shared
/// [`NeedLedger`] with the identical strictness the in-stream control
/// loop applies inline, so the sockets can never deliver files the
/// session never granted, deliver one twice, or close a record that was
/// opened on another socket (contract v7: one [`Lane`] per inbound
/// connection). Resume sessions (otp-7b) validate + claim block records
/// against the same ledger and count completions into the shared
/// resumed counter; in a non-resume session block records are rejected
/// outright.
pub(super) struct NeedListSink {
    inner: Arc<dyn TransferSink>,
    ledger: SharedNeedLedger,
    small_file_probe: Option<BoundSmallFileProbe>,
    /// `Some` iff the session negotiated resume (otp-7b). `None` ⇒ any
    /// block record is a violation.
    resume: Option<ResumeRecv>,
    /// The inbound connection this view serves. The base sink is bound
    /// to epoch 0 / socket 0; [`TransferSink::for_lane`] produces the
    /// view each receive worker actually drives.
    lane: Lane,
}

impl NeedListSink {
    pub(super) fn new(
        inner: Arc<dyn TransferSink>,
        ledger: SharedNeedLedger,
        resume: Option<ResumeRecv>,
        small_file_probe: Option<BoundSmallFileProbe>,
    ) -> Self {
        Self {
            inner,
            ledger,
            resume,
            small_file_probe,
            lane: Lane::DataPlane {
                epoch: 0,
                socket_id: 0,
            },
        }
    }

    fn with_lane(&self, epoch: u32, socket_id: u32) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            ledger: Arc::clone(&self.ledger),
            resume: self.resume.as_ref().map(|r| ResumeRecv {
                resumed: Arc::clone(&r.resumed),
            }),
            small_file_probe: self.small_file_probe.clone(),
            lane: Lane::DataPlane { epoch, socket_id },
        }
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, NeedLedger> {
        self.ledger.lock().expect("need ledger lock poisoned")
    }

    /// Validate one payload header against its retained manifest grant
    /// (metadata shape, size, mtime, permissions).
    fn validate_against_grant(payload: &FileHeader, manifest: &FileHeader) -> Result<()> {
        crate::windows_metadata::validate_payload_against_manifest(
            payload.windows_metadata.as_ref(),
            manifest.windows_metadata.as_ref(),
        )
        .map_err(|error| {
            eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "invalid Windows metadata for '{}': {error:#}",
                    payload.relative_path
                ))
                .with_path(payload.relative_path.as_str()),
            )
        })?;
        if payload.size != manifest.size
            || payload.mtime_seconds != manifest.mtime_seconds
            || payload.permissions != manifest.permissions
        {
            return Err(eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "data-plane payload header for '{}' changed after the manifest",
                    payload.relative_path
                ))
                .with_path(payload.relative_path.as_str()),
            ));
        }
        Ok(())
    }

    /// Validate a whole-file payload and move its need Granted → Active
    /// on this lane.
    fn activate_file(&self, payload: &FileHeader) -> Result<FileHeader> {
        let (wait_started, hold_started, mut ledger) = self.lock_for_claim();
        let manifest = match ledger.granted(payload) {
            Some((manifest, false)) => manifest.clone(),
            Some((_, true)) => {
                return Err(eyre::Report::new(
                    SessionFault::protocol_violation(format!(
                        "data-plane file payload for resume-flagged '{}' — the contract \
                         requires its block record",
                        payload.relative_path
                    ))
                    .with_path(payload.relative_path.as_str()),
                ))
            }
            None => {
                // Not Granted: let the ledger word it (announced twice,
                // already delivered, never granted).
                ledger.activate_file(payload, self.lane)?;
                unreachable!("activate_file on a non-granted need is a violation")
            }
        };
        Self::validate_against_grant(payload, &manifest)?;
        ledger.activate_file(payload, self.lane)?;
        drop(ledger);
        self.note_claim(wait_started, hold_started, 1, 1);
        // Contract v7 (D-F), manifest-key-display-text: the record names
        // its entry by its exact bytes, and the manifest is authoritative
        // for the name — its text and its bytes are taken from the grant.
        Ok(FileHeader {
            relative_path: manifest.relative_path,
            raw_relative_path: manifest.raw_relative_path,
            ..payload.clone()
        })
    }

    /// Validate every shard member against its grant and reserve them all
    /// (`Granted` → `Active(lane, Shard)`) while holding the ledger once
    /// (cr-ssc1-3); the members settle after the shard is written.
    fn reserve_shard(&self, payloads: &[FileHeader]) -> Result<Vec<FileHeader>> {
        let (wait_started, hold_started, mut ledger) = self.lock_for_claim();
        let mut members = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let mut member = payload.clone();
            if let Some((manifest, _)) = ledger.granted(payload) {
                Self::validate_against_grant(payload, manifest)?;
                // Contract v7 (D-F), manifest-key-display-text: the member
                // is named by its exact bytes, and the manifest is
                // authoritative for the name.
                member.relative_path.clone_from(&manifest.relative_path);
                member.raw_relative_path = manifest.raw_relative_path.clone();
            }
            members.push(member);
        }
        ledger.reserve_shard_members(payloads, self.lane)?;
        drop(ledger);
        self.note_claim(wait_started, hold_started, payloads.len(), payloads.len());
        Ok(members)
    }

    fn lock_for_claim(
        &self,
    ) -> (
        Option<std::time::Instant>,
        Option<std::time::Instant>,
        std::sync::MutexGuard<'_, NeedLedger>,
    ) {
        let wait_started = self.small_file_probe.as_ref().map(|p| p.start());
        let ledger = self.ledger();
        let hold_started = self.small_file_probe.as_ref().map(|p| p.start());
        (wait_started, hold_started, ledger)
    }

    fn note_claim(
        &self,
        wait_started: Option<std::time::Instant>,
        hold_started: Option<std::time::Instant>,
        members: usize,
        removed: usize,
    ) {
        if let (Some(probe), Some(wait_started), Some(hold_started)) =
            (&self.small_file_probe, wait_started, hold_started)
        {
            let hold = hold_started.elapsed();
            let wait = hold_started.duration_since(wait_started);
            probe.note_claim(SmallFileCarrier::Tcp, members, 1, removed, wait, hold);
        }
    }

    fn require_resume(&self) -> Result<&ResumeRecv> {
        self.resume.as_ref().ok_or_else(|| {
            eyre::Report::new(SessionFault::protocol_violation(
                "resume block record on the data plane of a non-resume session",
            ))
        })
    }

    /// otp-7b: validate one mid-record `FileBlock` against its grant —
    /// the path must hold a live resume grant on THIS lane (the first
    /// block opens it) and the block must stay inside the manifested
    /// size. The grant is closed only by its completion.
    /// Returns the grant's manifested size.
    fn check_block(&self, name: &EntryName, offset: u64, len: u64) -> Result<u64> {
        self.require_resume()?;
        let path = name.text.as_str();
        let header = self.ledger().activate_resume(name, self.lane)?;
        if offset.saturating_add(len) > header.size {
            return Err(eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "block record '{path}' overran its size: offset {offset} + {len} \
                     byte(s) > {}",
                    header.size
                ))
                .with_path(path),
            ));
        }
        Ok(header.size)
    }

    /// otp-7b: validate one `FileBlockComplete` against the grant it
    /// closes (straight from Granted for a zero-block record, or the
    /// Active record on this lane) — size, mtime, permissions, metadata.
    /// The grant settles after the finalization write, from its outcome.
    fn check_block_complete(
        &self,
        name: &EntryName,
        total_size: u64,
        mtime_seconds: i64,
        permissions: u32,
        windows_metadata: Option<&crate::generated::WindowsFileMetadata>,
    ) -> Result<()> {
        self.require_resume()?;
        let path = name.text.as_str();
        let header = self.ledger().resume_completing(name, self.lane)?;
        if total_size != header.size {
            return Err(eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "block record '{path}' completed at {total_size} byte(s), manifest \
                     promised {}",
                    header.size
                ))
                .with_path(path),
            ));
        }
        if mtime_seconds != header.mtime_seconds || permissions != header.permissions {
            return Err(eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "block-complete metadata for '{path}' changed after the manifest"
                ))
                .with_path(path),
            ));
        }
        crate::windows_metadata::validate_payload_against_manifest(
            windows_metadata,
            header.windows_metadata.as_ref(),
        )
        .map_err(|error| {
            eyre::Report::new(
                SessionFault::protocol_violation(format!(
                    "invalid Windows metadata for '{path}': {error:#}"
                ))
                .with_path(path),
            )
        })?;
        Ok(())
    }
}

/// The receive-side [`RecordWriter`]: the inner sink's writer plus the
/// ledger transition its terminator drives.
struct LedgerRecordWriter<'a> {
    inner: Box<dyn RecordWriter + 'a>,
    ledger: SharedNeedLedger,
    name: EntryName,
    lane: Lane,
}

#[async_trait]
impl RecordWriter for LedgerRecordWriter<'_> {
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.write(bytes).await
    }

    async fn write_from(
        &mut self,
        reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    ) -> Result<u64> {
        self.inner.write_from(reader).await
    }

    fn written(&self) -> u64 {
        self.inner.written()
    }

    async fn commit(self: Box<Self>) -> Result<SinkOutcome> {
        let outcome = self
            .inner
            .commit()
            .await
            .map_err(|e| super::tag_path(e, &self.name.text))?;
        // Completed if the writer committed; Failed if it was discarding
        // (a contained destination failure) — the ledger's final state
        // follows the sink outcome.
        self.ledger
            .lock()
            .expect("need ledger lock poisoned")
            .settle_file(&self.name, self.lane, outcome.file_failed(&self.name))?;
        Ok(outcome)
    }

    async fn abort(self: Box<Self>, reason: &str) -> Result<SinkOutcome> {
        let outcome = self
            .inner
            .abort(reason)
            .await
            .map_err(|e| super::tag_path(e, &self.name.text))?;
        self.ledger
            .lock()
            .expect("need ledger lock poisoned")
            .settle_file(&self.name, self.lane, true)?;
        Ok(outcome)
    }
}

#[async_trait]
impl TransferSink for NeedListSink {
    async fn hold_resume_partial(&self, name: &EntryName, total_size: u64) -> Result<()> {
        self.inner.hold_resume_partial(name, total_size).await
    }

    fn note_resume_baseline(
        &self,
        name: &EntryName,
        baseline: crate::remote::transfer::sink::ResumeBaseline,
    ) {
        self.inner.note_resume_baseline(name, baseline);
    }

    fn can_store_raw_names(&self) -> bool {
        self.inner.can_store_raw_names()
    }

    async fn write_payload(&self, payload: PreparedPayload) -> Result<SinkOutcome> {
        match &payload {
            PreparedPayload::File(header) => {
                let named = self.activate_file(header)?;
                let name = EntryName::of_header(&named);
                let outcome = self
                    .inner
                    .write_payload(PreparedPayload::File(named))
                    .await
                    .map_err(|e| super::tag_path(e, &name.text))?;
                self.ledger()
                    .settle_file(&name, self.lane, outcome.file_failed(&name))?;
                return Ok(outcome);
            }
            PreparedPayload::TarShard { .. } => {
                let PreparedPayload::TarShard {
                    headers,
                    data,
                    skipped,
                } = payload
                else {
                    unreachable!("matched TarShard above")
                };
                let members = self.reserve_shard(&headers)?;
                let outcome = self
                    .inner
                    .write_payload(PreparedPayload::TarShard {
                        headers: members.clone(),
                        data,
                        skipped,
                    })
                    .await?;
                self.ledger()
                    .settle_shard_members(&members, self.lane, |member| {
                        outcome.file_failed(member)
                    })?;
                return Ok(outcome);
            }
            // otp-7b: resume block records ride the data plane. A
            // mid-record block validates against its live grant (opened
            // on this lane by the first block); the completion closes the
            // grant, from its finalization outcome, and counts the
            // resumed file — all against the same ledger the in-stream
            // arms use inline. In a non-resume session both are
            // violations, never a silently-applied patch.
            PreparedPayload::FileBlock {
                name,
                offset,
                bytes,
            } => {
                let total_size = self.check_block(name, *offset, bytes.len() as u64)?;
                // cr-win-1: see `TransferSink::hold_resume_partial`.
                // cr-ecm21-1: a block that carries nothing — a keep-alive —
                // has nothing: the partial is had for bytes to land in it.
                if !bytes.is_empty() {
                    self.inner.hold_resume_partial(name, total_size).await?;
                }
            }
            PreparedPayload::FileBlockComplete {
                name,
                total_size,
                mtime_seconds,
                permissions,
                windows_metadata,
            } => {
                self.check_block_complete(
                    name,
                    *total_size,
                    *mtime_seconds,
                    *permissions,
                    windows_metadata.as_ref(),
                )?;
                let path = name.clone();
                let outcome = self
                    .inner
                    .write_payload(payload)
                    .await
                    .map_err(|e| super::tag_path(e, &path.text))?;
                // Settle and count only after the finalization write
                // landed — the same ordering the in-stream arms follow. A
                // file the sink contained as a per-file failure never
                // landed, so it is not a resumed file (D-2026-07-30-1).
                let failed = outcome.file_failed(&path);
                self.ledger().settle_resume(&path, self.lane, failed)?;
                if !failed {
                    self.resume
                        .as_ref()
                        .expect("check_block_complete verified resume is negotiated")
                        .resumed
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Ok(outcome);
            }
            // Send-side composite (otp-7b) — the wire never carries it,
            // so the receive pipeline can never produce one here.
            PreparedPayload::ResumeFile { .. } => {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    "composite ResumeFile payload on the data-plane receive",
                )));
            }
            // Send-side preparation outcome (ssc-4) — never a wire shape.
            PreparedPayload::Skipped(_) => {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    "skipped-preparation payload on the data-plane receive",
                )));
            }
        }
        // Tag the inner write's failure with the file it concerned
        // (otp-7b-2) where the payload names exactly one file.
        let path = match &payload {
            PreparedPayload::FileBlock { name, .. } => name.text.clone(),
            _ => unreachable!("every other shape returned above"),
        };
        self.inner
            .write_payload(payload)
            .await
            .map_err(|e| super::tag_path(e, &path))
    }

    /// Contract v7: open one whole-file record on this lane. The need
    /// moves Granted → Active here; its terminator (through the returned
    /// writer) settles it.
    async fn begin_record<'a>(&'a self, header: &FileHeader) -> Result<Box<dyn RecordWriter + 'a>> {
        let named = self.activate_file(header)?;
        let name = EntryName::of_header(&named);
        let inner = self
            .inner
            .begin_record(&named)
            .await
            .map_err(|e| super::tag_path(e, &name.text))?;
        Ok(Box::new(LedgerRecordWriter {
            inner,
            ledger: Arc::clone(&self.ledger),
            name,
            lane: self.lane,
        }))
    }

    /// Contract v7: a SKIP record — Granted → Failed, or a violation.
    async fn skip_record(&self, name: &EntryName, reason: &str) -> Result<SinkOutcome> {
        // manifest-key-display-text: the record names its entry by its
        // exact bytes; the manifest's own name is the one reported.
        let name = self
            .ledger()
            .granted(name)
            .map_or_else(|| name.clone(), |(header, _)| EntryName::of_header(header));
        self.ledger().skip(&name)?;
        // cr-ecm25-6, cr-ecm26-6: and the skip goes on to the sink it wraps,
        // whose own skip forgets what it noted for the file: settled here
        // alone, a resumed file's baseline stayed.
        self.inner.skip_record(&name, reason).await
    }

    fn forget_resume(&self, name: &EntryName) {
        self.inner.forget_resume(name);
    }

    /// Contract v7: a failed BLOCK_COMPLETE — the resume grant (Granted,
    /// or Active on this lane) → Failed; the partial stays unstamped.
    async fn fail_resume_record(&self, name: &EntryName, reason: &str) -> Result<SinkOutcome> {
        self.require_resume()?;
        // manifest-key-display-text: the manifest's own name is reported.
        let name = self
            .ledger()
            .resume_completing(name, self.lane)
            .map(|header| EntryName::of_header(&header))?;
        self.ledger().settle_resume(&name, self.lane, true)?;
        // cr-ecm22-5: and the sink it wraps is told, to let go of the
        // partial it holds: it never was, and kept it open.
        self.inner.fail_resume_record(&name, reason).await
    }

    fn for_lane(&self, epoch: u32, socket_id: u32) -> Option<Arc<dyn TransferSink>> {
        Some(Arc::new(self.with_lane(epoch, socket_id)))
    }

    async fn finish(&self) -> Result<()> {
        self.inner.finish().await
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::transfer::source::FsTransferSource;
    use tempfile::tempdir;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn terminal_probe_totals_saturate_and_include_every_retained_probe() {
        let first = StreamProbe::new(StreamId(1));
        first.record_bytes(u64::MAX - 5);
        first.add_write_blocked(u64::MAX - 7);
        let removed = StreamProbe::new(StreamId(2));
        removed.record_bytes(10);
        removed.add_write_blocked(20);
        let terminal_add = StreamProbe::new(StreamId(3));

        assert_eq!(
            terminal_probe_totals(&[first, removed, terminal_add]),
            TerminalProbeTotals {
                payload_bytes: u64::MAX,
                blocked_ns: u64::MAX,
                streams: 3,
            }
        );
    }

    /// The grant starts at the canonical receiver-bounded floor without
    /// consulting manifest shape and carries two independent credentials.
    #[tokio::test]
    async fn responder_grant_uses_receiver_bounded_floor_with_16_byte_tokens() {
        let rdp = prepare_responder_data_plane(loopback_v4(), None)
            .await
            .expect("bind loopback data plane");
        let grant = rdp.grant();
        assert_eq!(
            grant.initial_streams as usize,
            receiver_initial_streams(None),
            "epoch 0 is the conservative default floor"
        );
        assert_eq!(grant.session_token.len(), SUB_TOKEN_LEN);
        assert_eq!(grant.epoch0_sub_token.len(), SUB_TOKEN_LEN);
        assert_ne!(
            grant.session_token, grant.epoch0_sub_token,
            "session token and epoch-0 sub-token are independent credentials"
        );
        assert_ne!(grant.tcp_port, 0, "a real ephemeral port is granted");
    }

    /// A control connection's local address on the IPv4 loopback, at the
    /// daemon's default port (the port must not carry over).
    fn loopback_v4() -> SocketAddr {
        SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 9031))
    }

    /// An address of this machine that is not a loopback, or `None` when it
    /// has none with a route out: the address the system would send from
    /// toward TEST-NET-1. A UDP connect sends nothing.
    fn non_loopback_local_ip() -> Option<std::net::IpAddr> {
        let socket = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        socket
            .connect((std::net::Ipv4Addr::new(192, 0, 2, 1), 9))
            .ok()?;
        let ip = socket.local_addr().ok()?.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
    }

    /// data-plane-binds-all-addresses: a session's data-plane listener is
    /// bound to the address its control connection arrived on — the
    /// loopback for a session that arrived on the loopback — on a port of
    /// its own, never to every address. Asserted on the bound listener
    /// itself, for the IPv4 loopback, the IPv6 loopback and an address of
    /// this machine that is neither (each skipped, loudly, where the
    /// machine has no such address).
    #[tokio::test]
    async fn a_session_data_plane_listens_only_where_its_control_connection_arrived() {
        let mut arrivals = vec![loopback_v4()];
        if std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_ok() {
            arrivals.push(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 9031)));
        } else {
            eprintln!("SKIPPED (IPv6 case only): this machine cannot bind ::1");
        }
        match non_loopback_local_ip() {
            Some(ip) => arrivals.push(SocketAddr::new(ip, 9031)),
            None => eprintln!(
                "SKIPPED (non-loopback case only): this machine has no non-loopback \
                 address with a route out"
            ),
        }
        for control_local in arrivals {
            let rdp = prepare_responder_data_plane(control_local, None)
                .await
                .unwrap_or_else(|| panic!("data plane binds on {control_local}"));
            let bound = rdp.local_addr();
            assert_eq!(
                bound.ip(),
                control_local.ip(),
                "the data plane listens where its session arrived ({control_local}), \
                 not on {bound}"
            );
            assert_ne!(bound.port(), control_local.port(), "a port of its own");
            assert_eq!(u32::from(bound.port()), rdp.grant().tcp_port);
        }
    }

    /// What the listener binds, from the control connection's local
    /// address: the same IP on port 0. An IPv4 client of a dual-stack
    /// listener arrives on an IPv4-mapped address and gets the plain IPv4
    /// address; an IPv6 address keeps its scope; the unspecified address
    /// in either family is never bound.
    #[test]
    fn data_plane_bind_addr_keeps_the_arrival_ip_and_never_every_address() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let lan = Ipv4Addr::new(192, 168, 1, 5);
        assert_eq!(
            data_plane_bind_addr(SocketAddr::from((lan, 9031))),
            Some(SocketAddr::from((lan, 0)))
        );
        assert_eq!(
            data_plane_bind_addr(SocketAddr::from((lan.to_ipv6_mapped(), 9031))),
            Some(SocketAddr::from((lan, 0))),
            "an IPv4-mapped arrival binds the plain IPv4 address"
        );
        let link_local = SocketAddrV6::new("fe80::1".parse().unwrap(), 9031, 0, 3);
        assert_eq!(
            data_plane_bind_addr(SocketAddr::V6(link_local)),
            Some(SocketAddr::V6(SocketAddrV6::new(*link_local.ip(), 0, 0, 3))),
            "an IPv6 arrival keeps its scope"
        );
        for every in [
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 9031)),
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 9031)),
            SocketAddr::from((Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(), 9031)),
        ] {
            assert_eq!(data_plane_bind_addr(every), None, "{every}");
        }
    }

    /// A data plane that cannot bind where its session arrived is not
    /// opened anywhere else: prepare yields nothing, so the responder
    /// grants no data plane and the session rides the in-stream carrier
    /// (the session-level half is in `transfer_session::tests`). The
    /// unspecified address is refused before any bind.
    #[tokio::test]
    async fn a_data_plane_that_cannot_bind_where_its_session_arrived_is_not_opened() {
        // TEST-NET-1 (RFC 5737): no machine owns it, so it will not bind.
        let unowned = std::net::Ipv4Addr::new(192, 0, 2, 1);
        if std::net::TcpListener::bind((unowned, 0)).is_ok() {
            eprintln!(
                "SKIPPED (bind-failure case only): this machine binds {unowned}, so it \
                 cannot stand for an address that will not bind"
            );
        } else {
            assert!(
                prepare_responder_data_plane(SocketAddr::from((unowned, 9031)), None)
                    .await
                    .is_none(),
                "an address that will not bind opens no data plane"
            );
        }
        assert!(
            prepare_responder_data_plane(
                SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 9031)),
                None
            )
            .await
            .is_none(),
            "the unspecified address opens no data plane"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn receive_finish_reaps_siblings_before_returning_first_error() {
        use crate::remote::transfer::sink::NullSink;

        let mut receives = JoinSet::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_task = Arc::clone(&entered);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_task = Arc::clone(&dropped);
        receives.spawn(async move {
            let _drop_flag = DropFlag(dropped_task);
            entered_task.notify_one();
            std::future::pending::<()>().await;
            Ok(SinkOutcome::default())
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("pending receive task entered");
        receives.spawn(async { Err(eyre::eyre!("injected receive failure")) });

        let mut run = InitiatorReceivePlaneRun {
            receives,
            host: String::new(),
            tcp_port: 0,
            session_token: Vec::new(),
            sink: Arc::new(NullSink::new()),
            progress: None,
            trace: false,
            phase_trace: None,
            small_file_probe: None,
            stall: ReceiveStall {
                owed: SessionOwed::new(NeedLedger::default().owed_bytes()),
                limit: crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT,
            },
            ended: SinkOutcome::default(),
            trip: WorkerTrip::new(),
            failure: None,
        };
        let error = match run.finish().await {
            Err(error) => error,
            Ok(_) => panic!("first receive failure must surface"),
        };
        assert!(format!("{error:#}").contains("injected receive failure"));
        assert!(
            dropped.load(Ordering::SeqCst),
            "sibling receive task must be destroyed before finish returns"
        );
    }

    #[tokio::test]
    async fn source_queue_surfaces_the_pipeline_worker_error() {
        let tmp = tempdir().unwrap();
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(tmp.path().to_path_buf()));
        let (payload_tx, payload_rx) = mpsc::channel(1);
        drop(payload_rx);
        let pipeline = AbortOnDrop::new(tokio::spawn(async {
            Err::<ElasticPipelineOutcome, _>(eyre::eyre!("injected source worker failure"))
        }));
        let (control, _commands) = ElasticPipelineControl::channel();
        let plane = SourceDataPlane {
            payload_tx: Some(payload_tx),
            control: Some(control),
            pipeline: tokio::sync::Mutex::new(HeldPipeline::running(pipeline)),
            tuner: None,
            resize_rx: None,
            dial: TransferDial::conservative().shared(),
            next_member_id: AtomicU32::new(1),
            source,
            session_token: Vec::new(),
            pool: Arc::new(BufferPool::for_data_plane(
                crate::buffer::DATA_PLANE_BUFFER_FLOOR,
                1,
            )),
            trace: false,
            sockets: SourceSockets::Dial {
                host: "127.0.0.1".into(),
                tcp_port: 0,
            },
            phase_trace: None,
            terminal_probes: None,
            small_file_probe: None,
            queue_trace_armed: AtomicBool::new(false),
        };

        let error = plane
            .queue(TransferPayload::File(FileHeader {
                relative_path: "unused.bin".into(),
                ..Default::default()
            }))
            .await
            .expect_err("closed payload queue must surface its worker failure");
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("injected source worker failure"),
            "worker cause was replaced by a queue symptom: {rendered}"
        );
    }

    #[tokio::test]
    async fn source_close_surfaces_a_worker_error_that_won_the_seal_race() {
        let tmp = tempdir().unwrap();
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(tmp.path().to_path_buf()));
        let (payload_tx, _payload_rx) = mpsc::channel(1);
        let pipeline = AbortOnDrop::new(tokio::spawn(async {
            Err::<ElasticPipelineOutcome, _>(
                eyre::Report::new(FaultedPath("big.bin".into()))
                    .wrap_err("injected early worker failure"),
            )
        }));
        let (control, commands) = ElasticPipelineControl::channel();
        drop(commands);
        let mut plane = SourceDataPlane {
            payload_tx: Some(payload_tx),
            control: Some(control),
            pipeline: tokio::sync::Mutex::new(HeldPipeline::running(pipeline)),
            tuner: None,
            resize_rx: None,
            dial: TransferDial::conservative().shared(),
            next_member_id: AtomicU32::new(1),
            source,
            session_token: Vec::new(),
            pool: Arc::new(BufferPool::for_data_plane(
                crate::buffer::DATA_PLANE_BUFFER_FLOOR,
                1,
            )),
            trace: false,
            sockets: SourceSockets::Dial {
                host: "127.0.0.1".into(),
                tcp_port: 0,
            },
            phase_trace: None,
            terminal_probes: None,
            small_file_probe: None,
            queue_trace_armed: AtomicBool::new(false),
        };

        let error = plane
            .close_payloads_preserving_pipeline_error()
            .await
            .expect_err("the worker cause must replace the failed Seal symptom");
        let fault = error
            .downcast_ref::<SessionFault>()
            .expect("the worker cause becomes a structured data-plane fault");
        assert_eq!(fault.relative_path.as_deref(), Some("big.bin"));
        assert!(fault.message.contains("injected early worker failure"));
        assert!(!fault.message.contains("before it was sealed"));
    }

    /// A SOURCE send plane over a real elastic pipeline of one worker, as
    /// [`start_source_data_plane`] builds it once its sockets are up (a
    /// sink that writes nowhere stands for the socket). Each payload's
    /// preparation waits for a permit of the gate returned, then fails —
    /// as a read of a source that hung and gave up would — when `fail`,
    /// and succeeds otherwise.
    fn gated_source_plane(fail: bool) -> (SourceDataPlane, Arc<tokio::sync::Semaphore>) {
        use crate::remote::transfer::sink::NullSink;
        use crate::remote::transfer::source::{OpenedSourceFile, SourceScan, Unreadable};

        struct GatedPrepare {
            root: PathBuf,
            gate: Arc<tokio::sync::Semaphore>,
            fail: bool,
        }

        #[async_trait]
        impl TransferSource for GatedPrepare {
            fn scan(
                &self,
                _filter: Option<crate::fs_enum::FileFilter>,
                _unreadable_paths: Arc<StdMutex<Vec<Unreadable>>>,
            ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
                unreachable!("a send plane never scans")
            }

            async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
                self.gate.acquire().await?.forget();
                if self.fail {
                    return Err(eyre::Report::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "a read of the source that never returned",
                    ))
                    .wrap_err("injected send worker fault"));
                }
                match payload {
                    TransferPayload::File(header) => Ok(PreparedPayload::File(header)),
                    _ => unreachable!("only files are queued here"),
                }
            }

            async fn open_file(&self, _header: &FileHeader) -> Result<OpenedSourceFile> {
                unreachable!("a send plane opens nothing itself")
            }

            fn root(&self) -> &Path {
                &self.root
            }
        }

        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let source: Arc<dyn TransferSource> = Arc::new(GatedPrepare {
            root: std::env::temp_dir(),
            gate: Arc::clone(&gate),
            fail,
        });
        let (payload_tx, payload_rx) = mpsc::channel(1);
        let (control, commands) = ElasticPipelineControl::channel();
        let probes: SharedStreamProbes = Arc::new(StdMutex::new(StreamProbeRegistry::default()));
        let pipeline_source = Arc::clone(&source);
        let pipeline = AbortOnDrop::new(tokio::spawn(async move {
            execute_sink_pipeline_elastic(
                pipeline_source,
                vec![SinkMember::new(StreamId(0), Arc::new(NullSink::new()))],
                payload_rx,
                1,
                None,
                Some(commands),
                probes,
            )
            .await
        }));
        let plane = SourceDataPlane {
            payload_tx: Some(payload_tx),
            control: Some(control),
            pipeline: tokio::sync::Mutex::new(HeldPipeline::running(pipeline)),
            tuner: None,
            resize_rx: None,
            dial: TransferDial::conservative().shared(),
            next_member_id: AtomicU32::new(1),
            source,
            session_token: Vec::new(),
            pool: Arc::new(BufferPool::for_data_plane(
                crate::buffer::DATA_PLANE_BUFFER_FLOOR,
                1,
            )),
            trace: false,
            sockets: SourceSockets::Dial {
                host: "127.0.0.1".into(),
                tcp_port: 0,
            },
            phase_trace: None,
            terminal_probes: None,
            small_file_probe: None,
            queue_trace_armed: AtomicBool::new(false),
        };
        (plane, gate)
    }

    /// cr-r49-3 (rewrites cr-r46-3's
    /// `a_send_pipeline_that_stops_ends_the_sources_wait_on_the_control_lane`:
    /// the source's waits no longer each race the payload queue closing;
    /// the whole send half races this signal). A send worker that fails —
    /// a payload it could not prepare — says so to every wait of the source
    /// at once, before the payload queue is sealed and after it (a resize
    /// settling then: a closed queue cannot tell a failure from the end),
    /// and the plane then gives the worker's own error, structured. A
    /// running pipeline, one that ends cleanly and one its owner aborts say
    /// nothing.
    #[tokio::test(start_paused = true)]
    async fn a_send_worker_that_fails_tells_every_wait_before_and_after_the_seal() {
        use crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT;
        let file = |name: &str| {
            TransferPayload::File(FileHeader {
                relative_path: name.into(),
                ..Default::default()
            })
        };

        for sealed in [false, true] {
            let (mut plane, gate) = gated_source_plane(true);
            let failed = plane.worker_failed();
            plane.queue(file("a.bin")).await.expect("queued");
            assert!(
                tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, failed.wait())
                    .await
                    .is_err(),
                "a running send pipeline is not a failure (sealed: {sealed})"
            );
            if sealed {
                plane.close_payloads().expect("sealed");
            }
            gate.add_permits(1);
            let started = tokio::time::Instant::now();
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT, failed.wait())
                .await
                .unwrap_or_else(|_| panic!("the worker's failure is told (sealed: {sealed})"));
            assert_eq!(started.elapsed(), std::time::Duration::ZERO, "at once");
            let error = plane.stopped_error().await;
            let fault = error
                .downcast_ref::<SessionFault>()
                .expect("a data-plane fault");
            assert_eq!(fault.code, Code::DataPlaneFailed);
            assert_eq!(
                fault.io_kind,
                Some(std::io::ErrorKind::TimedOut),
                "{error:#}"
            );
            plane.abort_and_join().await;
        }

        let (mut plane, gate) = gated_source_plane(false);
        let failed = plane.worker_failed();
        plane.queue(file("b.bin")).await.expect("queued");
        gate.add_permits(1);
        plane.close_payloads().expect("sealed");
        plane
            .control
            .as_ref()
            .expect("control")
            .finish()
            .expect("finished");
        drain_send_pipeline_outcome(&plane.pipeline)
            .await
            .expect("joined once")
            .expect("a clean end");
        assert!(
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, failed.wait())
                .await
                .is_err(),
            "a pipeline that ended cleanly is not a failure"
        );

        let (mut plane, _gate) = gated_source_plane(false);
        let failed = plane.worker_failed();
        plane.queue(file("c.bin")).await.expect("queued");
        plane.abort_and_join().await;
        assert!(
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, failed.wait())
                .await
                .is_err(),
            "a pipeline its owner aborted is not a failure"
        );
    }

    /// A SOURCE send plane over `pipeline` alone, as
    /// [`start_source_data_plane`] holds it.
    fn plane_over(pipeline: AbortOnDrop<Result<ElasticPipelineOutcome>>) -> SourceDataPlane {
        let (payload_tx, _payload_rx) = mpsc::channel(1);
        let (control, _commands) = ElasticPipelineControl::channel();
        SourceDataPlane {
            payload_tx: Some(payload_tx),
            control: Some(control),
            pipeline: tokio::sync::Mutex::new(HeldPipeline::running(pipeline)),
            tuner: None,
            resize_rx: None,
            dial: TransferDial::conservative().shared(),
            next_member_id: AtomicU32::new(1),
            source: Arc::new(FsTransferSource::new(std::env::temp_dir())),
            session_token: Vec::new(),
            pool: Arc::new(BufferPool::for_data_plane(
                crate::buffer::DATA_PLANE_BUFFER_FLOOR,
                1,
            )),
            trace: false,
            sockets: SourceSockets::Dial {
                host: "127.0.0.1".into(),
                tcp_port: 0,
            },
            phase_trace: None,
            terminal_probes: None,
            small_file_probe: None,
            queue_trace_armed: AtomicBool::new(false),
        }
    }

    /// cr-r49-3: the send pipeline is joined where it is held. A drain the
    /// session stops waiting for — a worker's failure ends every wait of
    /// the source, a drain among them — leaves the pipeline and its first
    /// error for the next caller; it used to be moved out and aborted with
    /// the drain, and the session was told only that the pipeline was
    /// missing.
    #[tokio::test(start_paused = true)]
    async fn a_drain_the_session_stops_waiting_for_leaves_the_pipeline_and_its_error() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let plane = plane_over(AbortOnDrop::new(tokio::spawn(async move {
            let _ = released.await;
            Err::<ElasticPipelineOutcome, _>(
                eyre::Report::new(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "no write progress",
                ))
                .wrap_err("writing payload"),
            )
        })));
        {
            let drain = plane.stopped_error();
            tokio::pin!(drain);
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), &mut drain)
                    .await
                    .is_err(),
                "the pipeline has not ended yet"
            );
        }
        release.send(()).expect("the pipeline still runs");
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), plane.stopped_error())
            .await
            .expect("the pipeline is still there to be joined");
        let fault = error
            .downcast_ref::<SessionFault>()
            .expect("a data-plane fault");
        assert_eq!(
            fault.io_kind,
            Some(std::io::ErrorKind::TimedOut),
            "the worker's own error, not a missing pipeline: {error:#}"
        );
    }

    /// send-worker-cause-lost: a failed send pipeline's cause is given to
    /// every asker, not to the first alone. The first to join it is one step
    /// of the source's send half, which the session stops waiting for when
    /// the worker's failure is told — and what that step had been given went
    /// with it: the session, asking again, was told only that the pipeline
    /// was missing ("data-plane send pipeline handle missing after payload
    /// queue closed"), and a seal's failure was told as the seal's. Seen
    /// once in a whole-suite run, where the machine was busy enough for the
    /// race to fall that way.
    #[tokio::test(start_paused = true)]
    async fn a_cause_given_to_an_asker_the_session_stopped_waiting_for_is_given_again() {
        let failing = || {
            AbortOnDrop::new(tokio::spawn(async move {
                Err::<ElasticPipelineOutcome, _>(
                    eyre::Report::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "no write progress",
                    ))
                    .wrap_err("writing payload"),
                )
            }))
        };
        let the_cause = |error: &eyre::Report, asked: &str| {
            let fault = error
                .downcast_ref::<SessionFault>()
                .unwrap_or_else(|| panic!("{asked}: a data-plane fault: {error:#}"));
            assert_eq!(fault.code, Code::DataPlaneFailed, "{asked}");
            assert_eq!(
                fault.io_kind,
                Some(std::io::ErrorKind::TimedOut),
                "{asked}: the worker's own error, not a missing pipeline: {error:#}"
            );
            assert!(
                format!("{error:#}").contains("writing payload"),
                "{asked}: {error:#}"
            );
        };

        // The first asker joins the pipeline and is given its failure; the
        // session stops waiting for it, and what it held is dropped.
        let plane = plane_over(failing());
        let first = plane.stopped_error().await;
        the_cause(&first, "the first asker");
        drop(first);
        for asked in ["asked again", "and again"] {
            let again =
                tokio::time::timeout(std::time::Duration::from_secs(1), plane.stopped_error())
                    .await
                    .expect("answered at once");
            the_cause(&again, asked);
        }

        // The same for a seal that fails after the pipeline was joined: the
        // worker's failure, not the seal's symptom.
        let mut plane = plane_over(failing());
        drop(plane.stopped_error().await);
        plane.control = None;
        let sealed = plane
            .close_payloads_preserving_pipeline_error()
            .await
            .expect_err("a seal with no control lane fails");
        the_cause(&sealed, "the seal");

        // A pipeline that ended cleanly keeps nothing: asked again, it is
        // gone, and that is said.
        let plane = plane_over(AbortOnDrop::new(tokio::spawn(async move {
            Ok::<ElasticPipelineOutcome, eyre::Report>(ElasticPipelineOutcome {
                outcome: crate::remote::transfer::SinkOutcome::default(),
                logical_count: 1,
            })
        })));
        drop(plane.stopped_error().await);
        let gone = plane.stopped_error().await;
        assert!(
            format!("{gone:#}").contains("handle missing"),
            "nothing was kept of a clean end: {gone:#}"
        );
    }

    /// cr-r49-3: a receive plane that has collected its first worker's
    /// failure at `finish` and is still reaping the others keeps that
    /// failure: a session that stops waiting there (a worker's failure ends
    /// every wait) is given it by `failed` — not a sibling's cancellation,
    /// nor nothing at all.
    #[tokio::test(flavor = "current_thread")]
    async fn a_finish_the_session_stops_waiting_for_keeps_the_first_failure() {
        let mut receives: JoinSet<Result<SinkOutcome>> = JoinSet::new();
        receives.spawn(async {
            std::future::pending::<()>().await;
            Ok(SinkOutcome::default())
        });
        receives.spawn(async {
            Err(eyre::Report::new(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "early eof",
            ))
            .wrap_err("injected receive failure"))
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let ledger: SharedNeedLedger = Arc::default();
        let mut run = initiator_plane(receives, &ledger, WorkerTrip::new());
        {
            let finish = run.finish();
            tokio::pin!(finish);
            // One turn: the failure is collected, its sibling not yet reaped.
            let finished = tokio::select! {
                biased;
                _ = &mut finish => true,
                () = std::future::ready(()) => false,
            };
            assert!(!finished, "finish reaps the sibling before it returns");
        }
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), run.failed())
            .await
            .expect("the kept failure is given at once");
        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)),
            "the first worker's own failure: {error:#}"
        );
        run.abort_and_join().await;
    }

    /// A socket of a SOURCE to a responder's data plane, connected and
    /// presenting `session_token ‖ sub_token`.
    async fn dial_responder(grant: &DataPlaneGrant, sub_token: &[u8]) -> TcpStream {
        use tokio::io::AsyncWriteExt;
        let mut socket = TcpStream::connect(("127.0.0.1", grant.tcp_port as u16))
            .await
            .expect("dial the data plane");
        let mut credential = grant.session_token.clone();
        credential.extend_from_slice(sub_token);
        socket.write_all(&credential).await.expect("credential");
        socket
    }

    fn is_early_eof(error: &eyre::Report) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
        })
    }

    /// cr-r49-3: the responder's accept loop watches the receive workers it
    /// has started while it waits for the rest of its first sockets. A
    /// worker that fails there — its socket closed before its END, as a
    /// source that gave it up would close it — ends the plane at once with
    /// that worker's failure; it was met only once the last first socket
    /// had come, or the accept had timed out (thirty seconds; bounded here
    /// by ten).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worker_that_fails_while_the_first_sockets_are_accepted_ends_the_plane() {
        let rdp = prepare_responder_data_plane(loopback_v4(), None)
            .await
            .expect("bind loopback data plane");
        assert!(rdp.initial_streams() >= 2, "more than one first socket");
        let grant = rdp.grant();
        let ledger: SharedNeedLedger = Arc::default();
        let mut plane = DestRecvPlane::Responder(rdp.spawn(
            need_list_sink(&ledger),
            None,
            None,
            None,
            production_stall(&ledger),
        ));
        let failed = plane.worker_failed();
        drop(dial_responder(&grant, &grant.epoch0_sub_token).await);
        let started = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(10), failed.wait())
            .await
            .expect("the worker's failure is told to the session's waits");
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), plane.failed())
            .await
            .expect("the plane gives the failure without waiting for its other first sockets");
        assert!(is_early_eof(&error), "the worker's own failure: {error:#}");
        assert!(started.elapsed() < DATA_PLANE_ACCEPT_TIMEOUT / 3);
        plane.abort_and_join().await;
    }

    /// cr-r49-3: the same while the accept loop reads a resize socket's
    /// credential: a first socket's worker that fails then ends the plane
    /// at once; it was met only once the credential had come or its read
    /// had timed out (fifteen seconds; bounded here by ten).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worker_that_fails_while_a_resize_credential_is_read_ends_the_plane() {
        let rdp = prepare_responder_data_plane(loopback_v4(), None)
            .await
            .expect("bind loopback data plane");
        let initial = rdp.initial_streams();
        let grant = rdp.grant();
        let ledger: SharedNeedLedger = Arc::default();
        let run = rdp.spawn(
            need_list_sink(&ledger),
            None,
            None,
            None,
            production_stall(&ledger),
        );
        let mut first = Vec::new();
        for _ in 0..initial {
            first.push(dial_responder(&grant, &grant.epoch0_sub_token).await);
        }
        assert!(run.arm(1, generate_sub_token().expect("sub-token")));
        let mut plane = DestRecvPlane::Responder(run);
        // The resize socket comes and says nothing; the accept loop takes
        // it and waits for its credential.
        let _silent = TcpStream::connect(("127.0.0.1", grant.tcp_port as u16))
            .await
            .expect("dial the resize socket");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(first.remove(0));
        let started = std::time::Instant::now();
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), plane.failed())
            .await
            .expect("the plane gives the failure without waiting for the credential");
        assert!(is_early_eof(&error), "the worker's own failure: {error:#}");
        assert!(started.elapsed() < DATA_PLANE_TOKEN_TIMEOUT / 3);
        plane.abort_and_join().await;
    }

    /// cr-r49-3: the responder's accept loop failing on its own — a socket
    /// that presents a credential nobody was given — is the plane's failure
    /// too: the session's waits are told, though no receive worker failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_accept_loop_that_fails_tells_the_sessions_waits() {
        let rdp = prepare_responder_data_plane(loopback_v4(), None)
            .await
            .expect("bind loopback data plane");
        let grant = rdp.grant();
        let ledger: SharedNeedLedger = Arc::default();
        let mut plane = DestRecvPlane::Responder(rdp.spawn(
            need_list_sink(&ledger),
            None,
            None,
            None,
            production_stall(&ledger),
        ));
        let failed = plane.worker_failed();
        let wrong = vec![0u8; grant.epoch0_sub_token.len()];
        let _refused = dial_responder(&grant, &wrong).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), failed.wait())
            .await
            .expect("the accept loop's failure is told to the session's waits");
        let error = plane.failed().await;
        let fault = error
            .downcast_ref::<SessionFault>()
            .expect("a data-plane fault");
        assert_eq!(fault.code, Code::DataPlaneFailed);
        plane.abort_and_join().await;
    }

    /// cr-r49-3: a worker that panics tells the session's waits (its task
    /// ends with no error to look at); one that is dropped — aborted at the
    /// session's end — does not.
    #[tokio::test]
    async fn a_worker_that_panics_tells_and_one_dropped_does_not() {
        let trip = WorkerTrip::new();
        let failed = trip.watch();
        let dropped = TripOnPanic(trip.clone());
        drop(dropped);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), failed.wait())
                .await
                .is_err(),
            "a worker dropped is not a failure"
        );
        let held = trip.clone();
        let panicked = tokio::spawn(async move {
            let _on_panic = TripOnPanic(held);
            panic!("injected worker panic");
        })
        .await;
        assert!(panicked.is_err_and(|join| join.is_panic()));
        tokio::time::timeout(std::time::Duration::from_secs(1), failed.wait())
            .await
            .expect("a worker that panicked is told");
    }

    /// review otp-4b-1 F1: the data-plane receive must enforce the same
    /// need-list contract the in-stream carrier does inline. A path not
    /// granted, a duplicate delivery, and a resume block record
    /// (non-resume session) all fault; a granted path claims once.
    #[tokio::test]
    async fn need_list_sink_enforces_membership_and_rejects_blocks() {
        use crate::remote::transfer::sink::NullSink;

        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "a.txt".to_string(),
                ..Default::default()
            },
            false,
        );
        let sink = NeedListSink::new(Arc::new(NullSink::new()), Arc::clone(&ledger), None, None);

        let file = |path: &str| {
            PreparedPayload::File(FileHeader {
                relative_path: path.to_string(),
                ..Default::default()
            })
        };

        // Metadata that was absent from the manifest is rejected before the
        // need is activated, so no sink can publish success.
        let err = sink
            .write_payload(PreparedPayload::File(FileHeader {
                relative_path: "a.txt".to_string(),
                windows_metadata: Some(crate::generated::WindowsFileMetadata {
                    file_attributes: 0,
                    named_streams: vec![],
                }),
                ..Default::default()
            }))
            .await
            .expect_err("metadata mismatch must fault before claim");
        assert!(format!("{err:#}").contains("Windows metadata"));
        assert_eq!(ledger.lock().unwrap().open_count(), 1, "still granted");

        // Off-need-list path faults with a SessionFault.
        let err = sink
            .write_payload(file("evil.txt"))
            .await
            .expect_err("off-need-list path must fault");
        assert!(
            err.downcast_ref::<SessionFault>().is_some(),
            "off-list rejection is a SessionFault: {err:#}"
        );

        // Granted need claims exactly once; a duplicate then faults.
        sink.write_payload(file("a.txt"))
            .await
            .expect("granted need writes");
        assert_eq!(
            ledger.lock().unwrap().open_count(),
            0,
            "a delivered need is no longer open"
        );
        let _ = sink
            .write_payload(file("a.txt"))
            .await
            .expect_err("duplicate delivery must fault");

        // Resume block records are rejected in a non-resume session.
        let _ = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("a.txt".to_string()),
                total_size: 0,
                mtime_seconds: 0,
                permissions: 0,
                windows_metadata: None,
            })
            .await
            .expect_err("resume block on a non-resume session must fault");
    }

    /// otp-7b: the data-plane receive enforces the resume grant
    /// contract with the same strictness the in-stream
    /// `claim_resume_record` applies — blocks validate against a live
    /// grant and the manifested size, completion claims exactly once
    /// and counts, ungranted paths and wrong sizes fault, and a
    /// whole-file delivery for a resume-flagged grant is rejected.
    /// Contract v7 adds: blocks and the completion must stay on the
    /// socket that opened the record.
    #[tokio::test]
    async fn need_list_sink_enforces_the_resume_grant_contract() {
        use crate::remote::transfer::sink::NullSink;

        let ledger: SharedNeedLedger = Arc::default();
        {
            let mut l = ledger.lock().unwrap();
            l.grant(
                FileHeader {
                    relative_path: "part.bin".to_string(),
                    size: 100,
                    ..Default::default()
                },
                true,
            );
            l.grant(
                FileHeader {
                    relative_path: "plain.txt".to_string(),
                    ..Default::default()
                },
                false,
            );
        }
        let resumed = Arc::new(AtomicU64::new(0));
        let base = NeedListSink::new(
            Arc::new(NullSink::new()),
            Arc::clone(&ledger),
            Some(ResumeRecv {
                resumed: Arc::clone(&resumed),
            }),
            None,
        );
        let sink = base.with_lane(0, 0);
        let other_socket = base.with_lane(0, 1);

        // A whole-file record for the resume-flagged grant bypasses the
        // hash choreography — rejected (review otp-7a F3 parity).
        let _ = sink
            .write_payload(PreparedPayload::File(FileHeader {
                relative_path: "part.bin".to_string(),
                ..Default::default()
            }))
            .await
            .expect_err("file record for a resume-flagged grant must fault");

        // A block for an ungranted path faults.
        let _ = sink
            .write_payload(PreparedPayload::FileBlock {
                name: crate::entry_name::EntryName::from("plain.txt".to_string()),
                offset: 0,
                bytes: vec![0u8; 4],
            })
            .await
            .expect_err("block for a non-resume-granted path must fault");

        // A block overrunning the manifested size faults.
        let _ = sink
            .write_payload(PreparedPayload::FileBlock {
                name: crate::entry_name::EntryName::from("part.bin".to_string()),
                offset: 90,
                bytes: vec![0u8; 20],
            })
            .await
            .expect_err("block overrunning the manifest size must fault");

        // In-bounds blocks pass and do NOT close the grant.
        sink.write_payload(PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("part.bin".to_string()),
            offset: 0,
            bytes: vec![0u8; 50],
        })
        .await
        .expect("in-bounds block writes");
        assert_eq!(
            ledger.lock().unwrap().open_resume_count(),
            1,
            "a mid-record block must not close the resume grant"
        );
        assert_eq!(resumed.load(Ordering::Relaxed), 0);

        // Contract v7 (A5): a block or completion for this record on
        // another socket is a violation at the first misplaced record.
        let cross = other_socket
            .write_payload(PreparedPayload::FileBlock {
                name: crate::entry_name::EntryName::from("part.bin".to_string()),
                offset: 50,
                bytes: vec![0u8; 10],
            })
            .await
            .expect_err("a block on another socket must fault");
        assert!(format!("{cross:#}").contains("socket 0"), "{cross:#}");
        let cross = other_socket
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("part.bin".to_string()),
                total_size: 100,
                mtime_seconds: 0,
                permissions: 0,
                windows_metadata: None,
            })
            .await
            .expect_err("a completion on another socket must fault");
        assert!(format!("{cross:#}").contains("socket 0"), "{cross:#}");

        // A completion at the wrong size faults.
        let _ = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("part.bin".to_string()),
                total_size: 99,
                mtime_seconds: 0,
                permissions: 0,
                windows_metadata: None,
            })
            .await
            .expect_err("completion at the wrong size must fault");

        sink.write_payload(PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from("part.bin".to_string()),
            total_size: 100,
            mtime_seconds: 0,
            permissions: 0,
            windows_metadata: None,
        })
        .await
        .expect("correct completion claims");
        assert_eq!(
            ledger.lock().unwrap().open_resume_count(),
            0,
            "completion closes the resume grant"
        );
        assert_eq!(resumed.load(Ordering::Relaxed), 1, "completion counts");

        // A duplicate completion (no grant left) faults.
        let _ = sink
            .write_payload(PreparedPayload::FileBlockComplete {
                name: crate::entry_name::EntryName::from("part.bin".to_string()),
                total_size: 100,
                mtime_seconds: 0,
                permissions: 0,
                windows_metadata: None,
            })
            .await
            .expect_err("duplicate completion must fault");
    }

    /// cr-ecm21-1: a block that carries nothing — a keep-alive — has no
    /// partial: the hold is asked for bytes to land, and an empty block
    /// changed the file's mode and length before any came.
    #[tokio::test]
    async fn an_empty_block_holds_no_partial() {
        struct Holds(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait]
        impl TransferSink for Holds {
            async fn write_payload(&self, _payload: PreparedPayload) -> Result<SinkOutcome> {
                Ok(SinkOutcome::default())
            }
            async fn hold_resume_partial(
                &self,
                _path: &crate::entry_name::EntryName,
                _size: u64,
            ) -> Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "r.bin".to_string(),
                size: 8,
                ..Default::default()
            },
            true,
        );
        let holds = Arc::new(Holds(
            std::sync::atomic::AtomicUsize::new(0),
            PathBuf::new(),
        ));
        let sink = NeedListSink::new(
            Arc::clone(&holds) as Arc<dyn TransferSink>,
            Arc::clone(&ledger),
            Some(ResumeRecv {
                resumed: Arc::new(AtomicU64::new(0)),
            }),
            None,
        )
        .with_lane(0, 3);
        let block = |bytes: Vec<u8>| PreparedPayload::FileBlock {
            name: crate::entry_name::EntryName::from("r.bin".to_string()),
            offset: 0,
            bytes,
        };
        sink.write_payload(block(Vec::new())).await.unwrap();
        assert_eq!(
            holds.0.load(Ordering::SeqCst),
            0,
            "a keep-alive holds nothing"
        );
        sink.write_payload(block(b"bytes".to_vec())).await.unwrap();
        assert_eq!(holds.0.load(Ordering::SeqCst), 1);
    }

    /// cr-ecm25-6, cr-ecm26-6: a file the source skips on the data plane
    /// goes on to the sink this one wraps — its skip — once the ledger has
    /// settled it. The ledger settled it here, and the sink kept the file's
    /// baseline.
    #[tokio::test]
    async fn a_skip_reaches_the_sink_it_wraps() {
        struct Forgets(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait]
        impl TransferSink for Forgets {
            async fn write_payload(&self, _payload: PreparedPayload) -> Result<SinkOutcome> {
                Ok(SinkOutcome::default())
            }
            // cr-ecm27-5: it only forgets; the skip it inherits tells it.
            fn forget_resume(&self, _path: &crate::entry_name::EntryName) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "r.bin".to_string(),
                size: 8,
                ..Default::default()
            },
            true,
        );
        let forgets = Arc::new(Forgets(
            std::sync::atomic::AtomicUsize::new(0),
            PathBuf::new(),
        ));
        let sink = NeedListSink::new(
            Arc::clone(&forgets) as Arc<dyn TransferSink>,
            Arc::clone(&ledger),
            Some(ResumeRecv {
                resumed: Arc::new(AtomicU64::new(0)),
            }),
            None,
        )
        .with_lane(0, 3);
        let outcome = sink
            .skip_record(&EntryName::from("r.bin"), "source: cannot open")
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(forgets.0.load(Ordering::SeqCst), 1, "the sink forgets");
    }

    /// cr-ecm22-5: a resume record the source closes failed on the data
    /// plane reaches the sink this one wraps, to let go of the partial it
    /// holds. The ledger settled it here, and the sink was never told.
    #[tokio::test]
    async fn a_failed_resume_record_reaches_the_sink_it_wraps() {
        struct Fails(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait]
        impl TransferSink for Fails {
            async fn write_payload(&self, _payload: PreparedPayload) -> Result<SinkOutcome> {
                Ok(SinkOutcome::default())
            }
            async fn fail_resume_record(
                &self,
                path: &crate::entry_name::EntryName,
                reason: &str,
            ) -> Result<SinkOutcome> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(SinkOutcome::failed(path, reason))
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "r.bin".to_string(),
                size: 8,
                ..Default::default()
            },
            true,
        );
        let fails = Arc::new(Fails(
            std::sync::atomic::AtomicUsize::new(0),
            PathBuf::new(),
        ));
        let sink = NeedListSink::new(
            Arc::clone(&fails) as Arc<dyn TransferSink>,
            Arc::clone(&ledger),
            Some(ResumeRecv {
                resumed: Arc::new(AtomicU64::new(0)),
            }),
            None,
        )
        .with_lane(0, 3);
        let outcome = sink
            .fail_resume_record(&EntryName::from("r.bin"), "source: read error")
            .await
            .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(fails.0.load(Ordering::SeqCst), 1, "the sink is told");
    }

    /// Contract v7 (A5, A10): a zero-block resume closes straight from
    /// its grant; a failed completion leaves the grant Failed and the
    /// resumed count untouched; a skip is valid only for a granted need.
    #[tokio::test]
    async fn need_list_sink_zero_block_completion_skip_and_failed_completion() {
        use crate::remote::transfer::sink::NullSink;

        let ledger: SharedNeedLedger = Arc::default();
        {
            let mut l = ledger.lock().unwrap();
            for (path, resume) in [("zero.bin", true), ("fail.bin", true), ("skip.txt", false)] {
                l.grant(
                    FileHeader {
                        relative_path: path.to_string(),
                        size: 8,
                        ..Default::default()
                    },
                    resume,
                );
            }
        }
        let resumed = Arc::new(AtomicU64::new(0));
        let sink = NeedListSink::new(
            Arc::new(NullSink::new()),
            Arc::clone(&ledger),
            Some(ResumeRecv {
                resumed: Arc::clone(&resumed),
            }),
            None,
        )
        .with_lane(0, 3);

        sink.write_payload(PreparedPayload::FileBlockComplete {
            name: crate::entry_name::EntryName::from("zero.bin".to_string()),
            total_size: 8,
            mtime_seconds: 0,
            permissions: 0,
            windows_metadata: None,
        })
        .await
        .expect("zero-block completion straight from the grant");
        assert_eq!(resumed.load(Ordering::Relaxed), 1);

        let outcome = sink
            .fail_resume_record(&EntryName::from("fail.bin"), "source: read error")
            .await
            .expect("a failed completion is contained");
        assert_eq!(outcome.files_failed_total, 1);
        assert_eq!(
            resumed.load(Ordering::Relaxed),
            1,
            "a failed record is not resumed"
        );

        let outcome = sink
            .skip_record(&EntryName::from("skip.txt"), "source: cannot open")
            .await
            .expect("a skip for a granted need is contained");
        assert!(outcome.file_failed("skip.txt"));
        let _ = sink
            .skip_record(&EntryName::from("skip.txt"), "source: cannot open")
            .await
            .expect_err("a second skip is a violation");
        let _ = sink
            .skip_record(&EntryName::from("never.txt"), "source: cannot open")
            .await
            .expect_err("a skip for an un-granted path is a violation");
        assert_eq!(ledger.lock().unwrap().open_count(), 0);
    }

    // ----- D-2026-11-27-1 (`checksum-idle-stall`): the receive workers'
    // stall limit counts only while bytes are owed. Paused clock: the
    // production 30 s limit is crossed without wall-clock waits. -----

    use crate::remote::transfer::data_plane::{DATA_PLANE_RECORD_END, DATA_PLANE_RECORD_FILE};
    use crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT;
    use tokio::io::AsyncWriteExt;

    fn production_stall(ledger: &SharedNeedLedger) -> ReceiveStall {
        ReceiveStall {
            owed: SessionOwed::new(ledger.lock().unwrap().owed_bytes()),
            limit: TRANSFER_STALL_TIMEOUT,
        }
    }

    fn need_list_sink(ledger: &SharedNeedLedger) -> Arc<dyn TransferSink> {
        use crate::remote::transfer::sink::NullSink;
        Arc::new(NeedListSink::new(
            Arc::new(NullSink::new()),
            Arc::clone(ledger),
            None,
            None,
        ))
    }

    /// One receive worker on an in-memory socket, wired as the session
    /// wires it; the other end of the socket is returned as the source.
    fn spawn_one_receive(
        ledger: &SharedNeedLedger,
    ) -> (JoinSet<Result<SinkOutcome>>, tokio::io::DuplexStream) {
        let (socket, source) = tokio::io::duplex(1024);
        let mut receives = JoinSet::new();
        spawn_receive(
            &mut receives,
            socket,
            &need_list_sink(ledger),
            None,
            None,
            None,
            production_stall(ledger),
            &WorkerTrip::new(),
            0,
            0,
        );
        (receives, source)
    }

    /// A DESTINATION initiator's receive plane over `receives`, as
    /// [`dial_destination_data_plane`] builds it once its sockets are up.
    fn initiator_plane(
        receives: JoinSet<Result<SinkOutcome>>,
        ledger: &SharedNeedLedger,
        trip: WorkerTrip,
    ) -> InitiatorReceivePlaneRun {
        use crate::remote::transfer::sink::NullSink;
        InitiatorReceivePlaneRun {
            receives,
            host: String::new(),
            tcp_port: 0,
            session_token: Vec::new(),
            sink: Arc::new(NullSink::new()),
            progress: None,
            trace: false,
            phase_trace: None,
            small_file_probe: None,
            stall: production_stall(ledger),
            ended: SinkOutcome::default(),
            trip,
            failure: None,
        }
    }

    fn is_stall(err: &eyre::Report) -> bool {
        err.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        })
    }

    fn assert_still_receiving(receives: &mut JoinSet<Result<SinkOutcome>>) {
        match receives.try_join_next() {
            None => {}
            Some(Ok(Err(err))) => {
                panic!("the receive worker gave its socket up although nothing was owed: {err:#}")
            }
            Some(Ok(Ok(outcome))) => {
                panic!("the receive worker ended without its END: {outcome:?}")
            }
            Some(Err(join)) => panic!("the receive worker panicked: {join}"),
        }
    }

    async fn join_stall(receives: &mut JoinSet<Result<SinkOutcome>>) {
        let err = receives
            .join_next()
            .await
            .expect("one receive worker")
            .expect("the receive worker does not panic")
            .expect_err("the receive worker must trip the stall limit");
        assert!(is_stall(&err), "not the stall limit: {err:#}");
    }

    /// [`join_stall`] bounded on the paused clock, so a worker that never
    /// trips fails the test instead of hanging it.
    async fn bounded_join_stall(receives: &mut JoinSet<Result<SinkOutcome>>) {
        tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 4, join_stall(receives))
            .await
            .expect("owed bytes that never come must trip the stall limit");
    }

    fn assert_within_a_second_of(started: tokio::time::Instant, at: std::time::Duration) {
        let elapsed = started.elapsed();
        assert!(
            elapsed >= at && elapsed < at + std::time::Duration::from_secs(1),
            "tripped after {elapsed:?}, expected {at:?}"
        );
    }

    /// `checksum-idle-stall`: the manifest is complete and every file is
    /// already in step, so nothing is asked for — both ends were hashing.
    /// The worker outwaits ten stall limits on its idle socket and the
    /// transfer ends cleanly when the terminator comes.
    #[tokio::test(start_paused = true)]
    async fn with_nothing_owed_a_receive_worker_outwaits_the_stall_limit_for_its_end() {
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().manifest_complete();
        let (mut receives, mut source) = spawn_one_receive(&ledger);

        tokio::time::sleep(TRANSFER_STALL_TIMEOUT * 10).await;
        assert_still_receiving(&mut receives);

        source.write_all(&[DATA_PLANE_RECORD_END]).await.unwrap();
        let outcome = receives
            .join_next()
            .await
            .expect("one receive worker")
            .expect("the receive worker does not panic")
            .expect("the socket ends cleanly at its END");
        assert_eq!(outcome.files_written, 0);
    }

    /// Bytes owed and none arriving still trip the limit as they always
    /// did: a need granted and asked for, the manifest complete, and no
    /// record comes.
    #[tokio::test(start_paused = true)]
    async fn a_granted_need_that_never_comes_still_trips_the_stall_limit() {
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "a.bin".into(),
                size: 4,
                ..Default::default()
            },
            false,
        );
        ledger.lock().unwrap().needs_sent(["a.bin"]);
        ledger.lock().unwrap().manifest_complete();
        let started = tokio::time::Instant::now();
        let (mut receives, _source) = spawn_one_receive(&ledger);
        bounded_join_stall(&mut receives).await;
        assert_within_a_second_of(started, TRANSFER_STALL_TIMEOUT);
    }

    /// cr-r46-2: a destination slow to send its requests. The need is
    /// granted — reserved, so a record answering it would find it — before
    /// its `NeedBatch` leaves, and the source's manifest is complete, but
    /// the send is held for three stall limits: nothing is owed until the
    /// request has gone out, so the receive worker keeps its socket. From
    /// the send on the need is owed, and a record that never comes trips
    /// the limit, counted from the send.
    #[tokio::test(start_paused = true)]
    async fn a_need_is_not_owed_while_its_request_waits_to_go_out() {
        use super::super::transport::{FrameRx, FrameTransport, FrameTx};
        use crate::generated::{transfer_frame::Frame, TransferFrame};
        use crate::remote::transfer::sink::NullSink;
        use tokio::sync::oneshot;

        /// Holds the first `NeedBatch` until released.
        struct HeldNeedBatch {
            entered: Option<oneshot::Sender<()>>,
            release: Option<oneshot::Receiver<()>>,
        }
        #[async_trait]
        impl FrameTx for HeldNeedBatch {
            async fn send(&mut self, frame: TransferFrame) -> Result<()> {
                if matches!(frame.frame, Some(Frame::NeedBatch(_))) {
                    if let Some(entered) = self.entered.take() {
                        let _ = entered.send(());
                    }
                    if let Some(release) = self.release.take() {
                        let _ = release.await;
                    }
                }
                Ok(())
            }
        }
        struct Silent;
        #[async_trait]
        impl FrameRx for Silent {
            async fn recv(&mut self) -> Result<Option<TransferFrame>> {
                std::future::pending().await
            }
        }

        let dst = tempdir().unwrap();
        let ledger: SharedNeedLedger = Arc::default();
        // As at ManifestComplete: the source owes every need asked for.
        ledger.lock().unwrap().manifest_complete();
        let (mut receives, _source) = spawn_one_receive(&ledger);

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let mut transport = FrameTransport::new(
            Box::new(HeldNeedBatch {
                entered: Some(entered_tx),
                release: Some(release_rx),
            }),
            Box::new(Silent),
        );
        let repair = Arc::new(super::super::AttributeRepair {
            enabled: false,
            repaired: AtomicU64::new(0),
            left_listed: false,
            kept: StdMutex::new(Vec::new()),
            uncompared: StdMutex::new(Vec::new()),
            phase_probe: super::super::LocalPhaseProbe::disabled(),
            claims: Arc::default(),
            clashes: StdMutex::new(Vec::new()),
            link_clashes: StdMutex::new(Vec::new()),
            retry_places: None,
            refused: StdMutex::new(Vec::new()),
            folds: None,
            containment: Default::default(),
        });
        let dir_stats = Arc::default();
        let sink = NullSink::new();
        let compare = crate::manifest::CompareOptions::default();
        let mut needed_paths = Vec::new();
        let mut need_batch_seq = 0;
        let mut resume_windows = std::collections::HashMap::new();
        let mut failures = crate::remote::transfer::SinkOutcome::default();
        let mut directories = crate::transfer_session::ToMake::default();
        let ask = super::super::diff_chunk_and_send_needs(
            &mut transport,
            &sink,
            vec![FileHeader {
                relative_path: "a.bin".into(),
                size: 4,
                ..Default::default()
            }],
            dst.path(),
            None,
            &compare,
            false,
            crate::copy::DEFAULT_BLOCK_SIZE,
            &ledger,
            &mut needed_paths,
            None,
            None,
            &mut need_batch_seq,
            &repair,
            &dir_stats,
            &mut resume_windows,
            &mut failures,
            &mut directories,
        );
        let mut released = None;
        let slow_destination = async {
            entered_rx.await.expect("the NeedBatch send began");
            assert!(
                ledger.lock().unwrap().granted("a.bin").is_some(),
                "the need is granted before its request leaves"
            );
            tokio::time::sleep(TRANSFER_STALL_TIMEOUT * 3).await;
            assert_still_receiving(&mut receives);
            released = Some(tokio::time::Instant::now());
            release_tx.send(()).expect("the send is still held");
        };
        let (asked, ()) = tokio::join!(ask, slow_destination);
        asked.expect("the need was asked for");
        assert_eq!(needed_paths, ["a.bin"]);

        bounded_join_stall(&mut receives).await;
        assert_within_a_second_of(released.expect("released"), TRANSFER_STALL_TIMEOUT);
    }

    /// A record in flight owes its bytes even while the session owes
    /// nothing else: a FILE record that stops after its tag trips.
    #[tokio::test(start_paused = true)]
    async fn a_record_that_stops_mid_way_still_trips_the_stall_limit() {
        let ledger: SharedNeedLedger = Arc::default();
        let (mut receives, mut source) = spawn_one_receive(&ledger);
        let started = tokio::time::Instant::now();
        source.write_all(&[DATA_PLANE_RECORD_FILE]).await.unwrap();
        bounded_join_stall(&mut receives).await;
        assert_within_a_second_of(started, TRANSFER_STALL_TIMEOUT);
    }

    /// From SourceDone every socket owes its END (the source closed each
    /// one before saying so): a socket whose END never comes trips the
    /// limit, so the session's join on its workers is bounded.
    #[tokio::test(start_paused = true)]
    async fn after_source_done_a_socket_whose_end_never_comes_trips_the_stall_limit() {
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().manifest_complete();
        let (mut receives, _source) = spawn_one_receive(&ledger);

        tokio::time::sleep(TRANSFER_STALL_TIMEOUT * 5).await;
        assert_still_receiving(&mut receives);

        ledger.lock().unwrap().source_done();
        let done = tokio::time::Instant::now();
        bounded_join_stall(&mut receives).await;
        assert_within_a_second_of(done, TRANSFER_STALL_TIMEOUT);
    }

    /// cr-r46-3: a receive worker that gives its socket up wakes the
    /// plane — what the control loop races against its next control frame
    /// — at the stall limit, with the worker's stall; a sibling that ended
    /// cleanly at its END long before did not wake it. cr-r49-3: the
    /// plane's [`WorkerFailed`] — what every wait of the session is raced
    /// against — says so at the same moment, and not before.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_gives_its_socket_up_wakes_the_plane_and_one_that_ended_does_not() {
        let trip = WorkerTrip::new();
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "a.bin".into(),
                size: 4,
                ..Default::default()
            },
            false,
        );
        ledger.lock().unwrap().needs_sent(["a.bin"]);
        ledger.lock().unwrap().manifest_complete();
        let mut receives = JoinSet::new();
        let mut sources = Vec::new();
        for socket_id in 0..2 {
            let (socket, source) = tokio::io::duplex(1024);
            spawn_receive(
                &mut receives,
                socket,
                &need_list_sink(&ledger),
                None,
                None,
                None,
                production_stall(&ledger),
                &trip,
                0,
                socket_id,
            );
            sources.push(source);
        }
        // Socket 0 ends cleanly now; socket 1 owes `a.bin`, which never
        // comes.
        sources[0]
            .write_all(&[DATA_PLANE_RECORD_END])
            .await
            .unwrap();
        let mut plane =
            DestRecvPlane::Initiator(Box::new(initiator_plane(receives, &ledger, trip)));
        let started = tokio::time::Instant::now();
        tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 4, plane.worker_failed().wait())
            .await
            .expect("a worker that gave its socket up says so to every wait");
        assert_within_a_second_of(started, TRANSFER_STALL_TIMEOUT);
        let err = tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 4, plane.failed())
            .await
            .expect("a worker that gave its socket up wakes the plane");
        assert!(is_stall(&err), "not the worker's stall: {err:#}");
        assert_within_a_second_of(started, TRANSFER_STALL_TIMEOUT);
        plane.abort_and_join().await;
    }

    /// cr-r46-3: a worker that ends cleanly before `SourceDone` (a REMOVE
    /// retires its socket) does not wake either layout's plane, and what
    /// it wrote is still counted when the plane finishes.
    #[tokio::test(start_paused = true)]
    async fn a_worker_that_ends_cleanly_does_not_wake_the_plane_and_is_counted_at_finish() {
        fn wrote(files: usize) -> SinkOutcome {
            let mut outcome = SinkOutcome::default();
            outcome.files_written = files;
            outcome.bytes_written = 4 * files as u64;
            outcome
        }

        // Initiator: the plane holds the workers.
        let ledger: SharedNeedLedger = Arc::default();
        let (last_tx, last_rx) = tokio::sync::oneshot::channel::<()>();
        let mut receives: JoinSet<Result<SinkOutcome>> = JoinSet::new();
        receives.spawn(async { Ok(wrote(1)) });
        receives.spawn(async move {
            let _ = last_rx.await;
            Ok(wrote(2))
        });
        let mut plane = DestRecvPlane::Initiator(Box::new(initiator_plane(
            receives,
            &ledger,
            WorkerTrip::new(),
        )));
        assert!(
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, plane.failed())
                .await
                .is_err(),
            "a clean end is not a failure"
        );
        last_tx.send(()).unwrap();
        let totals = plane.finish().await.expect("a clean receive plane");
        assert_eq!(totals.outcome.files_written, 3, "the early end is counted");
        assert_eq!(totals.outcome.bytes_written, 12);

        // Responder: the accept loop holds them, and fails or ends whole.
        fn responder_plane(task: tokio::task::JoinHandle<Result<ReceiveTotals>>) -> DestRecvPlane {
            let (arm_tx, _arm_rx) = mpsc::unbounded_channel();
            DestRecvPlane::Responder(ResponderDataPlaneRun {
                arm_tx: Some(arm_tx),
                shutdown: watch::channel(false).0,
                task: Some(AbortOnDrop::new(task)),
                ended: None,
                trip: WorkerTrip::new(),
                ceiling: 1,
            })
        }
        let (fail_tx, fail_rx) = tokio::sync::oneshot::channel::<()>();
        let mut plane = responder_plane(tokio::spawn(async move {
            let _ = fail_rx.await;
            Err(dp_fault("injected receive failure"))
        }));
        assert!(
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, plane.failed())
                .await
                .is_err(),
            "a running accept loop is not a failure"
        );
        fail_tx.send(()).unwrap();
        let err = tokio::time::timeout(TRANSFER_STALL_TIMEOUT, plane.failed())
            .await
            .expect("the accept loop's failure wakes the plane");
        let fault = err
            .downcast_ref::<SessionFault>()
            .expect("a data-plane fault");
        assert_eq!(fault.code, Code::DataPlaneFailed);
        plane.abort_and_join().await;

        let mut plane = responder_plane(tokio::spawn(async {
            Ok(ReceiveTotals { outcome: wrote(1) })
        }));
        assert!(
            tokio::time::timeout(TRANSFER_STALL_TIMEOUT * 10, plane.failed())
                .await
                .is_err(),
            "an accept loop that ended cleanly is not a failure"
        );
        let totals = plane.finish().await.expect("its totals are kept");
        assert_eq!(totals.outcome.files_written, 1);
    }

    /// The session ending (any error, the control stream closing among
    /// them) aborts its receive plane: an idle worker — waiting without a
    /// limit because nothing is owed — ends with it and releases its
    /// socket, rather than outliving the session.
    #[tokio::test(start_paused = true)]
    async fn the_session_ending_ends_an_idle_receive_worker() {
        let ledger: SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().manifest_complete();
        let (mut receives, mut source) = spawn_one_receive(&ledger);
        tokio::time::sleep(TRANSFER_STALL_TIMEOUT * 10).await;
        assert_still_receiving(&mut receives);

        let mut run = initiator_plane(receives, &ledger, WorkerTrip::new());
        tokio::time::timeout(std::time::Duration::from_secs(1), run.abort_and_join())
            .await
            .expect("aborting an idle receive plane is prompt");
        assert!(
            run.receives.is_empty(),
            "no receive worker outlives the abort"
        );
        let err = source
            .write_all(b"x")
            .await
            .expect_err("the aborted worker released its socket");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "{err}");
    }
}
