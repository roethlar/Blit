//! ONE_TRANSFER_PATH unified `Transfer` session — daemon side.
//!
//! otp-1 (D-2026-07-05-4) landed the wire surface (the RPC, the frame
//! set, `docs/TRANSFER_SESSION.md`) with the handler refusing
//! UNIMPLEMENTED. otp-4a landed the behavior; otp-5a makes the daemon
//! serve BOTH roles: it runs `blit_core::transfer_session::run_responder`,
//! which dispatches on the client's declared initiator role — a SOURCE
//! initiator makes the daemon the DESTINATION (push-equivalent), a
//! DESTINATION initiator makes it the SOURCE (pull-equivalent, streaming
//! its module tree). The dispatcher in `core.rs::transfer` registers a
//! jobs row and races the session against cancel/hangup via
//! `resolve_transfer_session_outcome`, returning the response
//! `ReceiverStream`. This is the ONLY transfer dispatch since cutover
//! (otp-10c-2 deleted the push/pull_sync arms).
//!
//! This module owns the two daemon-specific pieces the session driver
//! in blit-core cannot: (1) the [`OpenResolver`] that maps a wire
//! module/path to a local root and read-only decision (blit-core stays
//! free of module config and `tonic::Status`), and (2) the transport
//! assembly + outcome mapping.
//!
//! Both roles ride the TCP data plane by default (otp-4b/5b), with the
//! in-stream carrier as the fallback. The dispatcher's one jobs-row byte
//! sink is attached to destination writes directly and to source payload
//! progress through a small relay, so either served role reports live bytes.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::sync::Mutex;
use tonic::{Status, Streaming};

use blit_core::generated::session_error::Code;
use blit_core::generated::{ComparisonMode, SessionOpen, TransferFrame, TransferRole};
use blit_core::perf_history::{HistoryStore, Initiator, LocalRole, RecordSink, RouteTag, Topology};
use blit_core::remote::transfer::session_client::{record_session_history, SessionRecordFacts};
use blit_core::remote::transfer::{ByteProgressSink, RemoteTransferProgress};
use blit_core::transfer_session::transport::grpc_daemon_transport;
use blit_core::transfer_session::{
    run_responder, DestinationInstruments, DestinationTarget, HelloConfig, OpenResolver,
    ResolvedEndpoint, ResponderInstruments, ResponderPolicy, SessionFault, SourceInstruments,
    SourceResponderTarget,
};

use super::util::{resolve_contained_path, resolve_module, resolve_relative_path};
use crate::active_jobs::ActiveJobKind;
use crate::active_jobs::ActiveJobProgress;
use crate::job_logs::{option_words, JobLog};
use crate::runtime::{ModuleConfig, RootExport};
use blit_core::job_log::{Role, RunInfo};

/// The dispatcher's open hook (review otp-10b-2 F4): called exactly once
/// per session, at the moment the received `SessionOpen` resolves
/// successfully — the first point the daemon knows what kind of
/// transfer it is serving (the initiator's declared role) and which
/// module/path it targets. `core.rs::transfer` uses it to fix up the
/// jobs row, count the right metric, and emit the `TransferStarted`
/// event with real values instead of the Push/empty placeholders.
pub(crate) type OnSessionOpen = dyn Fn(ActiveJobKind, &str, &str) + Send + Sync;

/// Wrap an [`OpenResolver`] so a successful resolve also fires the
/// dispatcher's open hook with this role's job kind and the open's
/// wire module/path. A refused open never fires it — the session dies
/// in the handshake and the placeholder row drains as before.
fn with_open_hook(
    inner: Box<OpenResolver>,
    hook: Arc<OnSessionOpen>,
    kind: ActiveJobKind,
) -> Box<OpenResolver> {
    Box::new(move |open: &SessionOpen| {
        let fut = inner(open);
        let hook = Arc::clone(&hook);
        let module = open.module.clone();
        let path = open.path.clone();
        Box::pin(async move {
            let resolved = fut.await?;
            hook(kind, &module, &path);
            Ok(resolved)
        })
    })
}

/// The open-time facts the daemon's own performance record needs
/// (ph-1c): the policy the initiator declared in `SessionOpen` and the
/// local root the open resolved to. Captured by [`with_perf_capture`]
/// at the same moment the dispatcher's open hook fires. A session
/// whose open never resolves records nothing — there is no honest row
/// to write.
#[derive(Debug, Clone)]
struct OpenPerfFacts {
    compare_mode: ComparisonMode,
    mirror_enabled: bool,
    resolved_root: std::path::PathBuf,
}

/// One served session's observer, owned by the DISPATCHER task — not
/// the raced responder future (ph-1c). The initiator legitimately
/// hangs up the moment it has what it needs, which can drop the
/// responder mid-teardown (w4-3 race); anything the daemon must still
/// know afterward — "did the session reach its terminal summary?",
/// the facts for its own performance row — lives here, filled from
/// inside the session via the open resolver and the
/// `on_terminal_summary` instruments, and read after the race settles.
pub(crate) struct ServedSessionRecorder {
    store: Option<HistoryStore>,
    peer: String,
    started: std::time::Instant,
    open: std::sync::Mutex<Option<OpenPerfFacts>>,
    terminal: std::sync::Mutex<Option<(LocalRole, blit_core::generated::TransferSummary)>>,
}

impl ServedSessionRecorder {
    pub(crate) fn new(store: Option<HistoryStore>, peer: String) -> Arc<Self> {
        Arc::new(Self {
            store,
            peer,
            started: std::time::Instant::now(),
            open: std::sync::Mutex::new(None),
            terminal: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn peer(&self) -> &str {
        &self.peer
    }

    fn note_open(&self, facts: OpenPerfFacts) {
        *self.open.lock().unwrap_or_else(|e| e.into_inner()) = Some(facts);
    }

    fn note_terminal(&self, role: LocalRole, summary: &blit_core::generated::TransferSummary) {
        *self.terminal.lock().unwrap_or_else(|e| e.into_inner()) = Some((role, summary.clone()));
    }

    /// Whether the session reached its terminal summary — the contract
    /// point past which a peer hangup is a normal close, not a cancel.
    pub(crate) fn completed(&self) -> bool {
        self.terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The terminal summary, if the session reached one — the
    /// dispatcher uses it to pin final jobs-row counts when the raced
    /// responder future was dropped before its own `finish`.
    pub(crate) fn terminal_summary(&self) -> Option<blit_core::generated::TransferSummary> {
        self.terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, summary)| summary.clone())
    }

    /// Append this session's row to the daemon's own store (ruling
    /// R5), once the dispatcher race has settled and only for a
    /// session scored `ok`. The role is the one the responder actually
    /// played; `peer_key` follows the ph-1b client conventions viewed
    /// from this side of the wire: serving a push (DESTINATION) keys
    /// `peer_host:local_root` — the mirror image of the pull client's
    /// `src_host:dest_root` — while serving a pull (SOURCE) degrades
    /// to the host-level key, because the peer's destination root
    /// never crosses the wire. No resolvable peer host → no key: the
    /// record still lands and counts in aggregates, but a shared
    /// `unknown` bucket must never teach seeds (contamination rule,
    /// R56-F1 spirit). Recording never fails or delays the transfer
    /// (ph-1 posture).
    pub(crate) fn record(&self, ok: bool) {
        if !ok {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let Some(facts) = self.open.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let Some((local_role, summary)) = self
            .terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return;
        };
        let peer_key = peer_host(&self.peer).map(|host| match local_role {
            // `components()` renders `root/.` and `root` as one key —
            // same target, one seed bucket.
            LocalRole::Destination => format!(
                "{host}:{}",
                facts
                    .resolved_root
                    .components()
                    .collect::<std::path::PathBuf>()
                    .display()
            ),
            _ => host.to_string(),
        });
        let sink = RecordSink {
            store: store.clone(),
            route: RouteTag {
                topology: Topology::Remote,
                local_role,
                // Best wire knowledge: the session protocol does not
                // identify the peer's process kind (see the enum docs).
                initiator: Initiator::Cli,
                peer_key,
            },
        };
        record_session_history(
            Some(&sink),
            SessionRecordFacts {
                mirror_enabled: facts.mirror_enabled,
                compare_mode: facts.compare_mode,
                files: summary.files_transferred,
                bytes: summary.bytes_transferred,
                files_failed: summary.files_failed,
                elapsed: self.started.elapsed(),
            },
        );
    }
}

/// Wrap an [`OpenResolver`] so a successful resolve also deposits the
/// perf facts into the recorder. Kept separate from [`with_open_hook`]
/// so the dispatcher-event contract (otp-10b-2 F4) stays untouched.
fn with_perf_capture(
    inner: Box<OpenResolver>,
    recorder: Arc<ServedSessionRecorder>,
) -> Box<OpenResolver> {
    Box::new(move |open: &SessionOpen| {
        let compare_mode = open.compare_mode();
        let mirror_enabled = open.mirror_enabled;
        let fut = inner(open);
        let recorder = Arc::clone(&recorder);
        Box::pin(async move {
            let resolved = fut.await?;
            recorder.note_open(OpenPerfFacts {
                compare_mode,
                mirror_enabled,
                resolved_root: resolved.root.clone(),
            });
            Ok(resolved)
        })
    })
}

/// Wrap an [`OpenResolver`] so the job's log (JOB_LOGS jl-1b) starts the
/// moment the open names this resolver's role, naming the open's endpoint
/// and options — before the endpoint resolves, so an open refused for an
/// unknown module, a read-only module or a bad path is logged too (review
/// cr-jl1b-1); the dispatcher's close records the refusal. Kept separate
/// from the other hooks, like [`with_perf_capture`].
fn with_log_start(
    inner: Box<OpenResolver>,
    job_log: JobLog,
    role: Role,
    peer: String,
) -> Box<OpenResolver> {
    Box::new(move |open: &SessionOpen| {
        let here = format!("/{}/{}", open.module, open.path)
            .trim_end_matches('/')
            .replace("//", "/");
        let here = if here.is_empty() {
            "/".to_string()
        } else {
            here
        };
        let (verb, source, destination) = match role {
            Role::Source => ("pull", here, peer.clone()),
            _ => ("push", peer.clone(), here),
        };
        let run = RunInfo {
            verb: verb.into(),
            source,
            destination,
            options: option_words(
                open.compare_mode(),
                open.mirror_enabled.then(|| open.mirror_kind()),
                open.filter.as_ref(),
                open.resume.as_ref(),
                open.ignore_existing,
                open.require_complete_scan,
            ),
            job_id: None,
        };
        job_log.start(
            role,
            run,
            blit_core::job_log::RunTag::from_wire(&open.run_id, open.attempt),
        );
        let fut = inner(open);
        let job_log = job_log.clone();
        Box::pin(async move {
            let resolved = fut.await?;
            job_log.note(format!("local root: {}", resolved.root.display()));
            Ok(resolved)
        })
    })
}

/// The stable host portion of the dispatcher's peer string
/// (`SocketAddr` rendering or `"unknown"`): the port churns per
/// connection and must not fragment seed keys.
fn peer_host(peer: &str) -> Option<&str> {
    peer.rsplit_once(':').map(|(host, _)| host)
}

/// Map a resolver `tonic::Status` onto a `SessionError` code. blit-core
/// is deliberately `Status`-free, so the daemon picks the wire code:
/// an unknown module is `MODULE_UNKNOWN`, a bad or escaping path is a
/// `PROTOCOL_VIOLATION` (the initiator sent an unusable request),
/// anything else is `INTERNAL`.
fn status_to_fault(status: Status) -> SessionFault {
    let code = match status.code() {
        tonic::Code::NotFound => Code::ModuleUnknown,
        tonic::Code::InvalidArgument | tonic::Code::PermissionDenied => Code::ProtocolViolation,
        _ => Code::Internal,
    };
    SessionFault::refusal(code, status.message().to_string())
}

/// A SOURCE is what its path was typed as, or the session does not open
/// (cr-uv2-1). `single.txt/` names a directory and nothing else: it was
/// tidied to `single.txt` on its way here and the file was copied, where
/// `cp`, `mv` and `rsync` say `Not a directory` and copy nothing; and a
/// move then asked for the removal of `single.txt/`, removed nothing, and
/// reported success.
///
/// A source that will be REMOVED has one more way to be other than typed:
/// `link/` on a link to a directory is that directory to the transfer,
/// and to the removal it is a link that is never gone through
/// (cr-uv1-1), so everything would be copied and nothing removed. `mv`
/// refuses the same operand; so does this, before anything is copied.
///
/// TREE_FIDELITY D3 (`tf-5j`, ledger F106): nor is a source that is not
/// there as it was typed — nothing at the name of one typed as itself;
/// nothing, or nothing a link there leads to, for one typed as a directory.
/// It was left to the scan, which said `INTERNAL: enumeration root does not
/// exist` with this daemon's own path; every route now refuses such an
/// operand in one set of words ([`blit_core::rooted::not_as_typed`]).
///
/// cr-r46-6: a source to be removed that is itself a link, typed without
/// the `/` — `alias` — was refused before anything was copied too, while no
/// transfer carried a link. TREE_FIDELITY D3 (`tf-5e`): on Unix it is the
/// link itself, which a move carries and removes as itself; only where a
/// source carries no links (Windows) is it refused still. And `alias/` is
/// refused whatever it points to — a directory, a file, nothing — in the
/// words every route refuses it in, before anything is copied. So is a
/// module's root that is one file: a move of a module's root moves what is
/// in it, and a file has nothing in it.
async fn refuse_source_not_as_typed(
    wire_path: &str,
    root: &std::path::Path,
    removed_after: bool,
) -> Result<(), SessionFault> {
    use blit_core::admin::operand;
    let typed = wire_path.as_bytes();
    let is_a_link = || async {
        tokio::fs::symlink_metadata(root)
            .await
            .is_ok_and(|entry| entry.file_type().is_symlink())
    };
    // cr-uv3-5: the module's root too, when a `.` was typed after it —
    // it arrives as `./`, and as the empty path when nothing was said. A
    // module can itself be one file.
    if !operand::names_a_directory(typed) {
        if removed_after
            && blit_core::rooted::RootLink::of_wire(wire_path)
                != blit_core::rooted::RootLink::Itself
            && is_a_link().await
        {
            return Err(SessionFault::refusal(
                Code::ProtocolViolation,
                blit_core::moved::a_link_as_the_source(wire_path),
            ));
        }
        if removed_after
            && operand::is_the_root(typed)
            && tokio::fs::metadata(root)
                .await
                .is_ok_and(|found| !found.is_dir())
        {
            return Err(SessionFault::refusal(
                Code::ProtocolViolation,
                format!(
                    "source '{wire_path}' is a module that is one file: a move of a module \
                     moves what is in it, and leaves the module itself"
                ),
            ));
        }
        // TREE_FIDELITY D3 (`tf-5j`, ledger F106): an operand typed as
        // itself with nothing at its name is refused here, in the words
        // every route refuses it in. It went on to the scan, which said
        // `INTERNAL: enumeration root does not exist: <this daemon's path>`.
        if blit_core::rooted::RootLink::of_wire(wire_path) == blit_core::rooted::RootLink::Itself {
            if let Err(why) = tokio::fs::symlink_metadata(root).await {
                return Err(SessionFault::refusal(
                    Code::ProtocolViolation,
                    blit_core::rooted::not_as_typed(wire_path, &why),
                ));
            }
        }
        return Ok(());
    }
    // TREE_FIDELITY D3 (`tf-5e`): a move's link typed as a directory first,
    // whatever it points to — the same refusal, in the same words, as every
    // route gives it.
    if removed_after && is_a_link().await {
        return Err(SessionFault::refusal(
            Code::ProtocolViolation,
            blit_core::moved::a_link_typed_as_a_directory(wire_path),
        ));
    }
    // `tf-5j` (ledger F106): and what it points to is a directory, or the
    // operand is refused in the words every route refuses it in — a link to
    // nothing, or nothing, among them: it went on to the scan, `INTERNAL`.
    let refused = |why: std::io::Error| {
        Err(SessionFault::refusal(
            Code::ProtocolViolation,
            blit_core::rooted::not_as_typed(wire_path, &why),
        ))
    };
    match tokio::fs::metadata(root).await {
        Err(why) => refused(why),
        Ok(found) if !found.is_dir() => refused(blit_core::rooted::no_directory()),
        Ok(_) => Ok(()),
    }
}

/// TREE_FIDELITY D12 (slice 2): the root a served SOURCE reads, reached
/// beneath the module's canonical root and held
/// ([`blit_core::rooted::SourceRoot::reach_within`]) — or nothing, where it
/// is not there (the scan says so) or the system cannot hold it so (off
/// Unix, read by its path as before). One that leads out of the module is
/// refused as the containment check refuses it.
///
/// TREE_FIDELITY D3, D12 (`tf-5e`): as the operand was typed (`link`): the
/// source that is the operand itself has the directory that holds its last
/// name reached so and held, and that name looked at and read in it as
/// itself, never followed — a link there that leads out of the module is a
/// link, and nothing it points to is looked at.
fn hold_the_source(
    root: &std::path::Path,
    module_root: &std::path::Path,
    link: blit_core::rooted::RootLink,
) -> Result<Option<Arc<blit_core::rooted::SourceRoot>>, SessionFault> {
    #[cfg(unix)]
    {
        blit_core::rooted::SourceRoot::reach_within_as(root, module_root, link)
            .map(|held| held.map(Arc::new))
            .map_err(|error| {
                SessionFault::refusal(
                    Code::ProtocolViolation,
                    format!("path containment: {error}"),
                )
            })
    }
    #[cfg(not(unix))]
    {
        let _ = (root, module_root, link);
        Ok(None)
    }
}

/// TREE_FIDELITY D12 (slice 2): the root a served DESTINATION writes,
/// reached beneath the module's canonical root and held
/// ([`blit_core::copy::Within::reach_within`]): the deepest part of it that
/// stands, opened from the top one name at a time and never through a
/// link; what is not there yet is made by descriptor beneath it. One that
/// leads out of the module is refused as the containment check refuses it.
/// Off Unix: nothing held, written by its path as before. A daemon pulling
/// from another holds its destination so too (`delegated_pull`).
pub(crate) fn hold_the_destination(
    root: &std::path::Path,
    module_root: &std::path::Path,
) -> Result<Option<Arc<blit_core::copy::Within>>, SessionFault> {
    #[cfg(unix)]
    {
        blit_core::copy::Within::reach_within(root, module_root)
            .map(|held| Some(Arc::new(held)))
            .map_err(|error| {
                SessionFault::refusal(
                    Code::ProtocolViolation,
                    format!("path containment: {error}"),
                )
            })
    }
    #[cfg(not(unix))]
    {
        let _ = (root, module_root);
        Ok(None)
    }
}

/// Build the daemon's [`OpenResolver`]: given a received `SessionOpen`,
/// resolve its module + path to an absolute local root and report the
/// module's read-only flag. Mirrors the push Header sequence
/// (`resolve_module` → path validation → F2 canonical containment via
/// `resolve_contained_path`), refusing with a `SessionError` instead of
/// a `tonic::Status`. A session that reads a move's source from a
/// read-only module is refused here (cr-r50-3). The closure is `Fn`
/// (callable once per session) and clones its captured handles per call
/// so it stays `Send + Sync`.
pub(crate) fn make_open_resolver(
    modules: Arc<Mutex<HashMap<String, ModuleConfig>>>,
    default_root: Option<RootExport>,
) -> Box<OpenResolver> {
    Box::new(move |open: &SessionOpen| {
        let modules = Arc::clone(&modules);
        let default_root = default_root.clone();
        let module_name = open.module.clone();
        let wire_path = open.path.clone();
        // The initiator writes, so this end is read from; and it says so
        // when it will remove what it read (cr-uv3-6). That was taken from
        // `require_complete_scan`, which a caller may set for a copy.
        let read_from = open.initiator_role() == TransferRole::Destination;
        let removed_after = open.source_removed_after;
        Box::pin(async move {
            let config = resolve_module(&modules, default_root.as_ref(), &module_name)
                .await
                .map_err(status_to_fault)?;
            // cr-r50-3: a move removes its source once it is copied, and
            // nothing is removed from a read-only module — this daemon's
            // own root exported read-only (`root_read_only`) among them,
            // which resolves as such a module: the move is refused here,
            // before anything is copied. It was copied, over what stood at
            // the destination, and the removal was then refused.
            if read_from && removed_after && config.read_only {
                return Err(SessionFault::refusal(
                    Code::ReadOnly,
                    blit_core::moved::a_move_from_a_read_only_module(&config.name),
                ));
            }
            // TREE_FIDELITY D3 (`tf-5e`): a source read as the operand was
            // typed — `link`, the link itself; `link/`, what it points to.
            // The one fact, read here from the path's `/` (cr-uv2-1), and
            // carried as this value from here on.
            let link = if read_from {
                blit_core::rooted::RootLink::of_wire(&wire_path)
            } else {
                blit_core::rooted::RootLink::Followed
            };
            // Empty path targets the module root; a non-empty path is
            // validated and contained against the module's canonical
            // root (F2 symlink-escape protection — the same chokepoint
            // the per-file write path uses). TREE_FIDELITY D3, D12
            // (`tf-5e`): for the operand itself, the directory that holds
            // its last name — that name is never followed, wherever a link
            // there leads.
            let root = if wire_path.is_empty() {
                config.path.clone()
            } else {
                let rel = resolve_relative_path(&wire_path).map_err(status_to_fault)?;
                match (link, rel.parent(), rel.file_name()) {
                    (blit_core::rooted::RootLink::Itself, Some(parent), Some(name)) => {
                        resolve_contained_path(&config, parent)
                            .map_err(status_to_fault)?
                            .join(name)
                    }
                    _ => resolve_contained_path(&config, &rel).map_err(status_to_fault)?,
                }
            };
            if read_from {
                refuse_source_not_as_typed(&wire_path, &root, removed_after).await?;
            }
            // TREE_FIDELITY D12 (slice 2): a root this end reads is reached
            // by descriptor and held now — where the check judged it, never
            // what its path names by the time it is read.
            let source_root = if read_from {
                hold_the_source(&root, &config.canonical_root, link)?
            } else {
                None
            };
            // And a root this end writes, held the same way: written beneath
            // the place the check judged, never what its path names later.
            let destination_root = if read_from {
                None
            } else {
                hold_the_destination(&root, &config.canonical_root)?
            };
            Ok(ResolvedEndpoint {
                root,
                read_only: config.read_only,
                source_root,
                destination_root,
            })
        })
    })
}

/// Run one daemon-side transfer session to completion, dispatching on
/// the client's declared initiator role via [`run_responder`]: a SOURCE
/// initiator makes the daemon the DESTINATION (push-equivalent, otp-4);
/// a DESTINATION initiator makes the daemon the SOURCE (pull-equivalent,
/// otp-5). Returns `Ok(())` on a clean transfer or `Err(Status)`
/// carrying the session fault's message for the jobs record. The session
/// communicates its own refusals to the peer as `SessionError` *frames*
/// (via the response stream); this `Status` is for the daemon's outcome
/// record and `resolve_streaming_outcome`'s terminal handling, not the
/// primary error channel.
pub(crate) async fn run_transfer_session(
    modules: Arc<Mutex<HashMap<String, ModuleConfig>>>,
    default_root: Option<RootExport>,
    inbound: Streaming<TransferFrame>,
    // The local address of the connection the request arrived on, where
    // the session's data plane opens (cr-r47-5); `None` grants none.
    local_addr: Option<std::net::SocketAddr>,
    // grpc-carrier-no-stall-limit: when the request's bytes arrive, and the
    // session's stall limit.
    progress: Option<blit_core::transfer_session::transport::InboundProgress>,
    stall_limit: std::time::Duration,
    tx: mpsc::Sender<Result<TransferFrame, Status>>,
    // Operator policy from the daemon runtime config: `--force-grpc-data`
    // (review otp-10a F3) and `--no-server-checksums` (otp-10b-1) apply
    // to served sessions exactly as they did to the old handlers.
    policy: ResponderPolicy,
    byte_progress: ByteProgressSink,
    job_progress: ActiveJobProgress,
    // Fires once at a successful open resolve with this session's job
    // kind + endpoint (review otp-10b-2 F4).
    on_open: Arc<OnSessionOpen>,
    // ph-1c: dispatcher-owned session observer; this function fills it
    // from inside the session, the dispatcher reads it after the race.
    recorder: Arc<ServedSessionRecorder>,
    // jl-1b: the job's log, owned by the dispatcher; the open starts it
    // and the relays feed it.
    job_log: JobLog,
) -> Result<(), Status> {
    let transport =
        grpc_daemon_transport(tx, inbound, local_addr, progress).with_stall_limit(stall_limit);
    let (source_progress_tx, mut source_progress_rx) = mpsc::unbounded_channel();
    let source_job_progress = job_progress.clone();
    let relay_source_bytes = async move {
        while let Some(event) = source_progress_rx.recv().await {
            source_job_progress.report_source_event(&event);
        }
    };
    let (destination_progress_tx, mut destination_progress_rx) = mpsc::unbounded_channel();
    let destination_job_progress = job_progress.clone();
    let relay_destination_progress = async move {
        while let Some(event) = destination_progress_rx.recv().await {
            destination_job_progress.report_destination_event(&event);
        }
    };
    // jl-1b, review cr-jl1b-2: the log's facts ride a bounded lane of their
    // own, drained by a task the job log owns, so a lagging log makes the
    // transfer wait instead of a queue growing; the jobs-row relays above
    // stay on the unbounded UI lane.
    let audit = job_log.audit_lane();
    let progress = |tx| {
        let progress = RemoteTransferProgress::new(tx);
        match &audit {
            Some(audit) => progress.with_audit(audit.clone()),
            None => progress,
        }
    };
    // The same module→root resolver serves both roles; only the one the
    // initiator's declared role selects is consulted. Two clones so each
    // target owns its resolver (the closure clones its captured handles
    // per call, so this is cheap). Which resolver runs IS the kind: a
    // consulted source-resolver means the daemon serves SOURCE (the
    // client pulls — the old PullSync verbs' kind), a consulted
    // dest-resolver means the daemon receives (push-equivalent).
    let source_resolver = with_log_start(
        with_perf_capture(
            with_open_hook(
                make_open_resolver(Arc::clone(&modules), default_root.clone()),
                Arc::clone(&on_open),
                ActiveJobKind::PullSync,
            ),
            Arc::clone(&recorder),
        ),
        job_log.clone(),
        Role::Source,
        recorder.peer().to_string(),
    );
    let dest_resolver = with_log_start(
        with_perf_capture(
            with_open_hook(
                make_open_resolver(modules, default_root),
                on_open,
                ActiveJobKind::Push,
            ),
            Arc::clone(&recorder),
        ),
        job_log.clone(),
        Role::Destination,
        recorder.peer().to_string(),
    );
    // jl-1b: what the source's scan could not read, for its log.
    let unreadable = Arc::new(std::sync::Mutex::new(Vec::new()));
    // ph-1c: terminal-summary hooks fire inside the session at the
    // contract's closing point, so the dispatcher still knows the
    // session completed even if the initiator's immediate hangup drops
    // this future mid-teardown. Which hook fires IS the role.
    let source_terminal = {
        let recorder = Arc::clone(&recorder);
        Arc::new(move |summary: &blit_core::generated::TransferSummary| {
            recorder.note_terminal(LocalRole::Source, summary);
        })
    };
    let destination_terminal = {
        let recorder = Arc::clone(&recorder);
        Arc::new(move |summary: &blit_core::generated::TransferSummary| {
            recorder.note_terminal(LocalRole::Destination, summary);
        })
    };
    let instruments = ResponderInstruments {
        source: SourceInstruments {
            progress: Some(progress(source_progress_tx)),
            on_terminal_summary: Some(source_terminal),
            unreadable: Some(Arc::clone(&unreadable)),
            ..Default::default()
        },
        destination: DestinationInstruments {
            progress: Some(progress(destination_progress_tx)),
            byte_progress: Some(byte_progress),
            on_terminal_summary: Some(destination_terminal),
            ..Default::default()
        },
    };
    let (outcome, (), ()) = tokio::join!(
        run_responder(
            HelloConfig::default(),
            transport,
            SourceResponderTarget::Resolve(source_resolver),
            DestinationTarget::Resolve(dest_resolver),
            instruments,
            policy,
        ),
        relay_source_bytes,
        relay_destination_progress,
    );
    for entry in unreadable
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain(..)
    {
        job_log.note(format!("could not read during the scan: {entry}"));
    }
    match outcome {
        // Either role completing cleanly is a successful transfer; the
        // daemon record does not distinguish push- from pull-equivalent
        // (the jobs kind stays Push until the taxonomy is revisited at
        // cutover — see the dispatcher).
        Ok(outcome) => {
            // ph-1c: the daemon's own record is appended by the
            // dispatcher AFTER the outcome race settles
            // (`ServedSessionRecorder::record`), never here — this
            // future is the raced one.
            let summary = match outcome {
                blit_core::transfer_session::ResponderOutcome::Source(summary) => summary,
                blit_core::transfer_session::ResponderOutcome::Destination(outcome) => {
                    if let Some(streams) = outcome.data_plane_streams {
                        job_log.note(format!("data-plane streams: {streams}"));
                    }
                    if outcome.files_repaired > 0 {
                        job_log.note(format!(
                            "metadata repaired, content already in place: {} file(s)",
                            outcome.files_repaired
                        ));
                    }
                    outcome.summary
                }
            };
            job_progress.finish(
                summary.files_transferred,
                summary.bytes_transferred,
                summary.in_stream_carrier_used,
            );
            job_progress.note_files_failed(summary.files_failed);
            job_progress.note_directories_made(summary.directories_made);
            job_progress.note_links_made(summary.links_made);
            job_progress.note_failed_by_kind(blit_core::entry_kind::failed_by_kind(
                summary.files_failed,
                summary.failed_paths.len(),
                &summary.failed_paths_kind,
                summary.failed_paths_truncated,
            ));
            job_progress.note_not_carried(&summary.not_carried);
            Ok(())
        }
        Err(report) => {
            // run_responder already emitted a SessionError frame to the
            // peer; surface the reason for the record.
            let msg = report
                .downcast_ref::<SessionFault>()
                .map(|f| f.message.clone())
                .unwrap_or_else(|| format!("{report:#}"));
            Err(Status::internal(msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cr-uv2-1, cr-uv3-5: a source is what its path was typed as. A path
    /// that says "a directory" — a `/` after it, or the root with a `.`
    /// typed after it (`./`) — is refused when what stands there is a
    /// file; a path that says nothing is not. A module that is itself one
    /// file, typed `HOST:/single/.`, was copied.
    #[tokio::test]
    async fn a_source_typed_as_a_directory_is_refused_when_it_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (file, dir) = (tmp.path().join("single"), tmp.path().join("dir"));
        std::fs::write(&file, b"x").unwrap();
        std::fs::create_dir(&dir).unwrap();
        for (wire, root, refused) in [
            ("", &file, false),
            ("./", &file, true),
            ("single", &file, false),
            ("single/", &file, true),
            ("", &dir, false),
            ("./", &dir, false),
            ("dir/", &dir, false),
        ] {
            let answer = refuse_source_not_as_typed(wire, root, false).await;
            assert_eq!(answer.is_err(), refused, "{wire:?} at {}", root.display());
            if let Err(fault) = answer {
                assert!(
                    fault.message.contains("Not a directory"),
                    "{}",
                    fault.message
                );
            }
        }
        // TREE_FIDELITY D3 (`tf-5j`, ledger F106): what is not there as it
        // was typed is refused here too (it was the scan's, `INTERNAL`).
        let missing = tmp.path().join("missing");
        let refused = refuse_source_not_as_typed("missing/", &missing, false)
            .await
            .expect_err("nothing there");
        assert_eq!(refused.code, Code::ProtocolViolation);
    }

    /// TREE_FIDELITY D3 (`tf-5j`, ledger F106): a source that is not there
    /// as it was typed is refused at the open, in the words every route
    /// says it in — nothing at all, a link typed through that points to
    /// nothing or to a file; a link to nothing typed as itself is there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_not_there_as_it_was_typed_is_refused_in_one_set_of_words() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("single"), b"x").unwrap();
        let missing = tmp.path().join("missing");
        std::os::unix::fs::symlink("nothing", tmp.path().join("dangling")).unwrap();
        std::os::unix::fs::symlink("single", tmp.path().join("to-file")).unwrap();
        for (wire, root, words) in [
            (
                "missing/",
                &missing,
                "source 'missing/': No such file or directory",
            ),
            (
                "missing",
                &missing,
                "source 'missing': No such file or directory",
            ),
            (
                "dangling/",
                &tmp.path().join("dangling"),
                "source 'dangling/': No such file or directory",
            ),
            (
                "to-file/",
                &tmp.path().join("to-file"),
                "source 'to-file/': Not a directory",
            ),
        ] {
            let refused = refuse_source_not_as_typed(wire, root, false)
                .await
                .expect_err("not there as it was typed");
            assert_eq!(refused.code, Code::ProtocolViolation, "{wire}");
            assert_eq!(refused.message, words, "{wire}");
        }
        assert!(
            refuse_source_not_as_typed("dangling", &tmp.path().join("dangling"), false)
                .await
                .is_ok(),
            "a link to nothing typed as itself is there"
        );
    }

    /// TREE_FIDELITY D12 (slice 2): the root a pull reads is the one the
    /// resolver checked, held — a directory of the module that is exchanged
    /// for a link out of it after the open resolved is not read through:
    /// what is read is what the module held. Read by the resolved path, the
    /// other tree's file was read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_source_is_read_beneath_the_root_the_resolver_held() {
        use std::io::Read as _;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (module, outside) = (base.join("module"), base.join("outside"));
        std::fs::create_dir_all(module.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(module.join("d/f.txt"), b"inside").unwrap();
        std::fs::write(outside.join("f.txt"), b"SECRET").unwrap();
        let modules = Arc::new(Mutex::new(HashMap::from([(
            "m".to_string(),
            ModuleConfig {
                name: "m".into(),
                path: module.clone(),
                canonical_root: module.clone(),
                read_only: false,
                _comment: None,
                delegation_allowed: true,
            },
        )])));
        let resolver = make_open_resolver(modules, None);
        let open = SessionOpen {
            module: "m".into(),
            path: "d/".into(),
            initiator_role: TransferRole::Destination as i32,
            ..Default::default()
        };
        let resolved = resolver(&open).await.expect("the open resolves");
        // After the open resolved: `d` exchanged for a link out.
        std::fs::rename(module.join("d"), module.join("d.saved")).unwrap();
        std::os::unix::fs::symlink(&outside, module.join("d")).unwrap();
        let held = resolved.source_root.expect("a served source is held");
        let mut bytes = Vec::new();
        held.open_regular(std::path::Path::new("f.txt"))
            .expect("read beneath the root held")
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"inside");

        // And a root that leads out of the module is refused at the open —
        // typed to be gone through (`d/`). TREE_FIDELITY D3 (`tf-5e`): typed
        // as itself (`d`) it is the link, held by its name in the directory
        // that holds it, and nothing it points to is reached: not refused,
        // and never read through.
        let escaping = SessionOpen {
            module: "m".into(),
            path: "d/".into(),
            initiator_role: TransferRole::Destination as i32,
            ..Default::default()
        };
        assert!(resolver(&escaping).await.is_err());
        let itself = SessionOpen {
            path: "d".into(),
            ..escaping
        };
        let resolved = resolver(&itself).await.expect("the link itself resolves");
        let held = resolved.source_root.expect("held");
        assert!(
            held.open_regular(std::path::Path::new("f.txt")).is_err(),
            "nothing is read through it"
        );
        use blit_core::remote::transfer::source::{FsTransferSource, TransferSource as _};
        let source = FsTransferSource::rooted(resolved.root.clone(), held);
        let (mut headers, mut scan) = source.scan(None, Arc::default());
        let mut listed = Vec::new();
        while let Some(header) = headers.recv().await {
            listed.push(header);
        }
        scan.finish().await.expect("the scan completes");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(blit_core::entry_kind::is_link(&listed[0]), "{listed:?}");
        assert_eq!(listed[0].relative_path, "");
        assert_eq!(
            blit_core::link::target_of(&listed[0]).map(|link| link.target.clone()),
            Some(outside.as_os_str().as_encoded_bytes().to_vec()),
            "what the link holds, read where it stands"
        );
    }

    /// TREE_FIDELITY D3, D12 (`tf-5e`): a source typed as itself is judged by
    /// the directory that holds its last name, which must lie in the module:
    /// one reached through a link on the way that leads out is refused by
    /// the resolver's own containment check — the name in it never followed,
    /// nothing there looked at.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_typed_as_itself_in_a_directory_out_of_the_module_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (module, outside) = (base.join("module"), base.join("outside"));
        std::fs::create_dir_all(&module).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink("x", outside.join("link")).unwrap();
        std::os::unix::fs::symlink(&outside, module.join("away")).unwrap();
        let modules = Arc::new(Mutex::new(HashMap::from([(
            "m".to_string(),
            ModuleConfig {
                name: "m".into(),
                path: module.clone(),
                canonical_root: module.clone(),
                read_only: false,
                _comment: None,
                delegation_allowed: true,
            },
        )])));
        let resolver = make_open_resolver(modules, None);
        let open = SessionOpen {
            module: "m".into(),
            path: "away/link".into(),
            initiator_role: TransferRole::Destination as i32,
            ..Default::default()
        };
        let Err(refused) = resolver(&open).await else {
            panic!("a directory out of the module is no source's");
        };
        // TREE_FIDELITY D12 (`tf-5i`): by the resolver's walk beneath the
        // module, which looks at nothing outside it — in `rm`'s words, the
        // path named as the request named it, and nothing of where it leads.
        assert_eq!(
            refused.message, "path containment: 'away': the path leaves the module",
            "the resolver's own check"
        );
    }

    /// TREE_FIDELITY D2 (slice 2): a pull's source is WALKED beneath the
    /// root the resolver checked and held, by descriptor — the module's
    /// `d`, exchanged for a link out of the module after the open resolved,
    /// is walked as the directory the module held: the manifest names its
    /// file with its own size, and nothing of the tree the link leads to.
    /// Walked by the resolved path, the walk went through the link and
    /// listed the outside tree's names and sizes. The control, nothing
    /// exchanged, lists the same.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_source_is_walked_beneath_the_root_the_resolver_held() {
        use blit_core::remote::transfer::source::{FsTransferSource, TransferSource as _};
        for exchanged in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().canonicalize().unwrap();
            let (module, outside) = (base.join("module"), base.join("outside"));
            std::fs::create_dir_all(module.join("d/in")).unwrap();
            std::fs::create_dir_all(outside.join("in")).unwrap();
            std::fs::write(module.join("d/f.txt"), b"inside").unwrap();
            std::fs::write(module.join("d/in/g.txt"), b"in").unwrap();
            std::fs::write(outside.join("f.txt"), b"OUTSIDE!!").unwrap();
            std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
            std::fs::write(outside.join("in/g.txt"), b"OUTSIDE").unwrap();
            let modules = Arc::new(Mutex::new(HashMap::from([(
                "m".to_string(),
                ModuleConfig {
                    name: "m".into(),
                    path: module.clone(),
                    canonical_root: module.clone(),
                    read_only: false,
                    _comment: None,
                    delegation_allowed: true,
                },
            )])));
            let resolver = make_open_resolver(modules, None);
            let open = SessionOpen {
                module: "m".into(),
                path: "d/".into(),
                initiator_role: TransferRole::Destination as i32,
                ..Default::default()
            };
            let resolved = resolver(&open).await.expect("the open resolves");
            if exchanged {
                std::fs::rename(module.join("d"), base.join("d.saved")).unwrap();
                std::os::unix::fs::symlink(&outside, module.join("d")).unwrap();
            }
            let held = resolved.source_root.expect("a served source is held");
            let source = FsTransferSource::rooted(resolved.root.clone(), held);
            let (mut headers, mut scan) = source.scan(None, Arc::default());
            let mut listed = Vec::new();
            while let Some(header) = headers.recv().await {
                listed.push((header.relative_path, header.size));
            }
            scan.finish().await.expect("the scan completes");
            listed.sort();
            // TREE_FIDELITY slice 3: with the directories the source carries
            // — `in`, and the source's own root.
            assert_eq!(
                listed,
                [
                    (String::new(), 0),
                    ("f.txt".to_string(), 6),
                    ("in".to_string(), 0),
                    ("in/g.txt".to_string(), 2)
                ],
                "exchanged {exchanged}: what the module held, and nothing outside it"
            );
        }
    }

    /// TREE_FIDELITY D12 (slice 2): a served DESTINATION is held where the
    /// daemon's resolver judged it, and written beneath that: its directory
    /// exchanged for a link out of the module after the open resolved, what
    /// is written lands in the directory held and nothing outside. One not
    /// there yet is made beneath the module by descriptor. One that leads
    /// out of the module is refused at the open. Written beneath the
    /// resolved path, the file went where the link led.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_destination_is_written_beneath_the_root_the_resolver_held() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let (module, outside) = (base.join("module"), base.join("outside"));
        std::fs::create_dir_all(module.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let modules = Arc::new(Mutex::new(HashMap::from([(
            "m".to_string(),
            ModuleConfig {
                name: "m".into(),
                path: module.clone(),
                canonical_root: module.clone(),
                read_only: false,
                _comment: None,
                delegation_allowed: true,
            },
        )])));
        let resolver = make_open_resolver(modules, None);
        let pushed_to = |path: &str| SessionOpen {
            module: "m".into(),
            path: path.into(),
            initiator_role: TransferRole::Source as i32,
            ..Default::default()
        };
        let resolved = resolver(&pushed_to("d")).await.expect("the open resolves");
        let held = resolved
            .destination_root
            .clone()
            .expect("a served destination is held");
        // After the open resolved: `d` exchanged for a link out.
        std::fs::rename(module.join("d"), module.join("d.saved")).unwrap();
        std::os::unix::fs::symlink(&outside, module.join("d")).unwrap();
        blit_core::copy::create_dirs_within(&resolved.root.join("sub"), Some(&held)).unwrap();
        drop(
            blit_core::copy::create_regular_within(&resolved.root.join("sub/f.txt"), Some(&held))
                .expect("written beneath the root held"),
        );
        assert!(module.join("d.saved/sub/f.txt").is_file());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // Not there yet: made beneath the module, by descriptor.
        let resolved = resolver(&pushed_to("new/deeper"))
            .await
            .expect("the open resolves");
        let held = resolved
            .destination_root
            .clone()
            .expect("a served destination is held");
        blit_core::copy::create_dirs_within(&resolved.root, Some(&held)).unwrap();
        assert!(module.join("new/deeper").is_dir());

        // And a root that leads out of the module is refused at the open.
        assert!(resolver(&pushed_to("d/x")).await.is_err());
    }

    #[test]
    fn status_to_fault_maps_not_found_to_module_unknown() {
        let fault = status_to_fault(Status::not_found("module 'x' not found"));
        assert_eq!(fault.code, Code::ModuleUnknown);
        assert!(fault.message.contains("not found"));
    }

    #[test]
    fn status_to_fault_maps_permission_denied_to_protocol_violation() {
        let fault = status_to_fault(Status::permission_denied("path containment: escape"));
        assert_eq!(fault.code, Code::ProtocolViolation);
    }

    #[test]
    fn status_to_fault_maps_invalid_argument_to_protocol_violation() {
        let fault = status_to_fault(Status::invalid_argument("path not allowed"));
        assert_eq!(fault.code, Code::ProtocolViolation);
    }
}
