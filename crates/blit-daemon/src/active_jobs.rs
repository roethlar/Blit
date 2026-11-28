//! In-memory registry of in-flight transfers on the daemon.
//!
//! Milestone B of `docs/plan/TUI_DESIGN.md` §6.3: the always-on
//! `ActiveJobs` table that `GetState.active[]` will read from
//! once the RPC lands in a later sub-slice. Populated at the
//! dispatch boundary in `service/core.rs`; rows are drained on
//! RPC completion via the RAII guard returned by [`register`].
//!
//! Scope so far:
//!
//! - `b-1-active-jobs`: table struct + `ActiveJob` row +
//!   `ActiveJobKind`, `register(...) -> ActiveJobGuard` with
//!   a synchronous Drop that removes the row, `snapshot()`
//!   for the future `GetState` reader, and wiring at the
//!   `pull` and `delegated_pull` dispatch sites (the `pull`
//!   site has since died with the Pull RPC at ue-r2-1h).
//! - `b-2-set-endpoint` (mechanism since replaced): rows whose
//!   endpoint arrives mid-stream register at dispatch with empty
//!   module/path strings and are filled in later — today via
//!   `ActiveJobUpdater::set_kind_and_endpoint` when a served
//!   session's open resolves (otp-10b-2 F4; the streaming-RPC
//!   `set_endpoint` died with those RPCs at otp-10c-2). All four
//!   `ActiveJobKind` variants were constructed
//!   on the wire path as of this slice — no longer true since
//!   ue-r2-1h deleted the Pull RPC: `Pull` rows now exist only
//!   via recents-history rehydration (see
//!   [`ActiveJobKind::supports_cancellation`]).
//! - `b-3-recent-ring`: bounded recent-runs ring of
//!   [`TransferRecord`] entries on `ActiveJobs`, pushed by
//!   Drop alongside the table removal. Outcome capture via
//!   [`ActiveJobGuard::record_outcome`]; spawn closures in
//!   `service/core.rs` call it before dropping the guard.
//!   Default ring depth [`DEFAULT_RECENT_LIMIT`] (50);
//!   configurable via `ActiveJobs::with_recent_limit`.
//! - `b-4-getstate`: `GetState` RPC reads from `snapshot()` +
//!   `recent()`. No active_jobs changes — wire-layer only.
//! - `b-5-jobs-list`: CLI `blit jobs list <remote>` consumes
//!   `GetState`. Also wire-layer only.
//! - `m-jobs-1-cancel-token`: per-row [`CancellationToken`]
//!   plumbing. `register` mints a token, `cancel(id)` fires
//!   it, `ActiveJobGuard::cancellation_token()` exposes it
//!   to handlers. `delegated_pull` spawn closure now races
//!   the token against the handler future, so a
//!   forthcoming `CancelJob` RPC can drop in-flight
//!   delegated transfers.
//! - `c-1a-byte-counter-api`: per-row [`Arc<AtomicU64>`] for
//!   `bytes_completed`. [`ActiveJobGuard::bytes_counter`]
//!   hands out a clonable
//!   [`blit_core::remote::transfer::ByteProgressSink`] wrapping
//!   that Arc. Reports against the sink land in
//!   `GetState.active[].bytes_completed` and (on Drop)
//!   `GetState.recent[].bytes`. The sink type lives in
//!   `blit-core` so the data-plane write loop
//!   (`receive_stream_double_buffered`) can take it as a
//!   parameter without `blit-core` depending on `blit-daemon`
//!   (the dependency goes the other way). rel-5 also threads
//!   manifest byte/file totals, completed files, and carrier outcome
//!   through the same per-row progress state.
//!
//! Out of scope (next sub-slices):
//!
//! - `CancelJob` RPC + CLI verb (`m-jobs-2-cancel-rpc`).
//! - `detach` field on `DelegatedPullRequest` + spawn-closure
//!   lifecycle change (`m-jobs-3-detach`).
//! - Per-job event ring inside each row (`m-jobs-4-events`).
//! - `SubscribeRequest.transfer_id_filter` proto field
//!   (`m-jobs-5-subscribe-filter`).
//! - `blit jobs watch` polling CLI (`m-jobs-6-watch`).
//! - Throughput EWMA; current throughput is the exact most-recent tick.
//!
//! ## Locking
//!
//! The table is guarded by [`std::sync::Mutex`] rather than
//! `tokio::sync::Mutex`. The protected work is purely
//! in-memory (HashMap insert / remove / cloned-values
//! collect) so the critical section is short — bounded by the
//! number of active transfers, which is small relative to the
//! cost of any single transfer. A standard mutex gives Drop a
//! deterministic synchronous removal path: after
//! `ActiveJobGuard` is dropped, the row is gone. An async
//! mutex would force Drop to either spawn an unawaited
//! cleanup task or use `try_lock` with a fallback — both leak
//! the RAII contract `GetState.active[]` will rely on.
//! Round-1 of this slice used `tokio::sync::Mutex` + the
//! try_lock-then-spawn pattern; the reviewer caught it.

use blit_core::generated::DaemonEvent;
use blit_core::not_carried::NotCarriedCounts;
use blit_core::remote::transfer::{ByteProgressSink, ProgressEvent};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

/// Default depth of the recent-runs ring buffer. Mirrors the
/// `GetStateRequest.recent_limit = 0 → 50` default the design
/// doc (§6.3) calls for. Carried as a constant here so b-3
/// can land before the proto types.
pub const DEFAULT_RECENT_LIMIT: usize = 50;

/// Capacity of each `ActiveJob`'s per-row event ring. Holds the
/// most recent N events emitted for that transfer so a c-5b
/// `Subscribe(replay_recent=true, transfer_id_filter=X)` can
/// replay the in-flight history to a late-joining client.
///
/// Sized to comfortably hold one TransferStarted + many
/// TransferProgress events (10 Hz × a few seconds of history
/// is plenty for a TUI joining mid-transfer). Terminal events
/// never land here — they're emitted AFTER row drain (c-3
/// round 2), at which point the ring is gone with the row.
pub const JOB_EVENT_RING_CAP: usize = 64;

/// What kind of transfer a row represents. Mirrors the
/// dispatch sites in `service/core.rs` and maps to the wire
/// enum through [`ActiveJobKind::to_wire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveJobKind {
    Push,
    Pull,
    PullSync,
    DelegatedPull,
}

impl ActiveJobKind {
    /// Stable lowercased names used by policy tests.
    #[cfg(test)]
    pub fn as_str(self) -> &'static str {
        match self {
            ActiveJobKind::Push => "push",
            ActiveJobKind::Pull => "pull",
            ActiveJobKind::PullSync => "pull_sync",
            ActiveJobKind::DelegatedPull => "delegated_pull",
        }
    }

    /// Wire-shape conversion to the `TransferKind` proto enum.
    /// Used by the `GetState` handler.
    pub fn to_wire(self) -> blit_core::generated::TransferKind {
        use blit_core::generated::TransferKind as Wire;
        match self {
            ActiveJobKind::Push => Wire::Push,
            ActiveJobKind::Pull => Wire::Pull,
            ActiveJobKind::PullSync => Wire::PullSync,
            ActiveJobKind::DelegatedPull => Wire::DelegatedPull,
        }
    }

    /// Whether `CancelJob` dispatch fires this kind's cancellation
    /// token. Every kind that can hold an active row — Push,
    /// PullSync, and DelegatedPull (D-2026-07-04-3). This is
    /// **policy**, not handler capability: all three dispatchers
    /// race their handler against the row token (w4-3 wired the
    /// streaming pair), so a fired token tears the transfer down
    /// promptly and a still-connected client gets a terminal
    /// `Status::cancelled`. The earlier DelegatedPull-only policy
    /// ("the CLI is in the byte path — disconnecting IS the
    /// cancel") predates that wiring; cancel-from-anywhere (a
    /// second terminal, the TUI) is strictly more operable than
    /// find-and-kill-the-client, so the owner flipped it. `Pull`
    /// stays gated off: the Pull RPC was deleted in ue-r2-1h, rows
    /// of that kind survive only in recents-history rehydration,
    /// and no active `Pull` row can exist to cancel.
    pub fn supports_cancellation(self) -> bool {
        !matches!(self, ActiveJobKind::Pull)
    }
}

/// Outcome of an [`ActiveJobs::cancel_authorized`] call. The
/// `CancelJob` RPC handler maps each variant onto a distinct
/// gRPC status:
///
/// - `Cancelled` → `Code::Ok` with a body acknowledging the
///   cancel was fired.
/// - `Unsupported` → `Code::FailedPrecondition` — CancelJob
///   dispatch policy gates the kind off. Since D-2026-07-04-3
///   flipped push/pull_sync on, only the history-only `Pull`
///   kind is gated, and no active `Pull` row can exist — the
///   variant survives as the policy's escape hatch and for
///   test shape, not as a reachable production outcome.
/// - `NotFound` → `Code::NotFound` — no active row matches
///   the requested transfer_id.
/// - `Unauthorized` → `Code::PermissionDenied` — the caller is not
///   the peer that started the transfer (audit-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    Unsupported,
    NotFound,
    Unauthorized,
}

/// One row of the `ActiveJobs` table. Fields mirror the
/// `ActiveTransfer` proto message returned by `GetState`.
///
/// The `GetState` handler renders these fields into the wire row.
#[derive(Debug, Clone)]
pub struct ActiveJob {
    pub transfer_id: String,
    pub kind: ActiveJobKind,
    /// Remote address of the connecting peer, as observed by
    /// tonic (`"<ip>:<port>"`) — or `"unknown"` when the
    /// transport didn't surface one (in-process tests).
    pub peer: String,
    /// Module name on the daemon. Empty string for streaming
    /// RPCs whose module arrives in the first frame and hasn't
    /// been populated yet — see the b-2 follow-up.
    pub module: String,
    /// Module-relative path the transfer targets. Same
    /// "empty until first frame" caveat as `module` for
    /// streaming RPCs.
    pub path: String,
    /// Unix milliseconds at which the row was registered.
    pub start_unix_ms: u64,
    /// Cumulative bytes the data plane has reported writing for
    /// this transfer. Read from the per-row atomic at `snapshot()` time.
    pub bytes_completed: u64,
    /// Sum of payload bytes represented by the needed manifest entries.
    pub bytes_total: u64,
    /// Files whose payload records completed.
    pub files_completed: u64,
    /// Files represented by the needed manifest entries.
    pub files_total: u64,
    /// The run the job belongs to (JOB_LOGS jl-2); empty until known.
    pub run_id: String,
}

/// One entry in the recent-runs ring buffer. Fields mirror
/// the `TransferRecord` proto message returned in
/// `GetState.recent[]`.
///
/// The `GetState` handler renders these fields into the wire row.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TransferRecord {
    pub transfer_id: String,
    pub kind: ActiveJobKind,
    pub peer: String,
    pub module: String,
    pub path: String,
    pub start_unix_ms: u64,
    /// `unix_ms_at_drop - start_unix_ms`, saturating at zero
    /// so a clock skew between registration and drain doesn't
    /// produce a wraparound.
    pub duration_ms: u64,
    /// Total bytes the data plane reported for this transfer.
    /// Snapshotted from the per-row atomic at Drop time.
    pub bytes: u64,
    /// Files whose payload records completed before the row drained.
    #[serde(default)]
    pub files: u64,
    /// Whether payload used the in-stream gRPC carrier rather than TCP.
    #[serde(default)]
    pub tcp_fallback_used: bool,
    /// Files that failed on their own while the job went on (jl-1c). A
    /// record from before this field reads as zero.
    #[serde(default)]
    pub files_failed: u64,
    /// The run the job belonged to, the ID its log is kept under (jl-2).
    #[serde(default)]
    pub run_id: String,
    /// cancelled-record-zero-counts: entries the job deleted as a mirror's
    /// destination. A record from before this field reads as zero.
    #[serde(default)]
    pub entries_deleted: u64,
    /// cancel-has-no-kind: the job was cancelled. A record from before this
    /// field reads as not.
    #[serde(default)]
    pub cancelled: bool,
    /// TREE_FIDELITY D9 (slice 3): the directories the job's destination
    /// made, from its summary. A record from before this field reads as
    /// zero.
    #[serde(default)]
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links the job's destination made,
    /// from its summary. A record from before this field reads as zero.
    #[serde(default)]
    pub links_made: u64,
    /// TREE_FIDELITY D9 (slice 5): of `files_failed`, how many were
    /// directories' entries and how many links', from the summary's exact
    /// failed-path set; `None` where it could not say it of every one, and
    /// in a record from before this field.
    #[serde(default)]
    pub failed_by_kind: Option<(u64, u64)>,
    /// TREE_FIDELITY D9 (slice 4): what the job's source did not carry, by
    /// kind, from its summary. A record from before this field reads as
    /// none.
    #[serde(default, skip_serializing_if = "NotCarriedCounts::is_empty")]
    pub not_carried: NotCarriedCounts,
    /// `true` if the handler reported success (Subscribe-era
    /// `TransferComplete`); `false` if it failed or the
    /// guard drained without a recorded outcome (panic,
    /// client cancellation before the handler reached the
    /// outcome-capture call).
    pub ok: bool,
    /// Empty when `ok == true`. Otherwise the handler's
    /// `Status::message()` for failures, or a short
    /// "cancelled before outcome recorded" marker when the
    /// guard drained without [`ActiveJobGuard::record_outcome`]
    /// being called.
    pub error_message: String,
}

/// One row's worth of progress data, returned by
/// [`ActiveJobs::snapshot_progress_samples`] for the c-4
/// ticker to fold into `TransferProgress` events.
#[derive(Debug, Clone)]
pub struct ProgressSample {
    pub transfer_id: String,
    pub bytes_completed: u64,
    pub bytes_total: u64,
    pub files_completed: u64,
    pub files_total: u64,
    /// Instantaneous rate over the tick window — `delta_bytes *
    /// 1000 / delta_ms`. Zero on the same-ms first tick.
    pub throughput_bps: u64,
}

#[derive(Default)]
struct JobProgressCounters {
    bytes_completed: Arc<AtomicU64>,
    bytes_total: AtomicU64,
    files_completed: AtomicU64,
    files_total: AtomicU64,
    tcp_fallback_used: AtomicBool,
    files_failed: AtomicU64,
    /// cancelled-record-zero-counts: entries the destination deleted.
    entries_deleted: AtomicU64,
    /// TREE_FIDELITY D9 (slice 3): directories the destination made, from
    /// the summary.
    directories_made: AtomicU64,
    /// TREE_FIDELITY D9 (slice 5): links the destination made, from the
    /// summary.
    links_made: AtomicU64,
    /// TREE_FIDELITY D9 (slice 5): the failed entries by kind (directories,
    /// links), from the summary, where it says it of every one.
    failed_by_kind: Mutex<Option<(u64, u64)>>,
    /// TREE_FIDELITY D9 (slice 4): what the source did not carry, by kind,
    /// from the summary.
    not_carried: Mutex<NotCarriedCounts>,
}

/// Cumulative progress snapshot shared by GetState, daemon events, delegated
/// response progress, and terminal records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobProgressSnapshot {
    pub bytes_completed: u64,
    pub bytes_total: u64,
    pub files_completed: u64,
    pub files_total: u64,
    pub tcp_fallback_used: bool,
    pub files_failed: u64,
    /// cancelled-record-zero-counts: entries the destination deleted, as
    /// they were deleted.
    pub entries_deleted: u64,
    /// TREE_FIDELITY D9 (slice 3): directories the destination made, from
    /// the summary.
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): links the destination made, from the
    /// summary.
    pub links_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the failed entries by kind (directories,
    /// links), from the summary, where it says it of every one.
    pub failed_by_kind: Option<(u64, u64)>,
    /// TREE_FIDELITY D9 (slice 4): what the source did not carry, by kind,
    /// from the summary.
    pub not_carried: NotCarriedCounts,
}

impl JobProgressSnapshot {
    /// cancelled-record-zero-counts: this job's account as the DESTINATION
    /// of a transfer that ended before its end — what it wrote whole, the
    /// bytes, what it deleted and what failed — for the initiator's record.
    pub fn account_so_far(&self) -> blit_core::generated::AccountSoFar {
        blit_core::generated::AccountSoFar {
            files_copied: self.files_completed,
            bytes_copied: self.bytes_completed,
            entries_deleted: self.entries_deleted,
            files_failed: self.files_failed,
        }
    }
}

/// Cloneable producer handle for one active job's progress counters.
#[derive(Clone)]
pub struct ActiveJobProgress {
    counters: Arc<JobProgressCounters>,
}

impl ActiveJobProgress {
    /// Fold source-side progress. Source payload events are the byte producer.
    pub fn report_source_event(&self, event: &ProgressEvent) {
        self.report_event(event, true);
    }

    /// Fold destination-side progress. Destination bytes are already reported
    /// chunk-by-chunk through `ByteProgressSink`, so payload events contribute
    /// files but do not double-count bytes.
    pub fn report_destination_event(&self, event: &ProgressEvent) {
        self.report_event(event, false);
    }

    fn report_event(&self, event: &ProgressEvent, report_payload_bytes: bool) {
        match event {
            ProgressEvent::ManifestBatch { files, bytes } => {
                atomic_saturating_add(&self.counters.files_total, *files as u64);
                atomic_saturating_add(&self.counters.bytes_total, *bytes);
            }
            ProgressEvent::Payload { files, bytes } => {
                atomic_saturating_add(&self.counters.files_completed, *files as u64);
                if report_payload_bytes {
                    atomic_saturating_add(&self.counters.bytes_completed, *bytes);
                }
            }
            ProgressEvent::FileComplete { .. } => {
                atomic_saturating_add(&self.counters.files_completed, 1);
            }
            // Source-walk liveness (clp-1) is not a denominator and not
            // completed work: a jobs row tracks the manifest/need totals
            // it already folds above, so this lane contributes nothing.
            ProgressEvent::Enumerated { .. } => {}
            // pfc-4: the destination did not land these files, so a row
            // that already counted them completed must give them back,
            // and its byte lane must take the summary's authoritative
            // total — the same reconciliation `ProgressTotals` applies.
            // The byte half rides the same `report_payload_bytes` gate as
            // `Payload`: only the source lane feeds this row's bytes from
            // progress events (the destination lane's bytes come from
            // `ByteProgressSink`), and only a SOURCE end emits this event
            // at all. `finish` re-stores the same summary totals at
            // close; this makes the live row converge before then.
            ProgressEvent::SummaryReconciled {
                files_failed: _,
                files_landed,
                bytes_landed,
            } => {
                // cr-ssc4-3: adopt the destination's landed count (a skip
                // that never completed has nothing to give back).
                self.counters
                    .files_completed
                    .store(*files_landed, Ordering::Relaxed);
                if report_payload_bytes {
                    self.counters
                        .bytes_completed
                        .store(*bytes_landed, Ordering::Relaxed);
                }
            }
            // cancelled-record-zero-counts: the destination's deletions and
            // failures as they happen, so a job that ends before its summary
            // still has its account; the summary's count of failures
            // replaces this one when it comes (`note_files_failed`). The
            // source's lane names no file the destination failed or
            // deleted.
            ProgressEvent::Deleted { .. } if !report_payload_bytes => {
                atomic_saturating_add(&self.counters.entries_deleted, 1);
            }
            ProgressEvent::FileFailed { .. } if !report_payload_bytes => {
                atomic_saturating_add(&self.counters.files_failed, 1);
            }
            // Phase signals (clp-2) carry no counts; a jobs row reports
            // numbers, so they move nothing here. Nor do the names a job
            // log keeps (jl-1b).
            ProgressEvent::DiffComplete
            | ProgressEvent::DeleteBegin
            | ProgressEvent::FileFailed { .. }
            | ProgressEvent::Deleted { .. }
            | ProgressEvent::FileSize { .. }
            | ProgressEvent::NotCarried { .. } => {}
        }
    }

    /// Converge terminal counters onto the scorer's authoritative summary.
    /// Totals remain at least as large as the completed work when no manifest
    /// denominator was observed.
    pub fn finish(&self, files: u64, bytes: u64, tcp_fallback_used: bool) {
        self.counters
            .bytes_completed
            .store(bytes, Ordering::Relaxed);
        self.counters
            .files_completed
            .store(files, Ordering::Relaxed);
        self.counters
            .bytes_total
            .fetch_max(bytes, Ordering::Relaxed);
        self.counters
            .files_total
            .fetch_max(files, Ordering::Relaxed);
        self.counters
            .tcp_fallback_used
            .store(tcp_fallback_used, Ordering::Relaxed);
    }

    /// The job's count of files that failed on their own, from its
    /// summary (jl-1c).
    pub fn note_files_failed(&self, files_failed: u64) {
        self.counters
            .files_failed
            .store(files_failed, Ordering::Relaxed);
    }

    /// TREE_FIDELITY D9 (slice 3): the directories the job's destination
    /// made, from its summary.
    pub fn note_directories_made(&self, directories_made: u64) {
        self.counters
            .directories_made
            .store(directories_made, Ordering::Relaxed);
    }

    /// TREE_FIDELITY D9 (slice 5): the links the job's destination made,
    /// from its summary.
    pub fn note_links_made(&self, links_made: u64) {
        self.counters
            .links_made
            .store(links_made, Ordering::Relaxed);
    }

    /// TREE_FIDELITY D9 (slice 5): the job's failed entries by kind, from
    /// its summary's exact failed-path set
    /// ([`blit_core::entry_kind::failed_by_kind`]).
    pub fn note_failed_by_kind(&self, failed_by_kind: Option<(u64, u64)>) {
        *self
            .counters
            .failed_by_kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = failed_by_kind;
    }

    /// TREE_FIDELITY D9 (slice 4): what the job's source did not carry, by
    /// kind, from its summary.
    pub fn note_not_carried(&self, not_carried: &[blit_core::generated::NotCarriedCount]) {
        *self
            .counters
            .not_carried
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = NotCarriedCounts::from_wire(not_carried);
    }

    pub fn snapshot(&self) -> JobProgressSnapshot {
        progress_snapshot(&self.counters)
    }
}

fn atomic_saturating_add(counter: &AtomicU64, delta: u64) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
        Some(value.saturating_add(delta))
    });
}

fn progress_snapshot(counters: &JobProgressCounters) -> JobProgressSnapshot {
    JobProgressSnapshot {
        bytes_completed: counters.bytes_completed.load(Ordering::Relaxed),
        bytes_total: counters.bytes_total.load(Ordering::Relaxed),
        files_completed: counters.files_completed.load(Ordering::Relaxed),
        files_total: counters.files_total.load(Ordering::Relaxed),
        tcp_fallback_used: counters.tcp_fallback_used.load(Ordering::Relaxed),
        files_failed: counters.files_failed.load(Ordering::Relaxed),
        entries_deleted: counters.entries_deleted.load(Ordering::Relaxed),
        directories_made: counters.directories_made.load(Ordering::Relaxed),
        links_made: counters.links_made.load(Ordering::Relaxed),
        failed_by_kind: *counters
            .failed_by_kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        not_carried: *counters
            .not_carried
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    }
}

/// In-memory registry, shared between the dispatch boundary and
/// future `GetState` reads.
#[derive(Clone)]
pub struct ActiveJobs {
    inner: Arc<Inner>,
}

/// Internal table row pairing the wire-shape `ActiveJob`
/// snapshot data with the per-transfer cancellation token.
/// Stored in a single locked map so:
///
/// 1. `snapshot()` and `cancel(id)` see a consistent view —
///    a row visible in `snapshot()` always has a cancellation
///    entry, and vice versa.
/// 2. `cancel(id)` can inspect the row's `kind` to decide
///    cancellable / unsupported atomically with the token
///    lookup, no parallel-map race.
///
/// Round-1 of m-jobs-1 used parallel `table` + `cancellations`
/// maps; the reviewer caught two races (snapshot-then-cancel
/// returning `false`, and `cancel` returning `true` for kinds
/// that ignore the token).
struct TableEntry {
    /// Snapshot fields. Cloned into the public `ActiveJob`
    /// shape at `snapshot()` time, with `bytes_completed`
    /// loaded from the shared progress counters.
    job: ActiveJob,
    cancellation: CancellationToken,
    /// Per-row byte/file counters and carrier outcome. The byte atomic is
    /// cloned into every [`ByteProgressSink`]; snapshots, events, and Drop
    /// read the full shared state.
    progress: Arc<JobProgressCounters>,
    /// c-4: byte counter value observed by the most recent
    /// `snapshot_progress_samples` call. Used to compute
    /// per-tick byte deltas for the `TransferProgress.throughput_bps`
    /// field. Initialized to 0; updated atomically each tick.
    last_progress_bytes: AtomicU64,
    /// c-4: unix-ms timestamp of the most recent
    /// `snapshot_progress_samples` call against this row.
    /// Initialized to the row's `start_unix_ms`, so the first
    /// tick computes throughput over `(now - start)`.
    last_progress_unix_ms: AtomicU64,
    /// c-5b: per-row event ring. Pushed under the table lock
    /// by [`ActiveJobs::emit_event`]; cloned under the same
    /// lock by [`ActiveJobs::subscribe_with_ring`] for replay.
    /// Bounded to [`JOB_EVENT_RING_CAP`] — oldest entries
    /// drop on overflow.
    events_ring: VecDeque<DaemonEvent>,
}

struct Inner {
    table: Mutex<HashMap<String, TableEntry>>,
    /// Bounded ring of completed transfers, drained from
    /// `table` by [`ActiveJobGuard::Drop`]. Push at the back,
    /// trim from the front, so iteration order is
    /// oldest-first; callers reading `GetState.recent[]` will
    /// typically reverse for display.
    recent: Mutex<VecDeque<TransferRecord>>,
    /// Maximum number of entries kept in `recent`. Sized at
    /// construction so the `DEFAULT_RECENT_LIMIT` constant
    /// stays the only place the default is named.
    recent_limit: usize,
    /// Monotonic counter feeding [`mint_transfer_id`]. Keeps ids
    /// unique within a single millisecond when multiple
    /// transfers register at the same instant.
    counter: AtomicU64,
    /// rec-1: persistence signal. Empty by default — `ActiveJobs::new`
    /// and the test constructors leave persistence off, so they touch
    /// no disk. [`ActiveJobs::arm_persistence`] installs the sender
    /// (once) at daemon startup; after that, [`ActiveJobGuard::drop`]
    /// pings it whenever it appends to the ring, and the writer task
    /// rewrites `recents.jsonl`. A unit `()` signal (not the record)
    /// keeps the ring the single source of truth — the writer reads the
    /// current bounded ring rather than reconstructing it from a stream
    /// of deltas.
    persist_tx: OnceLock<mpsc::UnboundedSender<()>>,
}

impl ActiveJobs {
    /// Construct a registry with the default recent-runs
    /// ring depth ([`DEFAULT_RECENT_LIMIT`] = 50).
    pub fn new() -> Self {
        Self::with_recent_limit(DEFAULT_RECENT_LIMIT)
    }

    /// Construct a registry with a custom recent-runs ring
    /// depth. `limit == 0` is allowed and disables the ring
    /// (Drop still removes the active row; nothing is
    /// preserved).
    pub fn with_recent_limit(limit: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                table: Mutex::new(HashMap::new()),
                recent: Mutex::new(VecDeque::with_capacity(limit)),
                recent_limit: limit,
                counter: AtomicU64::new(0),
                persist_tx: OnceLock::new(),
            }),
        }
    }

    /// Insert a row and return a guard that removes it on drop.
    ///
    /// For RPCs whose module + path are known at dispatch
    /// (`delegated_pull`) the caller passes them directly. A
    /// served `Transfer` session passes empty strings and its
    /// open hook fills the row via
    /// [`ActiveJobUpdater::set_kind_and_endpoint`] once the
    /// `SessionOpen` resolves.
    ///
    /// Sync because the table is `std::sync::Mutex`-guarded;
    /// callers in async dispatch handlers don't need to
    /// `.await` (the critical section is bounded by the size
    /// of the table, which is small).
    pub fn register(
        &self,
        kind: ActiveJobKind,
        peer: String,
        module: String,
        path: String,
    ) -> ActiveJobGuard {
        let transfer_id = mint_transfer_id(&self.inner.counter);
        let start_unix_ms = unix_ms_now();
        let row = ActiveJob {
            transfer_id: transfer_id.clone(),
            kind,
            peer,
            module,
            path,
            start_unix_ms,
            bytes_completed: 0,
            bytes_total: 0,
            files_completed: 0,
            files_total: 0,
            run_id: String::new(),
        };
        let cancellation = CancellationToken::new();
        let progress = Arc::new(JobProgressCounters::default());
        let entry = TableEntry {
            job: row,
            cancellation: cancellation.clone(),
            progress: Arc::clone(&progress),
            last_progress_bytes: AtomicU64::new(0),
            last_progress_unix_ms: AtomicU64::new(start_unix_ms),
            events_ring: VecDeque::with_capacity(JOB_EVENT_RING_CAP),
        };
        self.inner
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(transfer_id.clone(), entry);
        ActiveJobGuard {
            inner: Arc::clone(&self.inner),
            transfer_id,
            start_unix_ms,
            outcome: Mutex::new(None),
            cancellation,
            progress,
        }
    }

    /// Test-only authorization-free cancellation helper. Production
    /// callers use [`Self::cancel_authorized`].
    ///
    /// Idempotent for `Cancelled`: firing an
    /// already-cancelled token is a no-op. The entry stays
    /// in the map until the guard drops; a second call
    /// against the same live id keeps returning `Cancelled`.
    ///
    /// `Unsupported` is returned synchronously when the row's
    /// kind does not honor cancellation
    /// ([`ActiveJobKind::supports_cancellation`]). The token
    /// is **not** fired in that case — handlers that don't
    /// race the token would silently keep running, and the
    /// caller would be lied to.
    #[cfg(test)]
    pub fn cancel(&self, transfer_id: &str) -> CancelOutcome {
        let guard = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(transfer_id) {
            None => CancelOutcome::NotFound,
            Some(entry) if !entry.job.kind.supports_cancellation() => CancelOutcome::Unsupported,
            Some(entry) => {
                entry.cancellation.cancel();
                CancelOutcome::Cancelled
            }
        }
    }

    /// Like [`cancel`], but authorizes the caller first (audit-9). Only
    /// the peer that started the transfer may cancel it; otherwise any
    /// client that can reach the daemon could cancel another operator's
    /// `DelegatedPull`.
    ///
    /// Authorization is **host/IP-only**: the cancel RPC arrives over a
    /// different connection than the one that started the transfer, so
    /// the ephemeral source ports differ — only the host is stable.
    /// Loopback callers are always allowed (single-host / Unix-socket
    /// deployments), and a caller with no observable address (Unix
    /// socket → `remote_addr()` is `None`) is treated as local and
    /// allowed. See [`cancel_peer_authorized`].
    pub fn cancel_authorized(
        &self,
        transfer_id: &str,
        caller: Option<SocketAddr>,
    ) -> CancelOutcome {
        let guard = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(transfer_id) {
            None => CancelOutcome::NotFound,
            Some(entry) if !entry.job.kind.supports_cancellation() => CancelOutcome::Unsupported,
            Some(entry) if !cancel_peer_authorized(caller, &entry.job.peer) => {
                CancelOutcome::Unauthorized
            }
            Some(entry) => {
                entry.cancellation.cancel();
                CancelOutcome::Cancelled
            }
        }
    }

    /// Snapshot of every active row for `GetState.active[]`.
    ///
    /// `bytes_completed` is loaded from the per-row atomic
    /// inside the lock so the snapshot reflects every report
    /// that landed before the snapshot acquired the lock.
    /// Reports that arrive concurrently (or after the lock
    /// is released) show up in the next snapshot.
    pub fn snapshot(&self) -> Vec<ActiveJob> {
        self.inner
            .table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| {
                let mut job = e.job.clone();
                let progress = progress_snapshot(&e.progress);
                job.bytes_completed = progress.bytes_completed;
                job.bytes_total = progress.bytes_total;
                job.files_completed = progress.files_completed;
                job.files_total = progress.files_total;
                job
            })
            .collect()
    }

    /// Push an event onto the per-row event ring (bounded by
    /// [`JOB_EVENT_RING_CAP`]) AND broadcast it on `events_tx`.
    /// Both happen under the table lock so c-5b's
    /// [`subscribe_with_ring`] doesn't see torn state:
    ///
    /// - If subscribe acquires the lock FIRST, it snapshots
    ///   the ring at its current state and registers a
    ///   broadcast Receiver. Any subsequent `emit_event`
    ///   adds to the ring (subscriber's snapshot is stale by
    ///   one entry) AND broadcasts (subscriber's Receiver
    ///   sees it on its next poll). Subscriber sees the event
    ///   exactly once via the broadcast.
    /// - If `emit_event` acquires the lock first, it pushes
    ///   to the ring and broadcasts. The broadcast send
    ///   completes while holding the lock so a not-yet-
    ///   subscribed client misses it via broadcast — but a
    ///   subsequent `subscribe_with_ring` snapshots the ring
    ///   (event present) and registers a Receiver (future
    ///   events only). Subscriber sees the event exactly once
    ///   via the replay.
    ///
    /// No-op if the transfer_id isn't in the table (row
    /// already drained or never registered) — the broadcast
    /// still fires either way so live subscribers without a
    /// specific filter still see it.
    pub fn emit_event(
        &self,
        events_tx: &broadcast::Sender<DaemonEvent>,
        transfer_id: &str,
        event: DaemonEvent,
    ) {
        let mut table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = table.get_mut(transfer_id) {
            if entry.events_ring.len() >= JOB_EVENT_RING_CAP {
                entry.events_ring.pop_front();
            }
            entry.events_ring.push_back(event.clone());
        }
        // Broadcast inside the lock — see ordering rationale
        // in the doc comment above. send is sync (in-memory
        // ring push, no I/O); critical section stays bounded.
        let _ = events_tx.send(event);
    }

    /// Register a broadcast Receiver AND snapshot the per-row
    /// event ring for `transfer_id_filter` atomically under
    /// the table lock. Returns:
    ///
    /// - `Receiver<DaemonEvent>` — live broadcast subscription
    ///   for the c-5a filtered forwarder.
    /// - `Vec<DaemonEvent>` — events to replay before live
    ///   forwarding starts. Empty unless `replay && !filter.is_empty()
    ///   && row exists`.
    ///
    /// Together with [`emit_event`]'s under-lock contract,
    /// guarantees no event is delivered to the subscriber
    /// twice (replay + broadcast) or zero times (missed
    /// during the subscribe race window).
    pub fn subscribe_with_ring(
        &self,
        events_tx: &broadcast::Sender<DaemonEvent>,
        transfer_id_filter: &str,
        replay: bool,
    ) -> (broadcast::Receiver<DaemonEvent>, Vec<DaemonEvent>) {
        let table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        let rx = events_tx.subscribe();
        let events = if replay && !transfer_id_filter.is_empty() {
            table
                .get(transfer_id_filter)
                .map(|entry| entry.events_ring.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (rx, events)
    }

    /// For each active row, sample the byte counter + throughput
    /// and invoke `emit` while holding the table lock. The lock
    /// is held across every `emit` call so the c-4 progress
    /// ticker can broadcast events WITHOUT racing the c-3
    /// terminal-event Drop path.
    ///
    /// Ordering invariant: [`ActiveJobGuard::Drop`] also takes
    /// this lock to remove the row. Holding the lock during
    /// emit guarantees that either:
    ///
    /// 1. The ticker took the lock first → all progress events
    ///    for currently-live rows fire BEFORE any Drop can
    ///    remove a row. The spawn closure's terminal event,
    ///    which is broadcast AFTER Drop (c-3 round 2), therefore
    ///    comes AFTER the corresponding progress events for the
    ///    same transfer_id.
    /// 2. Drop took the lock first → row already removed by the
    ///    time the ticker iterates → no progress event fires
    ///    for that transfer_id. The spawn closure's terminal
    ///    event has been (or will shortly be) broadcast.
    ///
    /// Either way, a `TransferProgress` for a given transfer_id
    /// cannot follow its `TransferComplete` / `TransferError`.
    ///
    /// `emit` must be cheap and non-blocking — it's called
    /// under a `std::sync::Mutex`. The `broadcast::Sender::send`
    /// the c-4 ticker uses is synchronous (pushes to a ring
    /// buffer, never awaits), so this is safe.
    ///
    /// `throughput_bps` is the instantaneous rate over the
    /// elapsed window — `(delta_bytes * 1000) / delta_ms`. A
    /// smoothed EWMA is a future C sub-slice once an operator
    /// signal justifies the extra state.
    #[cfg(test)]
    pub fn for_each_progress_sample<F: FnMut(ProgressSample)>(&self, mut emit: F) {
        let now_ms = unix_ms_now();
        let table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        for entry in table.values() {
            let progress = progress_snapshot(&entry.progress);
            let cur_bytes = progress.bytes_completed;
            // swap returns the OLD value; cur_bytes/now_ms is the
            // new baseline for the next tick.
            let last_bytes = entry.last_progress_bytes.swap(cur_bytes, Ordering::Relaxed);
            let last_ms = entry.last_progress_unix_ms.swap(now_ms, Ordering::Relaxed);
            let delta_bytes = cur_bytes.saturating_sub(last_bytes);
            let delta_ms = now_ms.saturating_sub(last_ms);
            // delta_ms == 0 can happen on the same-millisecond
            // first tick (register and tick in the same ms). Skip
            // the divide; report 0 throughput; next tick will have
            // a real window.
            let throughput_bps = if delta_ms == 0 {
                0
            } else {
                ((delta_bytes as u128) * 1000 / (delta_ms as u128)) as u64
            };
            emit(ProgressSample {
                transfer_id: entry.job.transfer_id.clone(),
                bytes_completed: cur_bytes,
                bytes_total: progress.bytes_total,
                files_completed: progress.files_completed,
                files_total: progress.files_total,
                throughput_bps,
            });
        }
    }

    /// c-5b: sibling of [`for_each_progress_sample`] that also
    /// pushes the built event onto the row's event ring AND
    /// broadcasts it via `events_tx`. All three (sample
    /// computation, ring push, broadcast) happen under the
    /// same table lock — so the ordering against
    /// [`subscribe_with_ring`] / [`emit_event`] / Drop holds.
    ///
    /// Returns the number of events emitted (one per active
    /// row). Used by the c-4 progress ticker.
    pub fn tick_progress_emit<F>(
        &self,
        events_tx: &broadcast::Sender<DaemonEvent>,
        mut build_event: F,
    ) -> usize
    where
        F: FnMut(&ProgressSample) -> DaemonEvent,
    {
        let now_ms = unix_ms_now();
        let mut table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        let mut count: usize = 0;
        for entry in table.values_mut() {
            let progress = progress_snapshot(&entry.progress);
            let cur_bytes = progress.bytes_completed;
            let last_bytes = entry.last_progress_bytes.swap(cur_bytes, Ordering::Relaxed);
            let last_ms = entry.last_progress_unix_ms.swap(now_ms, Ordering::Relaxed);
            let delta_bytes = cur_bytes.saturating_sub(last_bytes);
            let delta_ms = now_ms.saturating_sub(last_ms);
            let throughput_bps = if delta_ms == 0 {
                0
            } else {
                ((delta_bytes as u128) * 1000 / (delta_ms as u128)) as u64
            };
            let sample = ProgressSample {
                transfer_id: entry.job.transfer_id.clone(),
                bytes_completed: cur_bytes,
                bytes_total: progress.bytes_total,
                files_completed: progress.files_completed,
                files_total: progress.files_total,
                throughput_bps,
            };
            let event = build_event(&sample);
            if entry.events_ring.len() >= JOB_EVENT_RING_CAP {
                entry.events_ring.pop_front();
            }
            entry.events_ring.push_back(event.clone());
            let _ = events_tx.send(event);
            count += 1;
        }
        count
    }

    /// Convenience wrapper around [`for_each_progress_sample`]
    /// that collects the samples into a Vec. Used by tests that
    /// only want to inspect the sample shape without exercising
    /// the broadcast emit. Callers that broadcast from the
    /// returned Vec DO NOT preserve the terminal-event ordering
    /// invariant — the lock is released before any send fires.
    /// The c-4 ticker uses `for_each_progress_sample` directly
    /// for that reason.
    #[cfg(test)]
    pub fn snapshot_progress_samples(&self) -> Vec<ProgressSample> {
        let mut out = Vec::new();
        self.for_each_progress_sample(|s| out.push(s));
        out
    }

    /// Snapshot of the recent-runs ring, oldest first.
    pub fn recent(&self) -> Vec<TransferRecord> {
        self.inner
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// rec-2: clear the recent-runs ring and, if persistence is armed,
    /// trigger the writer to rewrite the on-disk store empty. Returns
    /// the number of entries removed.
    ///
    /// **Never touches the planner's `perf_local.jsonl`.** This only
    /// affects the recents ring and its dedicated `recents.jsonl`
    /// backing store — the planner's historical telemetry is a
    /// separate store and is deliberately left intact (see module
    /// [`crate::recents_store`] and [`blit_core::perf_history`]).
    pub fn clear_recent(&self) -> usize {
        let cleared = {
            let mut ring = self.inner.recent.lock().unwrap_or_else(|e| e.into_inner());
            let n = ring.len();
            ring.clear();
            n
        };
        // Persist the cleared state: the writer reads the now-empty ring
        // and atomically rewrites recents.jsonl empty. Non-blocking, and
        // a no-op when persistence isn't armed (test/default tables).
        if let Some(tx) = self.inner.persist_tx.get() {
            let _ = tx.send(());
        }
        cleared
    }

    /// rec-1: hydrate the ring from the on-disk recents store and arm
    /// write-through persistence, using the default
    /// [`crate::recents_store::recents_path`]. Called once at daemon
    /// startup (`main`), before serving, so the first `GetState`
    /// already reflects pre-restart recents.
    ///
    /// Returns the [`RecentsWriter`] the caller must hand to
    /// [`spawn_recents_writer`]; until it runs, ring appends still
    /// queue persistence signals (the channel is unbounded), so none
    /// are lost in the startup window.
    pub fn arm_persistence(&self) -> eyre::Result<RecentsWriter> {
        Ok(self.arm_persistence_at(crate::recents_store::recents_path()?))
    }

    /// [`Self::arm_persistence`] against an explicit path. Lets tests
    /// drive hydration + write-through against a tempdir without
    /// touching the global config dir.
    pub fn arm_persistence_at(&self, path: std::path::PathBuf) -> RecentsWriter {
        // Hydrate the ring from disk. Startup-only, so the ring is
        // empty here; we still drain-then-extend (rather than assume
        // empty) so the method is correct if ever called post-startup.
        let loaded = crate::recents_store::load(&path, self.inner.recent_limit);
        {
            let mut ring = self.inner.recent.lock().unwrap_or_else(|e| e.into_inner());
            ring.clear();
            ring.extend(loaded);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        // `set` fails only if persistence was already armed; the first
        // arm wins and a duplicate call is a no-op writer that will
        // never be pinged.
        let _ = self.inner.persist_tx.set(tx);
        RecentsWriter {
            active_jobs: self.clone(),
            rx,
            path,
        }
    }
}

/// rec-1: the write-through half of recents persistence, produced by
/// [`ActiveJobs::arm_persistence`]. Owns the persistence-signal
/// receiver and a handle back to the ring; [`spawn_recents_writer`]
/// drives its [`RecentsWriter::run`] loop on the runtime for the
/// daemon's lifetime (mirroring the progress ticker).
pub struct RecentsWriter {
    active_jobs: ActiveJobs,
    rx: mpsc::UnboundedReceiver<()>,
    path: std::path::PathBuf,
}

impl RecentsWriter {
    /// Drain persistence signals and rewrite the recents store. Each
    /// signal coalesces with any others already queued (a burst of
    /// completions collapses into one atomic rewrite of the current
    /// ring), then writes the bounded ring to disk. Returns when the
    /// sender is dropped (all `ActiveJobs` clones gone — daemon
    /// shutdown).
    pub async fn run(mut self) {
        while self.rx.recv().await.is_some() {
            // Coalesce: if several completions raced, one rewrite of
            // the (already-updated) ring covers them all.
            while self.rx.try_recv().is_ok() {}
            let records = self.active_jobs.recent();
            if let Err(e) = crate::recents_store::write_atomic(&self.path, &records) {
                log::warn!("failed to persist recents to {:?}: {e}", self.path);
            }
        }
    }
}

/// rec-1: spawn the recents writer on the runtime. The handle is owned
/// for the daemon's lifetime; on process exit tokio aborts it (any
/// final unpersisted recents are immaterial). Mirrors
/// [`crate::service::spawn_progress_ticker`].
pub fn spawn_recents_writer(writer: RecentsWriter) -> tokio::task::JoinHandle<()> {
    tokio::spawn(writer.run())
}

impl Default for ActiveJobs {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard tying an `ActiveJob` row's lifetime to the
/// dispatcher's spawned task. Drop removes the row whether the
/// task completed, errored, or was cancelled — same posture as
/// the metrics active-transfers gauge — and pushes a
/// [`TransferRecord`] onto the registry's recent-runs ring.
///
/// Drop is **synchronous and deterministic**: after the guard
/// is dropped, the row is gone and the ring has been updated.
/// This is the contract `GetState.active[]` /
/// `GetState.recent[]` rely on.
pub struct ActiveJobGuard {
    inner: Arc<Inner>,
    transfer_id: String,
    /// Registration timestamp, captured at the same instant the
    /// row's `start_unix_ms` was stamped. Exposed via
    /// [`ActiveJobGuard::start_unix_ms`] so subscribers building
    /// `TransferStarted` events don't need to hit the table lock
    /// just to read this field.
    start_unix_ms: u64,
    /// Filled by [`record_outcome`] before Drop. If still
    /// `None` at Drop time the spawn task either panicked or
    /// was cancelled before reaching the outcome-capture call,
    /// and the ring entry records `ok=false` +
    /// `"cancelled before outcome recorded"`.
    outcome: Mutex<Option<RecordedOutcome>>,
    /// Per-transfer cancellation token. Cloned from the
    /// registry's `cancellations` map at register time so
    /// handlers can `.await` against it without re-acquiring
    /// the map lock. Fired by `ActiveJobs::cancel(id)`;
    /// handlers that opt in race the token against their
    /// transfer future.
    cancellation: CancellationToken,
    /// Same counters the [`TableEntry`] holds — kept here so Drop can read
    /// terminal values without
    /// re-acquiring the table lock just to inspect it before
    /// removal. Cloned Arc, not a separate counter.
    progress: Arc<JobProgressCounters>,
}

/// Outcome handed to [`ActiveJobGuard::record_outcome`].
/// `error_message` is required when `ok == false`; empty
/// otherwise.
struct RecordedOutcome {
    ok: bool,
    error_message: String,
    /// cancel-has-no-kind: the job was cancelled.
    cancelled: bool,
}

/// See [`ActiveJobGuard::updater`]. Same no-op-after-drain posture as
/// [`ActiveJobGuard::set_endpoint`]: if the row is already gone (the
/// client cancelled around the handshake), the update is silently
/// skipped rather than re-inserting a drained row.
#[derive(Clone)]
pub struct ActiveJobUpdater {
    inner: Arc<Inner>,
    transfer_id: String,
    start_unix_ms: u64,
}

impl ActiveJobUpdater {
    pub fn transfer_id(&self) -> &str {
        &self.transfer_id
    }

    pub fn start_unix_ms(&self) -> u64 {
        self.start_unix_ms
    }

    /// Update the row's kind + endpoint in one lock acquisition —
    /// the unified `Transfer` resolves all three from the same
    /// `SessionOpen` (kind from the initiator's declared role,
    /// module/path from the open's wire fields).
    pub fn set_kind_and_endpoint(&self, kind: ActiveJobKind, module: String, path: String) {
        let mut table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = table.get_mut(&self.transfer_id) {
            entry.job.kind = kind;
            entry.job.module = module;
            entry.job.path = path;
        }
    }

    /// JOB_LOGS jl-2: the run this job belongs to — the ID its log is kept
    /// under — for the job's record.
    pub fn set_run_id(&self, run_id: String) {
        let mut table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = table.get_mut(&self.transfer_id) {
            entry.job.run_id = run_id;
        }
    }
}

impl ActiveJobGuard {
    /// Stable id assigned to this transfer. Exposed so handlers
    /// that want to surface the id in their wire response (M-C
    /// `TransferStarted.transfer_id`, M-Jobs `CancelJob`) can
    /// read it.
    pub fn transfer_id(&self) -> &str {
        &self.transfer_id
    }

    /// Unix-milliseconds timestamp captured at `register()` time.
    /// Exposed so the Subscribe dispatch site can build a
    /// `TransferStarted` event without re-stamping the clock
    /// (and so the start time on the event matches the one
    /// `GetState.active[].start_unix_ms` will surface for the
    /// same row).
    pub fn start_unix_ms(&self) -> u64 {
        self.start_unix_ms
    }

    pub fn progress_snapshot(&self) -> JobProgressSnapshot {
        progress_snapshot(&self.progress)
    }

    /// The row's kind as it stands — a served session's is known once its
    /// open resolves. `None` once the row has drained.
    pub fn kind(&self) -> Option<ActiveJobKind> {
        let table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
        table.get(&self.transfer_id).map(|entry| entry.job.kind)
    }

    /// Wall-clock duration since registration, in milliseconds.
    /// Used to populate `TransferComplete.duration_ms`. Saturates
    /// at zero on a backwards clock jump, same posture as the
    /// `TransferRecord.duration_ms` build at Drop.
    pub fn elapsed_ms(&self) -> u64 {
        unix_ms_now().saturating_sub(self.start_unix_ms)
    }

    /// Lightweight `'static` handle for updating this row from inside
    /// a running handler (review otp-10b-2 F4): the unified `Transfer`
    /// learns its kind AND endpoint mid-handshake — from the
    /// `SessionOpen`, inside the session future — after the guard has
    /// moved into the dispatcher's spawned task, so the open hook
    /// captures this instead of borrowing the guard.
    pub fn updater(&self) -> ActiveJobUpdater {
        ActiveJobUpdater {
            inner: Arc::clone(&self.inner),
            transfer_id: self.transfer_id.clone(),
            start_unix_ms: self.start_unix_ms,
        }
    }

    /// Reference to the per-row cancellation token. Handlers
    /// that opt into daemon-side cancellation race against
    /// `cancellation_token().cancelled()` inside a `tokio::select!`;
    /// `ActiveJobs::cancel_authorized(id, caller)` fires this token
    /// from the `CancelJob` RPC.
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Clonable handle to this transfer's byte counter. Handers
    /// pass it into the data-plane write loop; each chunk write
    /// calls [`ByteProgressSink::report`] with the bytes just
    /// written. Reports show up in `GetState.active[].bytes_completed`
    /// on the next snapshot, and in `GetState.recent[].bytes`
    /// once the guard drops.
    ///
    /// The sink wraps an `Arc` of the same atomic the table row
    /// holds; cloning is cheap and keeping a clone alive past
    /// Drop is harmless — reports after Drop just bump an
    /// orphaned atomic, no row to resurrect.
    pub fn bytes_counter(&self) -> ByteProgressSink {
        ByteProgressSink::from_counter(Arc::clone(&self.progress.bytes_completed))
    }

    /// Cloneable handle for manifest totals, completed files, terminal
    /// convergence, and carrier outcome.
    pub fn progress(&self) -> ActiveJobProgress {
        ActiveJobProgress {
            counters: Arc::clone(&self.progress),
        }
    }

    /// Capture the transfer's outcome before Drop. Spawn
    /// closures in `service/core.rs` call this with the
    /// handler's `Result` translated to `(ok, error_message)`
    /// just before the guard goes out of scope.
    ///
    /// Last writer wins — if a closure happens to call it
    /// twice (e.g. one branch records success then a follow-up
    /// branch overrides) the most recent value is used. In
    /// practice each spawn closure calls it once.
    ///
    /// If never called, Drop records the entry with
    /// `ok=false` and a "cancelled before outcome recorded"
    /// error_message so the ring carries a placeholder rather
    /// than silently dropping the run.
    /// (The dispatchers record their end by kind: [`Self::record_end`].)
    #[cfg(test)]
    pub fn record_outcome(&self, ok: bool, error_message: Option<String>) {
        let mut cell = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        *cell = Some(RecordedOutcome {
            ok,
            error_message: error_message.unwrap_or_default(),
            cancelled: false,
        });
    }

    /// cancel-has-no-kind: capture how the job ended, as its dispatcher saw
    /// it, before Drop — a cancel recorded as one, by its kind.
    pub fn record_end(&self, end: &crate::job_logs::JobEnd) {
        let mut cell = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        *cell = Some(RecordedOutcome {
            ok: end.ok(),
            error_message: end.message().unwrap_or_default(),
            cancelled: *end == crate::job_logs::JobEnd::Cancelled,
        });
    }

    /// Whether the job's recorded end is a cancel.
    pub fn recorded_cancelled(&self) -> bool {
        self.outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|outcome| outcome.cancelled)
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        // Synchronous remove-and-record. PoisonError still
        // hands us the inner guards via `into_inner`, so the
        // active row and the ring are updated even if a panic
        // poisoned a mutex on the way in. This matches the
        // rest of the codebase's stance on poisoning — surface
        // the failure, but don't leak state.
        //
        // Lock order: table → recent. Held sequentially (no
        // nested acquisitions). `cancel(id)` takes only the
        // table lock, so it can't deadlock against this Drop
        // path.
        let id = std::mem::take(&mut self.transfer_id);
        let outcome = {
            let mut cell = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
            cell.take()
        };
        let entry = {
            let mut table = self.inner.table.lock().unwrap_or_else(|e| e.into_inner());
            table.remove(&id)
        };
        if let Some(entry) = entry {
            if self.inner.recent_limit > 0 {
                // Final byte count: load before the entry's
                // Arc<AtomicU64> goes out of scope. The
                // ActiveJobGuard's clone is still alive (we're
                // inside its Drop), but reading off the entry
                // is equivalent and keeps the lookup paired
                // with the row being drained.
                let progress = progress_snapshot(&entry.progress);
                let record = build_record(entry.job, outcome, progress);
                push_recent(&self.inner.recent, record, self.inner.recent_limit);
                // rec-1: nudge the persistence writer (if armed). Drop
                // is synchronous and on the runtime, so we must not do
                // file I/O here — an unbounded-channel send is
                // non-blocking and never awaits. `send` only errs if
                // the writer task is gone (daemon shutting down), which
                // we ignore: a recents write lost at shutdown is
                // immaterial.
                if let Some(tx) = self.inner.persist_tx.get() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

fn build_record(
    row: ActiveJob,
    outcome: Option<RecordedOutcome>,
    progress: JobProgressSnapshot,
) -> TransferRecord {
    let drop_unix_ms = unix_ms_now();
    let duration_ms = drop_unix_ms.saturating_sub(row.start_unix_ms);
    let (ok, error_message, cancelled) = match outcome {
        Some(o) => (o.ok, o.error_message, o.cancelled),
        None => (
            false,
            "cancelled before outcome recorded".to_string(),
            false,
        ),
    };
    TransferRecord {
        transfer_id: row.transfer_id,
        kind: row.kind,
        peer: row.peer,
        module: row.module,
        path: row.path,
        start_unix_ms: row.start_unix_ms,
        duration_ms,
        bytes: progress.bytes_completed,
        files: progress.files_completed,
        tcp_fallback_used: progress.tcp_fallback_used,
        ok,
        error_message,
        files_failed: progress.files_failed,
        run_id: row.run_id,
        entries_deleted: progress.entries_deleted,
        cancelled,
        directories_made: progress.directories_made,
        links_made: progress.links_made,
        failed_by_kind: progress.failed_by_kind,
        not_carried: progress.not_carried,
    }
}

fn push_recent(recent: &Mutex<VecDeque<TransferRecord>>, record: TransferRecord, limit: usize) {
    let mut buf = recent.lock().unwrap_or_else(|e| e.into_inner());
    buf.push_back(record);
    while buf.len() > limit {
        buf.pop_front();
    }
}

fn mint_transfer_id(counter: &AtomicU64) -> String {
    let n = counter.fetch_add(1, Ordering::Relaxed);
    let ms = unix_ms_now();
    // `t<unix-ms>-<n>` keeps ids short (~22 chars), sortable
    // by submission time, and unique within a daemon
    // instance. Daemon restart resets the counter; durability
    // across restart is deferred per §10 open questions.
    format!("t{ms}-{n}")
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// audit-9: decide whether `caller` may cancel a transfer owned by
/// `owner` (the `peer` string the row stored at registration, in
/// `SocketAddr` form, or `"unknown"`).
///
/// Rules, in order:
/// - No observable caller address → allow. tonic over a Unix socket
///   reports `remote_addr() == None`; every UDS caller is local/trusted.
/// - Loopback caller → allow (single-host deployments; the operator and
///   the daemon share `127.0.0.1` / `::1`).
/// - Otherwise the caller's **IP** must equal the owner's IP. The port
///   is deliberately ignored — the cancel RPC and the transfer arrive on
///   different connections with different ephemeral source ports.
/// - An owner string that doesn't parse as a `SocketAddr` (e.g. it was
///   `"unknown"` because the transfer was started over UDS) → deny any
///   non-loopback caller (a remote client can't claim a local transfer).
///
/// mapped-ipv4-not-loopback: each address is judged as the address it is —
/// an IPv4 caller of a daemon listening on `::` arrives as
/// `::ffff:127.0.0.1`, and was no loopback.
fn cancel_peer_authorized(caller: Option<SocketAddr>, owner: &str) -> bool {
    use blit_core::remote::endpoint::peer_address;
    let Some(caller) = caller.map(peer_address) else {
        return true;
    };
    if caller.ip().is_loopback() {
        return true;
    }
    match owner.parse::<SocketAddr>() {
        Ok(owner_addr) => caller.ip() == peer_address(owner_addr).ip(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Barrier;

    #[tokio::test]
    async fn register_inserts_then_drop_removes() {
        let table = ActiveJobs::new();
        {
            let _guard = table.register(
                ActiveJobKind::Pull,
                "127.0.0.1:9000".to_string(),
                "mod-a".to_string(),
                "sub/dir".to_string(),
            );
            let snap = table.snapshot();
            assert_eq!(snap.len(), 1);
            assert_eq!(snap[0].kind, ActiveJobKind::Pull);
            assert_eq!(snap[0].peer, "127.0.0.1:9000");
            assert_eq!(snap[0].module, "mod-a");
            assert_eq!(snap[0].path, "sub/dir");
            assert!(snap[0].transfer_id.starts_with('t'));
            assert!(snap[0].start_unix_ms > 0);
        }
        // Drop is synchronous now; no need to yield.
        assert!(table.snapshot().is_empty());
    }

    #[tokio::test]
    async fn transfer_ids_unique_under_concurrent_registers() {
        // Deterministic concurrent-registration test: barrier
        // gates registration so the parent only inspects the
        // table once all N rows are live; a second barrier
        // gates drop so the parent observes the empty table
        // after every guard releases. No sleep-based timing.
        let n = 64;
        let table = ActiveJobs::new();
        let registered = Arc::new(Barrier::new(n + 1));
        let release = Arc::new(Barrier::new(n + 1));
        let mut handles = Vec::with_capacity(n);
        for _ in 0..n {
            let t = table.clone();
            let registered = Arc::clone(&registered);
            let release = Arc::clone(&release);
            handles.push(tokio::spawn(async move {
                let guard = t.register(
                    ActiveJobKind::DelegatedPull,
                    "peer".to_string(),
                    "mod".to_string(),
                    "/".to_string(),
                );
                let id = guard.transfer_id().to_string();
                // Signal "I'm registered" and block until the
                // parent says we may drop.
                registered.wait().await;
                release.wait().await;
                drop(guard);
                id
            }));
        }

        // Parent rendezvous with all spawned tasks at the
        // registration barrier. Every row is live when this
        // returns.
        registered.wait().await;
        let mid_snap = table.snapshot();
        assert_eq!(mid_snap.len(), n, "all rows should be live");

        // Release the spawned tasks; they each drop their
        // guard immediately after the second barrier.
        release.wait().await;

        // Await every spawn so its Drop has definitely run by
        // the time we re-snapshot.
        let mut ids = Vec::with_capacity(n);
        for h in handles {
            ids.push(h.await.unwrap());
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "transfer ids must be unique");
        assert!(table.snapshot().is_empty());
    }

    #[tokio::test]
    async fn drop_removes_row_after_holder_releases_contended_lock() {
        // Deterministic test of Drop under contention. Uses
        // two `std::sync::mpsc` rendezvous channels so the
        // sequencing is explicit:
        //
        //   1. Holder thread acquires the registry mutex,
        //      sends `LOCKED` on `tx_locked`.
        //   2. Parent task receives `LOCKED` — the holder now
        //      definitively owns the lock.
        //   3. Parent spawns the dropper. The dropper's
        //      `drop(guard)` calls `lock()` on the same mutex
        //      and must wait — there is no other code path
        //      out of `ActiveJobGuard::Drop`.
        //   4. Parent sends `RELEASE` on `tx_release`; the
        //      holder thread completes its scope (releasing
        //      the mutex) and the dropper unblocks.
        //   5. Parent awaits both threads, then asserts the
        //      table is empty.
        //
        // The previous round's version asserted "dropper has
        // not finished while holder holds the lock" via an
        // `AtomicBool` + spin — racy when the holder hadn't
        // yet acquired the mutex by the time the dropper ran.
        // The reviewer flagged the race; this version drops
        // that assertion entirely because the `std::sync::Mutex`
        // semantics (Drop's `lock()` call cannot complete
        // until the holder releases) are structural, not
        // testable timing. The deterministic property under
        // test is the same one `GetState.active[]` will rely
        // on: after the guard is dropped, the row is gone.
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );

        let (tx_locked, rx_locked) = std::sync::mpsc::sync_channel::<()>(0);
        let (tx_release, rx_release) = std::sync::mpsc::sync_channel::<()>(0);

        let table_for_holder = table.clone();
        let holder = tokio::task::spawn_blocking(move || {
            let _held = table_for_holder
                .inner
                .table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tx_locked.send(()).expect("locked-send");
            rx_release.recv().expect("release-recv");
            // _held drops here — mutex releases when this
            // function returns.
        });

        // Wait until the holder definitely owns the mutex
        // before spawning the dropper.
        rx_locked.recv().expect("locked-recv");

        let dropper = tokio::task::spawn_blocking(move || {
            drop(guard);
        });

        // Holder is parked on `rx_release.recv()`; the
        // dropper is parked on `mutex.lock()`. Send the
        // release signal so the holder returns, dropping its
        // `_held` guard and unblocking the dropper.
        tx_release.send(()).expect("release-send");
        holder.await.expect("holder join");
        dropper.await.expect("dropper join");

        // The dropper's `Drop` has now run to completion under
        // genuine contention — and the row must be gone.
        assert!(table.snapshot().is_empty());
    }

    #[tokio::test]
    async fn updater_sets_kind_and_endpoint_in_place() {
        // A served session registers with empty module/path (and a
        // provisional kind); the session's open hook fills all three
        // in via `ActiveJobUpdater::set_kind_and_endpoint` once the
        // SessionOpen resolves (otp-10b-2 F4). Re-pointed here from
        // the deleted streaming-RPC `set_endpoint` at otp-10c-2.
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Push,
            "10.0.0.5:443".to_string(),
            String::new(),
            String::new(),
        );

        // Initial snapshot: empty module/path.
        let initial = table.snapshot();
        assert_eq!(initial.len(), 1);
        assert!(initial[0].module.is_empty());
        assert!(initial[0].path.is_empty());

        guard.updater().set_kind_and_endpoint(
            ActiveJobKind::PullSync,
            "mod-streaming".to_string(),
            "sub/dir".to_string(),
        );

        // After the update: same row, populated fields, new kind.
        let updated = table.snapshot();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].transfer_id, initial[0].transfer_id);
        assert_eq!(updated[0].kind, ActiveJobKind::PullSync);
        assert_eq!(updated[0].module, "mod-streaming");
        assert_eq!(updated[0].path, "sub/dir");
        // start_unix_ms is unchanged — the update doesn't re-stamp
        // the registration time.
        assert_eq!(updated[0].start_unix_ms, initial[0].start_unix_ms);
    }

    #[tokio::test]
    async fn updater_is_noop_after_row_drains() {
        // Catches the race where the session's open hook fires just
        // as the client cancels: by the time the update lands, the
        // row is already gone. It must NOT re-insert a stale row.
        // (Re-pointed from the deleted `set_endpoint` at otp-10c-2.)
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::PullSync,
            "p".to_string(),
            String::new(),
            String::new(),
        );
        let updater = guard.updater();
        let id_before_drop = guard.transfer_id().to_string();

        // Manually remove the row to simulate "drained while the
        // open hook was still preparing the update." This is the
        // same path Drop takes.
        table.inner.table.lock().unwrap().remove(&id_before_drop);
        assert!(table.snapshot().is_empty());

        updater.set_kind_and_endpoint(ActiveJobKind::PullSync, "mod".to_string(), "p".to_string());
        assert!(
            table.snapshot().is_empty(),
            "the updater must not re-insert a drained row"
        );

        // Letting the guard's Drop run is also a no-op on the
        // already-empty table.
        drop(guard);
        assert!(table.snapshot().is_empty());
    }

    #[tokio::test]
    async fn drop_with_recorded_outcome_pushes_to_recent() {
        let table = ActiveJobs::new();
        {
            let guard = table.register(
                ActiveJobKind::Pull,
                "peer".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        let recent = table.recent();
        assert_eq!(recent.len(), 1);
        let r = &recent[0];
        assert_eq!(r.kind, ActiveJobKind::Pull);
        assert_eq!(r.peer, "peer");
        assert_eq!(r.module, "mod");
        assert_eq!(r.path, "p");
        assert!(r.ok);
        assert!(r.error_message.is_empty());
        // duration_ms is `unix_ms - start_unix_ms`; can be 0
        // if the test ran in the same millisecond, but the
        // field must be present.
        let _ = r.duration_ms;
    }

    #[tokio::test]
    async fn drop_with_error_outcome_carries_message() {
        let table = ActiveJobs::new();
        {
            let guard = table.register(
                ActiveJobKind::Push,
                "p".to_string(),
                String::new(),
                String::new(),
            );
            guard.record_outcome(false, Some("module not found".to_string()));
        }
        let recent = table.recent();
        assert_eq!(recent.len(), 1);
        assert!(!recent[0].ok);
        assert_eq!(recent[0].error_message, "module not found");
    }

    #[tokio::test]
    async fn drop_without_recorded_outcome_marks_cancelled() {
        // If the spawn task panics or is cancelled before
        // reaching `record_outcome`, the ring should still
        // carry a placeholder rather than silently dropping
        // the run.
        let table = ActiveJobs::new();
        {
            let _guard = table.register(
                ActiveJobKind::DelegatedPull,
                "p".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            // No record_outcome call.
        }
        let recent = table.recent();
        assert_eq!(recent.len(), 1);
        assert!(!recent[0].ok);
        assert_eq!(recent[0].error_message, "cancelled before outcome recorded");
    }

    #[tokio::test]
    async fn recent_ring_bounded_evicts_oldest() {
        let table = ActiveJobs::with_recent_limit(3);
        // Push 5 entries; only the last 3 should survive.
        for i in 0..5 {
            let guard = table.register(
                ActiveJobKind::Pull,
                format!("peer{i}"),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        let recent = table.recent();
        assert_eq!(recent.len(), 3);
        // Oldest-first ordering: the 3 survivors are peer2, peer3, peer4.
        assert_eq!(recent[0].peer, "peer2");
        assert_eq!(recent[1].peer, "peer3");
        assert_eq!(recent[2].peer, "peer4");
    }

    #[tokio::test]
    async fn recent_ring_zero_limit_disables_history() {
        let table = ActiveJobs::with_recent_limit(0);
        {
            let guard = table.register(
                ActiveJobKind::Pull,
                "p".to_string(),
                "m".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        // Active row drained, but no ring entry pushed.
        assert!(table.snapshot().is_empty());
        assert!(table.recent().is_empty());
    }

    /// rec-1: a persisted record for hydration tests. Fields are all
    /// public; `transfer_id` is a fixed marker since hydration replays
    /// whatever was on disk verbatim (no id minting).
    fn persisted_record(id: &str) -> TransferRecord {
        TransferRecord {
            transfer_id: id.to_string(),
            kind: ActiveJobKind::Pull,
            peer: "peer".to_string(),
            module: "mod".to_string(),
            path: "path".to_string(),
            start_unix_ms: 1,
            duration_ms: 2,
            bytes: 3,
            files: 4,
            tcp_fallback_used: true,
            ok: true,
            error_message: String::new(),
            files_failed: 0,
            run_id: String::new(),
            entries_deleted: 0,
            cancelled: false,
            directories_made: 0,
            links_made: 0,
            failed_by_kind: None,
            not_carried: Default::default(),
        }
    }

    /// Poll the recents file until it holds at least `want` records or
    /// the bounded attempt budget runs out — the writer task flushes
    /// asynchronously after a completion signal.
    async fn poll_recents(path: &std::path::Path, want: usize) -> Vec<TransferRecord> {
        for _ in 0..100 {
            let loaded = crate::recents_store::load(path, DEFAULT_RECENT_LIMIT);
            if loaded.len() >= want {
                return loaded;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        crate::recents_store::load(path, DEFAULT_RECENT_LIMIT)
    }

    /// rec-1: arming persistence hydrates the in-memory ring from the
    /// on-disk store, oldest-first, so a restarted daemon's first
    /// `GetState.recent[]` reflects pre-restart runs.
    #[tokio::test]
    async fn arm_persistence_hydrates_ring_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        crate::recents_store::write_atomic(&path, &[persisted_record("a"), persisted_record("b")])
            .unwrap();

        let table = ActiveJobs::with_recent_limit(DEFAULT_RECENT_LIMIT);
        assert!(table.recent().is_empty(), "ring starts empty pre-arm");
        let _writer = table.arm_persistence_at(path.clone());

        let ids: Vec<_> = table.recent().into_iter().map(|r| r.transfer_id).collect();
        assert_eq!(ids, ["a", "b"], "hydrated from disk, oldest-first");
    }

    /// rec-1: a completed transfer is written through to the recents
    /// store by the writer task, so it survives a restart.
    #[tokio::test]
    async fn completed_transfer_writes_through_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");

        let table = ActiveJobs::with_recent_limit(DEFAULT_RECENT_LIMIT);
        let writer = table.arm_persistence_at(path.clone());
        let handle = tokio::spawn(writer.run());

        {
            let guard = table.register(
                ActiveJobKind::Pull,
                "wt-peer".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        } // drop → push_recent + persistence signal

        let loaded = poll_recents(&path, 1).await;
        assert_eq!(loaded.len(), 1, "completion flushed to disk");
        assert_eq!(loaded[0].peer, "wt-peer");
        assert!(loaded[0].ok);
        handle.abort();
    }

    /// rec-1: persistence is opt-in — a table that was never armed
    /// touches no disk on completion (the writer signal is a no-op when
    /// the `OnceLock` is empty). Guards against a regression that would
    /// make every `ActiveJobs` (including test/default ones) write.
    #[tokio::test]
    async fn unarmed_table_does_not_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recents.jsonl");
        let table = ActiveJobs::with_recent_limit(DEFAULT_RECENT_LIMIT);
        {
            let guard = table.register(
                ActiveJobKind::Pull,
                "p".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        // Nothing armed → no writer → the store file is never created.
        assert!(!path.exists(), "unarmed ActiveJobs must not write recents");
        assert_eq!(
            table.recent().len(),
            1,
            "but the in-memory ring still works"
        );
    }

    /// Poll the recents store until it loads empty (or the budget runs
    /// out) — `clear_recent` empties the ring synchronously but the
    /// on-disk rewrite is flushed asynchronously by the writer task.
    async fn poll_recents_empty(path: &std::path::Path) -> bool {
        for _ in 0..100 {
            if crate::recents_store::load(path, DEFAULT_RECENT_LIMIT).is_empty() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        crate::recents_store::load(path, DEFAULT_RECENT_LIMIT).is_empty()
    }

    /// rec-2: `clear_recent` empties the in-memory ring and the on-disk
    /// recents store, returning the count removed — and **never touches
    /// the planner's `perf_local.jsonl`**. The sibling perf-telemetry
    /// file (the planner's history feed) must be byte-for-byte intact
    /// after a clear; this is the core safety property of the feature.
    #[tokio::test]
    async fn clear_recent_empties_store_but_not_perf_local() {
        let dir = tempfile::tempdir().unwrap();
        let recents_path = dir.path().join("recents.jsonl");
        // Stand in for the planner's telemetry living in the same dir.
        let perf_local = dir.path().join("perf_local.jsonl");
        let perf_contents = "{\"telemetry\":\"planner training data\"}\n";
        std::fs::write(&perf_local, perf_contents).unwrap();

        let table = ActiveJobs::with_recent_limit(DEFAULT_RECENT_LIMIT);
        let writer = table.arm_persistence_at(recents_path.clone());
        let handle = tokio::spawn(writer.run());

        // One completed transfer → ring + store hold one entry.
        {
            let guard = table.register(
                ActiveJobKind::Pull,
                "p".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        assert_eq!(poll_recents(&recents_path, 1).await.len(), 1);

        let cleared = table.clear_recent();
        assert_eq!(cleared, 1, "one entry removed");
        assert!(table.recent().is_empty(), "in-memory ring emptied at once");
        assert!(
            poll_recents_empty(&recents_path).await,
            "recents.jsonl rewritten empty by the writer"
        );

        // The critical assertion: planner telemetry is byte-for-byte
        // untouched by the clear.
        assert_eq!(
            std::fs::read_to_string(&perf_local).unwrap(),
            perf_contents,
            "clear_recent must never touch perf_local.jsonl"
        );
        handle.abort();
    }

    /// rec-2: `clear_recent` on an unarmed table still empties the ring
    /// (and is a no-op for persistence). Returns the count removed.
    #[tokio::test]
    async fn clear_recent_unarmed_empties_ring() {
        let table = ActiveJobs::with_recent_limit(DEFAULT_RECENT_LIMIT);
        for _ in 0..3 {
            let guard = table.register(
                ActiveJobKind::Pull,
                "p".to_string(),
                "mod".to_string(),
                "p".to_string(),
            );
            guard.record_outcome(true, None);
        }
        assert_eq!(table.recent().len(), 3);
        assert_eq!(table.clear_recent(), 3);
        assert!(table.recent().is_empty());
    }

    /// audit-3a: a poisoned table mutex must NOT cascade-panic
    /// subsequent registry operations. Pre-fix the non-Drop paths used
    /// `.expect("active_jobs table poisoned")`, so one panic while
    /// holding the lock would crash every later `snapshot()` /
    /// `register()` / GetState read. They now recover via
    /// `unwrap_or_else(|e| e.into_inner())` like the Drop path always
    /// has — serve degraded rather than not at all.
    #[tokio::test]
    async fn poisoned_table_mutex_recovers_instead_of_panicking() {
        let table = ActiveJobs::new();
        // A live row so the recovered snapshot has something to read.
        let _guard = table.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "mod".to_string(),
            "p".to_string(),
        );
        // Poison the table mutex: panic while holding the lock. The
        // child test module can reach the private `inner`. Suppress the
        // panic hook so the intentional panic doesn't spam test output.
        let inner = table.inner.clone();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = inner.table.lock().unwrap();
            panic!("intentional poison");
        }));
        std::panic::set_hook(prev_hook);
        assert!(poisoned.is_err());
        assert!(inner.table.is_poisoned(), "table mutex must be poisoned");

        // Pre-fix this panicked; now it recovers the row behind the
        // poison.
        let snap = table.snapshot();
        assert_eq!(snap.len(), 1, "snapshot recovers the poisoned lock");
    }

    #[tokio::test]
    async fn cancel_fires_token_for_cancellable_kind() {
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "mod".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();
        assert!(!token.is_cancelled(), "fresh token must not be cancelled");

        assert_eq!(table.cancel(&id), CancelOutcome::Cancelled);
        assert!(token.is_cancelled(), "token must be observably cancelled");

        // Idempotent: a second cancel call still reports
        // Cancelled while the row is alive, even though the
        // token is already in the cancelled state.
        assert_eq!(table.cancel(&id), CancelOutcome::Cancelled);
    }

    /// audit-9: a peer on a different host must not be able to cancel a
    /// transfer it didn't start.
    #[tokio::test]
    async fn cancel_authorized_denies_a_different_host() {
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "10.0.0.1:5000".to_string(),
            "mod".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();

        let attacker: std::net::SocketAddr = "10.0.0.2:6000".parse().unwrap();
        assert_eq!(
            table.cancel_authorized(&id, Some(attacker)),
            CancelOutcome::Unauthorized,
            "a different-host caller must be denied"
        );
        assert!(
            !token.is_cancelled(),
            "an unauthorized cancel must NOT fire the token"
        );
    }

    /// audit-9: the originating host can cancel even though the cancel
    /// RPC arrives on a different connection (different source port).
    #[tokio::test]
    async fn cancel_authorized_allows_same_host_different_port() {
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "10.0.0.1:5000".to_string(),
            "mod".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();

        // Same IP, different ephemeral port — must be authorized.
        let owner_new_conn: std::net::SocketAddr = "10.0.0.1:7777".parse().unwrap();
        assert_eq!(
            table.cancel_authorized(&id, Some(owner_new_conn)),
            CancelOutcome::Cancelled,
            "same-host caller must be authorized regardless of source port"
        );
        assert!(
            token.is_cancelled(),
            "authorized cancel must fire the token"
        );
    }

    /// mapped-ipv4-not-loopback: a daemon listening on `::` sees an IPv4
    /// caller as `::ffff:a.b.c.d`, and judges it as the IPv4 address it is:
    /// `127.0.0.1` so written is loopback, and may cancel; an IPv4 owner
    /// is met by its caller in either form; a mapped stranger is still no
    /// owner.
    #[test]
    fn a_mapped_ipv4_caller_is_judged_as_the_ipv4_address_it_is() {
        use super::cancel_peer_authorized;
        let mapped = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        assert!(cancel_peer_authorized(
            Some(mapped("[::ffff:127.0.0.1]:40000")),
            "[::1]:5000"
        ));
        assert!(cancel_peer_authorized(
            Some(mapped("[::ffff:127.0.0.2]:40000")),
            "10.0.0.1:5000"
        ));
        assert!(cancel_peer_authorized(
            Some(mapped("[::ffff:10.0.0.1]:40000")),
            "10.0.0.1:5000"
        ));
        assert!(cancel_peer_authorized(
            Some(mapped("10.0.0.1:40000")),
            "[::ffff:10.0.0.1]:5000"
        ));
        assert!(!cancel_peer_authorized(
            Some(mapped("[::ffff:10.0.0.2]:40000")),
            "10.0.0.1:5000"
        ));
        assert!(!cancel_peer_authorized(
            Some(mapped("[::ffff:10.0.0.2]:40000")),
            "unknown"
        ));
    }

    /// audit-9: loopback callers and address-less (Unix-socket) callers
    /// are always authorized; an `"unknown"` owner denies a remote
    /// caller; the supports-cancellation / not-found checks still take
    /// precedence over authorization.
    #[tokio::test]
    async fn cancel_authorized_bypass_and_precedence() {
        use super::cancel_peer_authorized;

        let v4: std::net::SocketAddr = "10.0.0.1:5000".parse().unwrap();
        let lo: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let lo6: std::net::SocketAddr = "[::1]:9".parse().unwrap();

        // Loopback always allowed, even against a remote owner.
        assert!(cancel_peer_authorized(Some(lo), "10.0.0.1:5000"));
        assert!(cancel_peer_authorized(Some(lo6), "10.0.0.1:5000"));
        // No observable address (Unix socket) → allowed.
        assert!(cancel_peer_authorized(None, "10.0.0.1:5000"));
        // Remote caller against an unparseable/"unknown" owner → denied.
        assert!(!cancel_peer_authorized(Some(v4), "unknown"));
        // Remote caller, matching host → allowed.
        assert!(cancel_peer_authorized(Some(v4), "10.0.0.1:65000"));

        // Precedence: NotFound and Unsupported are decided before authz.
        let table = ActiveJobs::new();
        let attacker: std::net::SocketAddr = "10.0.0.2:6000".parse().unwrap();
        assert_eq!(
            table.cancel_authorized("no-such-id", Some(attacker)),
            CancelOutcome::NotFound
        );
        let pull = table.register(
            ActiveJobKind::Pull,
            "10.0.0.1:5000".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let pull_id = pull.transfer_id().to_string();
        assert_eq!(
            table.cancel_authorized(&pull_id, Some(attacker)),
            CancelOutcome::Unsupported,
            "non-cancellable kinds report Unsupported before the authz check"
        );

        // The kinds D-2026-07-04-3 flipped on go through authz like
        // DelegatedPull always has: a different-host caller is denied,
        // not told "unsupported".
        let push = table.register(
            ActiveJobKind::Push,
            "10.0.0.1:5000".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let push_id = push.transfer_id().to_string();
        assert_eq!(
            table.cancel_authorized(&push_id, Some(attacker)),
            CancelOutcome::Unauthorized,
            "cancellable kinds hit the authz check, not the policy gate"
        );
    }

    #[tokio::test]
    async fn cancel_fires_token_for_push_and_pull_sync() {
        // D-2026-07-04-3 flipped CancelJob dispatch on for the
        // streaming kinds: `cancel` must fire the row token (which
        // the w4-3 dispatcher race honors) and report `Cancelled`.
        let table = ActiveJobs::new();
        for kind in [ActiveJobKind::Push, ActiveJobKind::PullSync] {
            let guard = table.register(kind, "p".to_string(), "m".to_string(), "/".to_string());
            let id = guard.transfer_id().to_string();
            let token = guard.cancellation_token().clone();
            assert_eq!(
                table.cancel(&id),
                CancelOutcome::Cancelled,
                "{} must be cancellable since D-2026-07-04-3",
                kind.as_str()
            );
            assert!(
                token.is_cancelled(),
                "{}: cancel must fire the row token",
                kind.as_str()
            );
            drop(guard);
        }
    }

    #[tokio::test]
    async fn cancel_returns_unsupported_for_history_only_pull() {
        // `Pull` is the one kind still gated off (the Pull RPC was
        // deleted in ue-r2-1h; rows of that kind survive only in
        // recents history, so no active row exists in production).
        // `cancel` must surface the policy gate as `Unsupported`
        // rather than firing a token no handler races.
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Pull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();
        assert_eq!(table.cancel(&id), CancelOutcome::Unsupported);
        assert!(
            !token.is_cancelled(),
            "token must NOT have been fired for an unsupported kind"
        );
    }

    #[tokio::test]
    async fn cancel_returns_not_found_for_unknown_or_drained_id() {
        let table = ActiveJobs::new();
        assert_eq!(table.cancel("not-a-real-id"), CancelOutcome::NotFound);

        // After a guard drops, its id is no longer active.
        let id = {
            let guard = table.register(
                ActiveJobKind::DelegatedPull,
                "p".to_string(),
                "m".to_string(),
                "/".to_string(),
            );
            let id = guard.transfer_id().to_string();
            guard.record_outcome(true, None);
            drop(guard);
            id
        };
        assert_eq!(table.cancel(&id), CancelOutcome::NotFound);
    }

    #[tokio::test]
    async fn cancellation_token_wakes_awaiter() {
        // Handler-shape regression test: a future awaiting on
        // `guard.cancellation_token().cancelled()` must resolve
        // when `table.cancel(id)` is called from another task.
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let id = guard.transfer_id().to_string();
        let token = guard.cancellation_token().clone();

        let waiter = tokio::spawn(async move {
            token.cancelled().await;
        });

        // Give the waiter a chance to actually park on the
        // cancelled() future before we fire it. The barrier
        // pattern from the concurrent-registers test is
        // overkill here; CancellationToken is well-behaved
        // and a yield is enough.
        tokio::task::yield_now().await;
        assert_eq!(table.cancel(&id), CancelOutcome::Cancelled);

        // The waiter resolves now that the token is cancelled.
        waiter.await.expect("waiter joined");
    }

    #[test]
    fn supports_cancellation_matches_dispatch_policy() {
        // D-2026-07-04-3: every kind that can hold an active row is
        // cancellable; only history-only Pull stays gated off.
        assert!(ActiveJobKind::Push.supports_cancellation());
        assert!(!ActiveJobKind::Pull.supports_cancellation());
        assert!(ActiveJobKind::PullSync.supports_cancellation());
        assert!(ActiveJobKind::DelegatedPull.supports_cancellation());
    }

    #[test]
    fn kind_strings_match_dispatch_site_names() {
        assert_eq!(ActiveJobKind::Push.as_str(), "push");
        assert_eq!(ActiveJobKind::Pull.as_str(), "pull");
        assert_eq!(ActiveJobKind::PullSync.as_str(), "pull_sync");
        assert_eq!(ActiveJobKind::DelegatedPull.as_str(), "delegated_pull");
    }

    #[tokio::test]
    async fn bytes_counter_starts_at_zero_and_reflects_reports() {
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let snap = table.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].bytes_completed, 0);

        let sink = guard.bytes_counter();
        sink.report(1024);
        sink.report(2048);
        let snap = table.snapshot();
        assert_eq!(
            snap[0].bytes_completed, 3072,
            "snapshot must reflect both reports"
        );
    }

    #[tokio::test]
    async fn bytes_counter_clones_share_state() {
        // The data plane is welcome to clone the sink — every
        // clone hits the same atomic. A clone outliving the
        // guard's Drop is also fine: it just bumps an orphaned
        // counter, no row reappears.
        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::DelegatedPull,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let sink_a = guard.bytes_counter();
        let sink_b = sink_a.clone();
        let sink_c = guard.bytes_counter();
        sink_a.report(10);
        sink_b.report(20);
        sink_c.report(30);
        let snap = table.snapshot();
        assert_eq!(snap[0].bytes_completed, 60);
    }

    /// pfc-4: a source-lane row counts completions and PLANNED bytes as
    /// the sender emits them. The destination's summary reconciliation
    /// then gives back the files that did not land and replaces the byte
    /// count with the authoritative one, so the live row stops claiming
    /// work the summary denies before `finish` re-states it at close.
    #[tokio::test]
    async fn summary_reconciliation_corrects_a_source_lane_row() {
        use blit_core::remote::transfer::ProgressEvent;

        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Push,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let progress = guard.progress();
        for _ in 0..3 {
            progress.report_source_event(&ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            });
            progress.report_source_event(&ProgressEvent::FileComplete {
                path: "f".into(),
                raw: None,
            });
        }
        let snap = table.snapshot();
        assert_eq!(snap[0].files_completed, 3);
        assert_eq!(snap[0].bytes_completed, 30);

        progress.report_source_event(&ProgressEvent::SummaryReconciled {
            files_failed: 1,
            files_landed: 2,
            bytes_landed: 20,
        });
        let snap = table.snapshot();
        assert_eq!(snap[0].files_completed, 2, "the failed file is given back");
        assert_eq!(
            snap[0].bytes_completed, 20,
            "the row takes the destination's byte total"
        );
    }

    /// The byte half rides the same lane gate as `Payload`: a
    /// destination-lane row's bytes come from `ByteProgressSink`, which
    /// already reconciles itself, so the event must move only files
    /// there. (No destination-side producer emits it — this pins the
    /// fold's posture if one ever relays the event.)
    #[tokio::test]
    async fn summary_reconciliation_leaves_destination_lane_bytes_alone() {
        use blit_core::remote::transfer::ProgressEvent;

        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Push,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let progress = guard.progress();
        progress.report_destination_event(&ProgressEvent::FileComplete {
            path: "f".into(),
            raw: None,
        });
        guard.bytes_counter().report(4096);

        progress.report_destination_event(&ProgressEvent::SummaryReconciled {
            files_failed: 1,
            files_landed: 0,
            bytes_landed: 0,
        });
        let snap = table.snapshot();
        assert_eq!(snap[0].files_completed, 0);
        assert_eq!(
            snap[0].bytes_completed, 4096,
            "the destination lane's bytes are the byte sink's to correct"
        );
    }

    /// cancelled-record-zero-counts: the destination's lane counts what it
    /// deleted and what failed as they happen, so a job that ends before
    /// its summary has its account; the source's lane names neither.
    #[tokio::test]
    async fn the_destination_lane_counts_deletions_and_failures_as_they_happen() {
        use blit_core::remote::transfer::ProgressEvent;

        let table = ActiveJobs::new();
        let guard = table.register(
            ActiveJobKind::Push,
            "p".to_string(),
            "m".to_string(),
            "/".to_string(),
        );
        let progress = guard.progress();
        progress.report_destination_event(&ProgressEvent::FileComplete {
            path: "f".into(),
            raw: None,
        });
        guard.bytes_counter().report(4096);
        for path in ["x", "y"] {
            progress.report_destination_event(&ProgressEvent::Deleted {
                path: path.into(),
                raw: None,
            });
        }
        progress.report_destination_event(&ProgressEvent::FileFailed {
            path: "g".into(),
            reason: "denied".into(),
            left_in_place: Some(false),
            raw: None,
        });
        progress.report_source_event(&ProgressEvent::Deleted {
            path: "z".into(),
            raw: None,
        });
        progress.report_source_event(&ProgressEvent::FileFailed {
            path: "h".into(),
            reason: "unreadable".into(),
            left_in_place: Some(false),
            raw: None,
        });
        assert_eq!(
            guard.progress_snapshot().account_so_far(),
            blit_core::generated::AccountSoFar {
                files_copied: 1,
                bytes_copied: 4096,
                entries_deleted: 2,
                files_failed: 1,
            }
        );
        drop(guard);
        let recent = table.recent();
        assert_eq!(recent[0].entries_deleted, 2, "and its record keeps them");
    }

    #[tokio::test]
    async fn drop_records_final_progress_in_recent() {
        let table = ActiveJobs::new();
        {
            let guard = table.register(
                ActiveJobKind::DelegatedPull,
                "p".to_string(),
                "m".to_string(),
                "/".to_string(),
            );
            guard.progress().finish(7, 5 * 1024 * 1024, true);
            guard.record_outcome(true, None);
        }
        let recent = table.recent();
        assert_eq!(recent.len(), 1);
        assert_eq!(
            recent[0].bytes,
            5 * 1024 * 1024,
            "recent record must carry final byte count"
        );
        assert_eq!(recent[0].files, 7);
        assert!(recent[0].tcp_fallback_used);
        assert!(recent[0].ok);
    }

    #[tokio::test]
    async fn report_after_drop_does_not_resurrect_row() {
        // A held sink whose guard has already dropped is a
        // benign no-op writer: the atomic is orphaned, the
        // table row is gone, and the next snapshot is still
        // empty.
        let table = ActiveJobs::new();
        let sink = {
            let guard = table.register(
                ActiveJobKind::DelegatedPull,
                "p".to_string(),
                "m".to_string(),
                "/".to_string(),
            );
            let sink = guard.bytes_counter();
            guard.record_outcome(true, None);
            sink
        };
        assert!(table.snapshot().is_empty(), "row drained on Drop");

        sink.report(999);
        assert!(
            table.snapshot().is_empty(),
            "post-Drop report must not re-insert"
        );
        // The TransferRecord captured at Drop reflects bytes
        // reported BEFORE the drop (zero here, since we
        // reported only after). The post-Drop report is lost
        // to consumers, which is the intended behavior — Drop
        // is the snapshot point for the ring entry.
        let recent = table.recent();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].bytes, 0);
    }
}
