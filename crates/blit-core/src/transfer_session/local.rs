//! Local transfers on the unified session (otp-11,
//! `docs/plan/OTP11_LOCAL_SESSION.md`).
//!
//! [`run_local_session`] joins both role drivers over
//! [`super::transport::in_process_pair`] — the same choreography as every
//! remote session (manifest streaming, destination-owned diff, the one
//! mirror delete rule, the destination-computed summary) — with the
//! LOCAL byte-carrier: a [`LocalApply`] extension on the destination
//! config under which needed files are applied in-process through the
//! shared payload planner and [`FsTransferSink`] (clonefile /
//! block-clone / copy_file_range where the platform has them), so no
//! payload byte rides any transport. `LocalApply` is process-local
//! config with no wire representation: only a caller holding BOTH
//! roots — this entry — can construct it (D-2026-07-05-3's
//! capability-selected write strategy, never role or initiator).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use async_trait::async_trait;
use eyre::{eyre, Result};
use tokio::sync::mpsc;

use crate::fs_enum::FileFilter;
use crate::generated::{FileHeader, MirrorMode, SessionOpen, TransferRole};
use crate::path_posix::relative_path_to_posix;
use crate::remote::transfer::payload::{TransferPayload, DEFAULT_PAYLOAD_PREFETCH};
use crate::remote::transfer::pipeline::execute_sink_pipeline_streaming;
use crate::remote::transfer::sink::{
    FileFailure, FsSinkConfig, FsTransferSink, NullSink, SinkOutcome, TransferSink,
};
use crate::remote::transfer::source::{
    FilteredSource, FsTransferSource, OpenedSourceFile, SourceScan, TransferSource,
};
use crate::remote::transfer::{RemoteTransferProgress, SmallFileProbe};
use crate::transfer_plan::PlanOptions;

use super::checkers::CheckerPool;
use super::phase_probe::{LocalPhase, LocalPhaseProbe};

/// Apply-pipeline workers for a normal run.
///
/// **This was 1**, which cost 2.7× on a local destination. Measured on the
/// owner's real tree (46,041 files / 7.36 GiB, `D:\Apps`) — the phase probe
/// put **81.7% of a local-to-local copy's wall clock in APPLY_BACKPRESSURE**,
/// i.e. the diff loop blocked handing payloads to the one sink worker:
///
/// | workers | local NVMe→NVMe | SMB destination |
/// |---|---|---|
/// | 1 | 17.68 s | 35.03 s |
/// | 2 | 9.50 s | — |
/// | 4 | 7.73 s | 35.22 s |
/// | 8 | 7.19 s | — |
/// | 16 | 6.58 s | 35.17 s |
///
/// 8 captures 2.46× of the available 2.69× and sits just past the knee.
///
/// Deliberately a FIXED value rather than the runtime-discovered treatment
/// `--checkers` got (D-2026-08-01-1). That decision applies to tuning the
/// program can work out at runtime, and here there is nothing to work out:
/// the network measurement is FLAT — concurrency neither helps nor hurts —
/// so no destination seen so far has an optimum below this. Adding an
/// adaptive throttle to the WRITE path, where per-file containment and
/// failure classification live, would be real risk bought for no measured
/// gain.
///
/// Known gap, stated rather than implied: only NVMe and SMB were measured.
/// A spinning disk or a heavily contended share could plausibly prefer
/// fewer, and no evidence either way exists yet. The hidden `--workers` pin
/// remains the diagnostic escape hatch if that turns up.
pub const DEFAULT_SINK_WORKERS: usize = 8;
use super::transport::in_process_pair;
use super::{
    run_destination, run_source, DestinationInstruments, DestinationSessionConfig,
    DestinationTarget, HelloConfig, SessionEndpoint, SourceInstruments, SourceSessionConfig,
};

// ---------------------------------------------------------------------------
// The local option/summary surface (re-homed from the deleted
// engine/options.rs + engine/summary.rs at otp-11b — the engine died;
// these types are the app-facing local contract, D2 of the slice doc).
// ---------------------------------------------------------------------------

/// Scope of mirror deletions. Matches the wire-side `MirrorMode` enum
/// (FilteredSubset / All). R58-F6 brought local up to parity with the
/// remote paths' wire `MirrorMode` scope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalMirrorDeleteScope {
    /// Default: only delete destination entries that the source-side
    /// filter would have allowed. Files matching `--exclude` patterns
    /// at the destination are left alone, because they're not in
    /// scope for this mirror operation.
    #[default]
    FilteredSubset,
    /// Delete every destination entry not present at the source,
    /// regardless of filter scope. Selected via `--delete-scope all`.
    All,
}

/// Local comparison policy. Mirrors the wire-side `ComparisonMode` enum
/// so local copy/mirror behaves the same as a same-options remote run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalCompareMode {
    /// Default size + mtime. Skip if both match.
    #[default]
    SizeMtime,
    /// Compare by Blake3 checksum. Slow but content-accurate.
    Checksum,
    /// Compare by size only. Mtime differences are ignored.
    SizeOnly,
    /// Transfer regardless of target state.
    Force,
    /// Transfer all files unconditionally (--ignore-times). Same
    /// outcome as Force at the planner level; kept as a separate
    /// variant so the user's intent is preserved in summaries.
    IgnoreTimes,
}

impl LocalCompareMode {
    /// Resolve onto the unified wire-side `ComparisonMode`, honoring
    /// the legacy `checksum: bool` under the default `SizeMtime`
    /// (back-compat: `--checksum` callers that haven't migrated to
    /// `compare_mode` keep their behavior). ue-r2-1c: the single home
    /// for this translation.
    pub fn resolve_comparison_mode(
        self,
        legacy_checksum: bool,
    ) -> crate::generated::ComparisonMode {
        use crate::generated::ComparisonMode;
        match self {
            LocalCompareMode::Checksum => ComparisonMode::Checksum,
            LocalCompareMode::SizeOnly => ComparisonMode::SizeOnly,
            LocalCompareMode::Force => ComparisonMode::Force,
            LocalCompareMode::IgnoreTimes => ComparisonMode::IgnoreTimes,
            LocalCompareMode::SizeMtime => {
                if legacy_checksum {
                    ComparisonMode::Checksum
                } else {
                    ComparisonMode::SizeMtime
                }
            }
        }
    }

    /// Same resolution, onto the perf-history snapshot enum (tuning
    /// buckets key on the full comparison policy — R59 finding #5).
    pub(crate) fn resolve_compare_snapshot(
        self,
        legacy_checksum: bool,
    ) -> crate::perf_history::CompareModeSnapshot {
        use crate::perf_history::CompareModeSnapshot;
        match self {
            LocalCompareMode::Checksum => CompareModeSnapshot::Checksum,
            LocalCompareMode::SizeOnly => CompareModeSnapshot::SizeOnly,
            LocalCompareMode::Force => CompareModeSnapshot::Force,
            LocalCompareMode::IgnoreTimes => CompareModeSnapshot::IgnoreTimes,
            LocalCompareMode::SizeMtime => {
                if legacy_checksum {
                    CompareModeSnapshot::Checksum
                } else {
                    CompareModeSnapshot::SizeMtime
                }
            }
        }
    }
}

/// Options for executing a local mirror/copy operation. The dead
/// engine-era axes (`force_tar`, `preserve_symlinks`,
/// `include_symlinks`, `skip_unchanged`) retired with the engine at
/// otp-11b — none was reachable from any production caller (slice doc
/// D2/F6 adjudication).
#[derive(Clone, Debug)]
pub struct LocalMirrorOptions {
    pub filter: FileFilter,
    pub mirror: bool,
    pub dry_run: bool,
    /// Presentation intent only (the caller decided to show progress).
    /// The event lane is `progress_events`; a caller that wants live
    /// events must attach one.
    pub progress: bool,
    /// clp-1: the caller's live-progress lane. A local session runs BOTH
    /// roles in this process, so ONE sink covers both: source-side
    /// enumeration liveness and the destination's diff/apply events land
    /// on the caller's single channel, with the caller as the only
    /// consumer. `None` (TUI, tests, every non-`-p` run) keeps the
    /// session event-free and the enumeration lines on stderr.
    pub progress_events: Option<RemoteTransferProgress>,
    pub verbose: bool,
    pub perf_history: bool,
    /// Skip any file the destination already has, regardless of
    /// comparison mode. Orthogonal to `checksum`; matches the wire
    /// `ignore_existing` for full route parity.
    pub ignore_existing: bool,
    /// Explicitly discard Windows attributes and named data streams at the
    /// SOURCE. False preserves strictly.
    pub drop_windows_metadata: bool,
    pub checksum: bool,
    /// R58-F7: comparison policy — `--size-only` / `--ignore-times` /
    /// `--force` honored on local copy/mirror the same way the remote
    /// routes honor them.
    pub compare_mode: LocalCompareMode,
    /// R58-F6: delete-scope policy for mirror. Only consulted when
    /// `mirror == true`.
    pub delete_scope: LocalMirrorDeleteScope,
    /// The hidden `--workers` debug limiter (always paired with
    /// `debug_mode`); bounds the apply pipeline's worker count.
    pub workers: usize,
    pub preserve_times: bool,
    pub debug_mode: bool,
    /// Resume interrupted transfers using block-level comparison (the
    /// local carrier's sink-level block phase).
    pub resume: bool,
    /// Discard writes (NullSink). Measures source read + pipeline
    /// throughput.
    pub null_sink: bool,
    /// Destination-comparison concurrency. **`0` — the value every real run
    /// uses — discovers it at runtime.**
    ///
    /// A non-zero value pins it and exists only for diagnostic comparison
    /// runs; there is deliberately no advertised CLI flag, because tuning the
    /// program can work out for itself must not become user-facing surface
    /// (FAST, SIMPLE, RELIABLE — see `.agents/repo-guidance.md`).
    pub checkers: usize,
    /// local-move-loses-uncarried: the caller will remove the source when
    /// the session ends well (`blit move`) — `SessionOpen`'s own word for
    /// it (cr-uv3-6). The session's source end then keeps the account of
    /// what it put on its manifest, as a daemon's does, and the summary
    /// carries its ticket ([`LocalMirrorSummary::source_ticket`]).
    pub source_removed_after: bool,
    /// Test-injection seam for the write backend — see [`SinkOverride`].
    /// Absent from production builds entirely.
    #[cfg(test)]
    pub sink_override: Option<SinkOverride>,
    /// Test-injection seam for the destination directory-sweep cache
    /// (ls-5): the test holds the very cache the session answers from and
    /// asserts it DID answer — the cr-ls1-9/cr-ls4-1 lesson, applied at
    /// build time rather than after a reviewer runs the revert. Absent
    /// from production builds entirely.
    #[cfg(test)]
    pub dir_stat_probe: Option<Arc<super::dir_stat::DirStatCache>>,
    /// Pre-built comparison pool. `None` (production) builds one from
    /// [`LocalMirrorOptions::checkers`].
    ///
    /// cr-ls1-9: injectable for the same reason `phase_probe` is — so a test
    /// can hold the very pool the session uses and assert the production diff
    /// actually dispatched onto it. Without that, removing the wiring at the
    /// call site leaves every checker test green.
    pub checker_pool: Option<CheckerPool>,
    /// ls-1 wall-clock breakdown. Default permits environment activation
    /// (`BLIT_TRACE_LOCAL_PHASES=1` + `BLIT_TRACE_RUN_ID`) and is otherwise
    /// inert; a caller that needs deterministic behaviour installs its own
    /// with [`LocalPhaseProbe::capture`] or [`LocalPhaseProbe::disabled`].
    pub phase_probe: LocalPhaseProbe,
    /// TRANSFER_RULINGS T2: the claims of the run this session belongs to.
    /// The passes of one run share them, so a name a later pass sends meets
    /// the file an earlier pass vouched for under another; `None`, the
    /// session keeps its own.
    pub claims: Option<Arc<crate::claims::DestinationClaims>>,
    /// TRANSFER_RULINGS T2 (a later retry): when this run retries another,
    /// what that run left of each retried entry's place at the destination;
    /// the destination holds each to it (`claims::place_verdict`). `None`
    /// for a run that retries none.
    pub retry_places: Option<Arc<crate::claims::RetryPlaces>>,
    /// LIST_JOBS "Running": a list's selection — its entries ARE the
    /// manifest: each reached beneath the source's root as what it was when
    /// the list was resolved, only listed folders walked, nothing else of
    /// the source looked at. `None`: the source is walked whole.
    pub selection: Option<Arc<Vec<crate::list_jobs::RunEntry>>>,
}

impl LocalMirrorOptions {
    /// Apply-pipeline workers this configuration will actually use.
    ///
    /// The session reads it from here rather than inlining the expression, so
    /// a test can assert the effective count through the SAME path production
    /// takes. Asserting on [`DEFAULT_SINK_WORKERS`] directly is a
    /// compile-time constant comparison — clippy rejects it, correctly, as
    /// proving nothing about what a session does.
    pub fn effective_sink_workers(&self) -> usize {
        if self.debug_mode {
            self.workers.max(1)
        } else {
            DEFAULT_SINK_WORKERS
        }
    }
}

/// A caller-supplied write backend, replacing the sink the session would
/// build (`FsTransferSink`, or `NullSink` under `--null`).
///
/// ls-4 (r10 `ls4-guard`): this exists so a test can prove the session's
/// apply pipeline RUNS CONCURRENTLY, not merely that it is configured to.
/// The reviewer forced the worker wiring back to one and every ls-4 test
/// stayed green — the same implementation-not-the-seam gap as cr-ls1-9,
/// which `checker_pool` injection closed for the diff. A wrapping sink that
/// measures peak in-flight `write_payload` calls is the only observer that
/// can see the difference, and it needs this seam to get installed.
///
/// `cfg(test)` (r11 `test-seam-api`): the seam is COMPILED OUT of production
/// rather than merely unused there. A public override would let any caller
/// bypass the `FsTransferSink`/`NullSink` construction that enforces
/// dry-run, checksum and resume behaviour, and would change the public
/// struct for a test's benefit. Only this crate's unit tests can name it,
/// and the release binary carries neither the field nor the branch.
#[cfg(test)]
#[derive(Clone)]
pub struct SinkOverride(pub Arc<dyn TransferSink>);

/// Hand-written because `dyn TransferSink` is not `Debug`. Reports presence,
/// not contents — the same shape as `LocalPhaseProbe`'s.
#[cfg(test)]
impl std::fmt::Debug for SinkOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SinkOverride").finish_non_exhaustive()
    }
}

impl Default for LocalMirrorOptions {
    fn default() -> Self {
        Self {
            filter: FileFilter::default(),
            mirror: false,
            dry_run: false,
            progress: false,
            progress_events: None,
            verbose: false,
            perf_history: true,
            ignore_existing: false,
            drop_windows_metadata: false,
            checksum: false,
            compare_mode: LocalCompareMode::default(),
            delete_scope: LocalMirrorDeleteScope::default(),
            workers: num_cpus::get().max(1),
            preserve_times: true,
            debug_mode: false,
            resume: false,
            null_sink: false,
            checkers: 0,
            source_removed_after: false,
            #[cfg(test)]
            sink_override: None,
            #[cfg(test)]
            dir_stat_probe: None,
            checker_pool: None,
            phase_probe: LocalPhaseProbe::default(),
            claims: None,
            retry_places: None,
            selection: None,
        }
    }
}

/// Why a transfer copied zero files. `JournalSkip` retired at otp-11b
/// with the unsound engine journal fast path (proven silent data loss
/// — see `docs/bench/otp11-local-2026-07-11/README.md`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TransferOutcome {
    /// Normal case: some work was attempted (files examined, possibly copied).
    #[default]
    Transferred,
    /// The run examined the source and found it up to date with the dest.
    UpToDate,
    /// The run examined the source and it contained zero files.
    SourceEmpty,
}

/// Summary of a local transfer execution.
///
///   - `scanned_files` / `scanned_bytes`: the source-side workload
///     observed by enumeration (post-filter, pre-diff).
///   - `planned_files`: entries the diff decided to transfer.
///   - `copied_files`: what the apply pipeline actually wrote.
///   - `total_bytes`: bytes the pipeline wrote — distinct from
///     `scanned_bytes` on incremental runs.
#[derive(Clone, Debug, Default)]
pub struct LocalMirrorSummary {
    pub planned_files: usize,
    pub copied_files: usize,
    pub total_bytes: u64,
    pub scanned_files: usize,
    pub scanned_bytes: u64,
    pub deleted_files: usize,
    pub deleted_dirs: usize,
    /// TREE_FIDELITY D9 (slice 3): the directories the source carried below
    /// its own root — what the scan found of them, as `scanned_files` of
    /// files.
    pub scanned_dirs: usize,
    /// TREE_FIDELITY D9 (slice 3): the directories this run made at the
    /// destination — those the source carries, and the parents of files —
    /// or, in a dry run, would make (`TransferSummary.directories_made`).
    pub directories_made: u64,
    /// TREE_FIDELITY D9 (slice 5): the links this run made at the
    /// destination, or, in a dry run, would make
    /// (`TransferSummary.links_made`).
    pub links_made: u64,
    pub dry_run: bool,
    pub duration: std::time::Duration,
    pub tar_shard_tasks: usize,
    pub tar_shard_files: usize,
    pub tar_shard_bytes: u64,
    pub raw_bundle_tasks: usize,
    pub raw_bundle_files: usize,
    pub raw_bundle_bytes: u64,
    pub large_tasks: usize,
    pub large_bytes: u64,
    /// Classifier for the CLI summary line.
    pub outcome: TransferOutcome,
    /// R47-F4: source-side entries the scan could not read, for people
    /// (`path (reason)`); nothing decides on them. Each is also a failure
    /// of the run, in `files_failed` and `failures` (unreadable-dir-exit-0,
    /// TRANSFER_RULINGS T1), which is what `blit move`'s source-side
    /// delete refuses on — once its retries are done (cr-r50-6): this
    /// list is of this one pass.
    pub unreadable_paths: Vec<String>,
    /// Destination-side per-file failures the session contained instead
    /// of aborting (pfc-4, D-2026-07-30-1). Exact count, including any
    /// past the reported-detail cap.
    pub files_failed: u64,
    /// The named subset of `files_failed`, capped at
    /// [`crate::remote::transfer::MAX_REPORTED_FILE_FAILURES`] — the
    /// same bounded report the wire carries, so local and remote runs
    /// render one shape.
    pub failures: Vec<FileFailure>,
    /// ssc-6: the exact failed-path set (uncapped on the local carrier)
    /// the CLI's end-of-run retry passes re-scan; `failed_paths_truncated`
    /// mirrors the wire flag and is always false here.
    pub failed_paths: Vec<String>,
    pub failed_paths_truncated: bool,
    /// cr-ecm13-3: the exact bytes of each of `failed_paths` whose name is
    /// not text, at its place (`TransferSummary.failed_paths_raw`).
    pub failed_paths_raw: Vec<Vec<u8>>,
    /// cr-r49-1: whether each of `failed_paths` is an entry the source's
    /// scan could not read, at its place, or none when none is
    /// (`TransferSummary.failed_paths_unread`).
    pub failed_paths_unread: Vec<bool>,
    /// TREE_FIDELITY D7 (slice 3): what each of `failed_paths` is the entry
    /// of — slice 5: a file's, a directory's or a link's — at its place, or
    /// none when each is a file's (`TransferSummary.failed_paths_kind`).
    pub failed_paths_kind: Vec<i32>,
    /// cr-rework-1: the subset of `failed_paths` whose failure left this
    /// run's own incomplete copy at the destination (see
    /// `TransferSummary.left_in_place`).
    pub left_in_place: Vec<String>,
    pub left_in_place_truncated: bool,
    /// Review cr-jl4fix2-1: the same for names that are not UTF-8, by their
    /// exact bytes (`TransferSummary.left_in_place_raw`).
    pub left_in_place_raw: Vec<Vec<u8>>,
    /// cr-rework-3: the failed paths whose incomplete copy was removed
    /// (see `TransferSummary.removed_incomplete`).
    pub removed_incomplete: Vec<String>,
    pub removed_incomplete_truncated: bool,
    /// manifest-key-display-text: the removed entries whose names are not
    /// text, by their exact bytes (`TransferSummary.removed_incomplete_raw`).
    pub removed_incomplete_raw: Vec<Vec<u8>>,
    /// Files whose destination attributes were repaired in place at diff
    /// time, with no payload bytes re-sent (pfc-6). Counted by the
    /// destination end, so a remote session repairs the same way without
    /// an initiator-visible count — the wire summary is not extended.
    pub files_repaired: u64,
    /// local-move-loses-uncarried: the ticket for the account this
    /// session's source end kept of what it sent, when it was opened as
    /// one whose source will be removed
    /// ([`LocalMirrorOptions::source_removed_after`]); empty otherwise.
    /// What a move's removal presents (`admin::rm::delete_local_path`).
    pub source_ticket: Vec<u8>,
    /// TRANSFER_RULINGS T2: every name not copied because its destination
    /// file is one this run vouched for under another name — both names
    /// exact, past the 64 `failures` sample; each is among the failures too.
    pub clashes: Vec<crate::claims::SameFile>,
    /// The clash list could not carry them all (`files_failed` is exact).
    pub clashes_truncated: bool,
    /// TRANSFER_RULINGS T2 (a later retry): what stood at each failed
    /// entry's place at the destination as the session ended, at the place
    /// of each of `failed_paths` (`TransferSummary.failed_paths_place`); a
    /// shorter list leaves the rest not known.
    pub failed_paths_place: Vec<crate::generated::FailedPlace>,
    /// TRANSFER_RULINGS T2 (a dry run): two names this dry run would make
    /// where nothing stands that differ only in case — one file at a
    /// destination that folds case, which only a run can find
    /// ([`super::UnseenClash`]). Always `None` for a run that writes.
    pub unseen_clash: Option<super::UnseenClash>,
    /// TREE_FIDELITY D9 (slice 4): what the source's walk met and did not
    /// carry, by kind (`TransferSummary.not_carried`) — the same in a dry
    /// run.
    pub not_carried: crate::not_carried::NotCarriedCounts,
    /// A sample of them by name (`TransferSummary.not_carried_named`), and
    /// whether it could not hold them all.
    pub not_carried_named: Vec<crate::not_carried::NamedNotCarried>,
    pub not_carried_named_truncated: bool,
    /// LIST_JOBS "Running": a run given a list's selection — how many
    /// entries it held, and those it skipped (gone, or no longer what they
    /// were, or inside the destination); `None` for a run of the whole
    /// source.
    pub selection: Option<SelectionRun>,
}

/// LIST_JOBS "Running": what a run made of a list's selection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionRun {
    /// How many entries the selection held.
    pub entries: u64,
    /// How many it skipped, and the first [`crate::list_jobs::resolve::KEPT`]
    /// of them.
    pub skipped: u64,
    pub skipped_named: Vec<crate::list_jobs::EntrySkipped>,
}

/// Process-local destination extension: apply needed files in-process
/// instead of requesting them from the source. Constructed only by
/// [`run_local_session`] — the fields are crate-private, so no caller
/// outside this crate (and no wire peer, which has no representation
/// for it at all) can select the local carrier.
pub struct LocalApply {
    /// Source root for the payload planner (absolute paths =
    /// `src_root.join(relative_path)`).
    pub(super) src_root: PathBuf,
    /// The pre-built local write backend (FsTransferSink with the full
    /// user config, or NullSink under `--null`).
    pub(super) sink: Arc<dyn TransferSink>,
    /// Unfiltered source used by the apply pipeline to prepare
    /// payloads (tar builds, availability checks). Filtering already
    /// happened at scan time; prepare only reads planned entries.
    pub(super) prepare_source: Arc<dyn TransferSource>,
    /// Planner knobs for grouping needed headers into payloads —
    /// the same planner the session source uses for its needs.
    pub(super) plan_options: PlanOptions,
    /// Mirror delete scope under `MirrorMode::FilteredSubset`: the
    /// user's `FileFilter` directly (process-local twin of deriving it
    /// from the wire `SessionOpen.filter` — same type, same delete
    /// pass).
    pub(super) mirror_scope_filter: FileFilter,
    /// `--dry-run`: the sink already refuses writes; the mirror delete
    /// pass runs in plan-only mode (counts, deletes nothing).
    pub(super) dry_run: bool,
    /// `--null`: the sink discards every payload. Read only by
    /// [`LocalApply::applies_changes`] — a diagnostics run must not become
    /// the one thing that mutates the destination (pfc-6).
    pub(super) null_sink: bool,
    /// Pipeline worker count: 1 (the old streaming pipeline's default
    /// shape) unless the hidden `--workers` debug limiter set
    /// `debug_mode` (review otp-11a F7).
    pub(super) sink_workers: usize,
    /// Counters the entry folds into [`LocalMirrorSummary`] afterward.
    pub(super) stats: Arc<LocalApplyStats>,
    /// ls-1 wall-clock breakdown, resolved once by the session entry. Rides
    /// here because `LocalApply` is the one value threaded through every
    /// destination-side local phase (diff, plan, apply, delete).
    pub(super) phase_probe: LocalPhaseProbe,
    /// The session's dedicated destination-comparison pool (`--checkers`),
    /// built once and shared by every chunk so threads are not respawned per
    /// chunk.
    pub(super) checker_pool: CheckerPool,
    /// ls-5: the session's destination directory-sweep cache — one
    /// `read_dir` per directory answers most per-file target resolutions
    /// (see [`super::dir_stat::DirStatCache`]). Carried here so the
    /// session drive loop shares the instance a test may have injected.
    pub(super) dir_stats: Arc<super::dir_stat::DirStatCache>,
    /// TRANSFER_RULINGS T2: the run's claims on its destination's files,
    /// shared by the diff and the sink's writers.
    pub(super) claims: Arc<crate::claims::DestinationClaims>,
    /// TRANSFER_RULINGS T2 (a later retry): [`LocalMirrorOptions::retry_places`].
    pub(super) retry_places: Option<Arc<crate::claims::RetryPlaces>>,
}

/// Destination-side counters for the local summary. Atomics because
/// the diff loop (control lane) and the delete pass (SourceDone arm)
/// write them at different points of the session.
#[derive(Default)]
pub struct LocalApplyStats {
    pub(super) scanned_files: AtomicU64,
    pub(super) scanned_bytes: AtomicU64,
    pub(super) tar_shard_tasks: AtomicU64,
    pub(super) tar_shard_files: AtomicU64,
    pub(super) tar_shard_bytes: AtomicU64,
    pub(super) large_tasks: AtomicU64,
    pub(super) large_bytes: AtomicU64,
    pub(super) deleted_files: AtomicU64,
    pub(super) deleted_dirs: AtomicU64,
    /// TREE_FIDELITY D9 (slice 3): the directory entries the source carried
    /// below its own root.
    pub(super) scanned_dirs: AtomicU64,
}

/// A running local-apply pipeline: the destination diff queues
/// payloads, `finish()` closes the queue and joins the pipeline for
/// the write totals (the same join discipline as the data-plane
/// receive). A run dropped WITHOUT `finish()` — a session error or a
/// cancelled future — aborts the pipeline task at its next payload
/// boundary (review otp-11a F3): the in-flight `spawn_blocking` write
/// completes, queued payloads are dropped, and no write continues
/// behind an operation that already returned.
pub(super) struct LocalApplyRun {
    payload_tx: Option<mpsc::Sender<TransferPayload>>,
    pipeline: Option<tokio::task::JoinHandle<Result<SinkOutcome>>>,
    /// ls-1: times the drain in [`LocalApplyRun::finish`].
    phase_probe: LocalPhaseProbe,
}

impl Drop for LocalApplyRun {
    fn drop(&mut self) {
        if let Some(handle) = &self.pipeline {
            handle.abort();
        }
    }
}

impl LocalApply {
    /// Does this destination write files in this session? False for
    /// `--dry-run` (which must not mutate at all — its mirror pass is
    /// plan-only too) and `--null` (a throughput diagnostic whose sink
    /// discards payloads; its mirror delete pass has always executed,
    /// but its copy path must stay write-free). The destination diff's
    /// in-place attribute repair (pfc-6) is off for both.
    pub(super) fn applies_changes(&self) -> bool {
        !self.dry_run && !self.null_sink
    }

    /// Spawn the apply pipeline — the shared streaming sink pipeline
    /// (prefetched prepares, blocking-pool writes) over this config's
    /// sink.
    pub(super) fn start(&self, progress: Option<RemoteTransferProgress>) -> LocalApplyRun {
        let (payload_tx, payload_rx) =
            mpsc::channel::<TransferPayload>(DEFAULT_PAYLOAD_PREFETCH.max(1));
        let source = Arc::clone(&self.prepare_source);
        // One pipeline worker per sink handle — the old streaming
        // pipeline's default shape is one; the hidden `--workers`
        // debug limiter (which always sets debug_mode) widens it
        // (review otp-11a F7).
        let sinks: Vec<Arc<dyn TransferSink>> = (0..self.sink_workers.max(1))
            .map(|_| Arc::clone(&self.sink))
            .collect();
        let pipeline = tokio::spawn(async move {
            execute_sink_pipeline_streaming(
                source,
                sinks,
                payload_rx,
                DEFAULT_PAYLOAD_PREFETCH,
                progress.as_ref(),
            )
            .await
        });
        LocalApplyRun {
            payload_tx: Some(payload_tx),
            pipeline: Some(pipeline),
            phase_probe: self.phase_probe.clone(),
        }
    }

    /// Group one diff chunk's needed headers into payloads, folding
    /// the planner-mix counters. SOURCE_SIDE_CONTAINMENT D-E / D3
    /// (D-2026-09-28-4, ssc-4): the availability pre-open that used to
    /// drop unopenable entries into the scan's unreadable list is gone —
    /// the packer (shards) and the sink (single files) contain the same
    /// failures per file, and an entry that enumerated is in the manifest,
    /// so its unopenability never makes a mirror deletion unsafe.
    pub(super) async fn plan_chunk(&self, needed: Vec<FileHeader>) -> Result<Vec<TransferPayload>> {
        if needed.is_empty() {
            return Ok(Vec::new());
        }
        let payloads = crate::remote::transfer::payload::plan_transfer_payloads(
            needed,
            &self.src_root,
            self.plan_options,
        )?;
        for payload in &payloads {
            match payload {
                TransferPayload::TarShard { headers } => {
                    self.stats.tar_shard_tasks.fetch_add(1, Ordering::Relaxed);
                    self.stats
                        .tar_shard_files
                        .fetch_add(headers.len() as u64, Ordering::Relaxed);
                    self.stats.tar_shard_bytes.fetch_add(
                        headers.iter().map(|h| h.size).sum::<u64>(),
                        Ordering::Relaxed,
                    );
                }
                TransferPayload::File(header) => {
                    self.stats.large_tasks.fetch_add(1, Ordering::Relaxed);
                    self.stats
                        .large_bytes
                        .fetch_add(header.size, Ordering::Relaxed);
                }
                // The local planner emits only File/TarShard; resume
                // block payloads are receive-side wire shapes.
                _ => {}
            }
        }
        Ok(payloads)
    }
}

impl LocalApplyRun {
    /// Queue one payload (bounded — the diff loop inherits the
    /// pipeline's backpressure, exactly as the wire carriers lean on
    /// transport backpressure).
    pub(super) async fn queue(&self, payload: TransferPayload) -> Result<()> {
        self.payload_tx
            .as_ref()
            .expect("local apply queue used after finish")
            .send(payload)
            .await
            .map_err(|_| eyre!("local apply pipeline stopped early"))
    }

    /// Close the queue and join the pipeline. Returns the write
    /// totals; surfaces the pipeline's own error as the root cause.
    pub(super) async fn finish(mut self) -> Result<SinkOutcome> {
        // ls-1: dropping the sender closes the queue, so everything after
        // this point is the pipeline draining work the diff already handed
        // it — see `LocalPhase::Apply` for what that does and does not mean.
        self.payload_tx.take();
        let drain_started = self.phase_probe.is_enabled().then(Instant::now);
        let pipeline = self
            .pipeline
            .take()
            .expect("local apply pipeline joined twice");
        let outcome = pipeline
            .await
            .map_err(|err| eyre!("local apply pipeline panicked: {err}"));
        if let Some(started) = drain_started {
            self.phase_probe
                .record(LocalPhase::Apply, started.elapsed());
        }
        outcome?
    }
}

/// Source wrapper that drops manifest entries under the destination
/// subtree when the destination sits inside the source — the session
/// twin of the old engine's `exclude_dest_subtree` (pinned by
/// `nested_destination_does_not_self_copy`: without it, each run
/// re-copies the destination into itself one level deeper).
struct DestSubtreeExcludedSource {
    inner: Arc<dyn TransferSource>,
    /// The destination's relative path under the source root, by its
    /// exact bytes, `/`-separated (no trailing slash) — manifest-key-
    /// display-text: matched against each entry's exact name, so a twin of
    /// its text that is another name is not left out with it.
    exclude_rel: Vec<u8>,
}

#[async_trait]
impl TransferSource for DestSubtreeExcludedSource {
    fn scan(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, true, false)
    }

    fn scan_without_windows_metadata(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, false, false)
    }

    async fn prepare_payload(
        &self,
        payload: TransferPayload,
    ) -> Result<crate::remote::transfer::payload::PreparedPayload> {
        self.inner.prepare_payload(payload).await
    }

    async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
        self.inner.open_file(header).await
    }

    fn files_from_scope(&self) -> Option<std::collections::HashSet<PathBuf>> {
        self.inner.files_from_scope()
    }

    fn files_from_unnamed(&self) -> Vec<String> {
        self.inner.files_from_unnamed()
    }

    fn files_from_exact(&self) -> bool {
        self.inner.files_from_exact()
    }

    fn files_from_unread(&self) -> std::collections::HashSet<PathBuf> {
        self.inner.files_from_unread()
    }

    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn scan_seeing(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        self.scan_with_metadata_policy(filter, unreadable_paths, preserve_windows_metadata, true)
    }
}

impl DestSubtreeExcludedSource {
    fn scan_with_metadata_policy(
        &self,
        filter: Option<FileFilter>,
        unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        preserve_windows_metadata: bool,
        seeing: bool,
    ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
        let (mut inner_rx, mut scan) = if seeing {
            self.inner
                .scan_seeing(filter, unreadable_paths, preserve_windows_metadata)
        } else if preserve_windows_metadata {
            self.inner.scan(filter, unreadable_paths)
        } else {
            self.inner
                .scan_without_windows_metadata(filter, unreadable_paths)
        };
        let (tx, rx) = mpsc::channel(64);
        let exact = self.exclude_rel.clone();
        let handle = tokio::spawn(async move {
            let mut forwarded = 0u64;
            while let Some(header) = inner_rx.recv().await {
                let name = crate::entry_name::exact_of_header(&header);
                let below = name.len() > exact.len()
                    && name.starts_with(&exact)
                    && name[exact.len()] == b'/';
                if name == exact.as_slice() || below {
                    continue;
                }
                // The scan counts the files it carries (TREE_FIDELITY slice
                // 3: its directories ride the same manifest).
                if !crate::entry_kind::is_directory(&header) {
                    forwarded += 1;
                }
                if tx.send(header).await.is_err() {
                    break;
                }
            }
            Ok(forwarded)
        });
        scan.replace_primary(handle);
        (rx, scan)
    }
}

/// The destination's POSIX relative path under the source root, when
/// (and only when) it nests inside it, resolved through canonical
/// deepest-existing-ancestor comparison so `./src` vs `src/backup` and
/// symlinked ancestors are detected.
#[cfg(test)]
fn dest_subtree_rel(src_root: &Path, dst_root: &Path) -> Option<String> {
    crate::transfers::resolution::validate_local_transfer_roots(src_root, dst_root, false)
        .ok()
        .flatten()
        .map(|rel| relative_path_to_posix(&rel))
}

/// Run one LOCAL transfer as a full session: both role drivers joined
/// over the in-process pair, bytes applied through [`LocalApply`].
/// This is the ONLY local transfer entry (D-2026-07-05-1) — the
/// `blit_core::transfers::local::run` chokepoint (CLI + TUI) rides it.
pub async fn run_local_session(
    src_root: &Path,
    dst_root: &Path,
    options: LocalMirrorOptions,
) -> Result<LocalMirrorSummary> {
    // mirror-list-deletes-unlisted: a mirror takes no list of files —
    // refused before anything is read, made or deleted. The local open
    // carries no filter (the filter rides `LocalApply` and the source
    // chain), so the session's own check at OPEN cannot see it here.
    if options.mirror && options.filter.files_from.is_some() {
        return Err(eyre::Report::new(super::MirrorListRefusal));
    }
    // LIST_JOBS slice 2: the transfer reads no list's lines — a list is
    // resolved into a job's entries (`options.selection`); only a retry's
    // exact paths are a list here.
    if options.filter.files_from.is_some() && !options.filter.files_from_exact {
        return Err(eyre::Report::new(super::ListLinesRefusal));
    }
    // A list's selection is a copy's: a mirror would delete what it does not
    // name (slice 4 builds that), and a move takes no list.
    if options.selection.is_some() && options.mirror {
        return Err(eyre::Report::new(super::MirrorListRefusal));
    }
    if options.selection.is_some() && options.source_removed_after {
        return Err(eyre!("a move takes no list: a list's job is a copy"));
    }
    let started = Instant::now();
    // ls-1: resolve the probe once, here, so every phase folds into one
    // accumulator and the environment is read exactly once per session.
    let phase_probe = options.phase_probe.clone().or_from_env();
    // One dedicated comparison pool per session, built before any chunk so
    // its threads are not respawned per chunk.
    let checker_pool = match options.checker_pool.clone() {
        Some(pool) => pool,
        None => CheckerPool::new(options.checkers)?,
    };
    // ph-4 (`PERF_HISTORY_PLANNING`): warm-start the checker dial from
    // this route's newest seed. The hint is measured before it is
    // adopted (see `AdaptiveCheckers::seed_hint`), a `--checkers` pin
    // ignores it, and any lookup failure is silently a cold start.
    if options.perf_history && !options.dry_run {
        let route = crate::perf_history::RouteTag {
            topology: crate::perf_history::Topology::Local,
            local_role: crate::perf_history::LocalRole::Source,
            initiator: crate::perf_history::Initiator::Cli,
            peer_key: Some(dst_root.display().to_string()),
        };
        if let Some(seed) = crate::seed_store::route_seed_user(&route) {
            if let Some(checkers) = seed.checkers {
                checker_pool.seed_hint(checkers as usize);
            }
        }
    }

    // TREE_FIDELITY D3 (`tf-5e`): a link typed as itself is there, wherever
    // it leads — to nothing too.
    // TREE_FIDELITY D3 (`tf-5j`, ledger F106): and one that is not what it
    // was typed as is refused in the words every route refuses it in.
    if let Some(why) = crate::rooted::RootLink::as_typed(src_root).not_there(src_root) {
        return Err(eyre!(
            "{}",
            crate::rooted::not_as_typed(&src_root.display().to_string(), &why)
        ));
    }
    let nested_dest_rel =
        crate::transfers::resolution::validate_local_transfer_roots(src_root, dst_root, false)?;
    // TREE_FIDELITY D9 (slice 4, `tf-4e`): the destination's missing
    // directories — those above its root, its root's own parent among them —
    // are made by the session, beneath the deepest of them that stands, which
    // its writers hold (`FsTransferSink`'s `Within`), and counted as every
    // directory it makes is (`directories_made`), as a daemon's destination
    // makes and counts them. They were made here, by their path, before the
    // session, and counted nowhere: a one-file copy to `dst/a/b/one.txt`
    // said it made no directory.

    let compare_mode = options
        .compare_mode
        .resolve_comparison_mode(options.checksum);
    let mirror_kind = if options.mirror {
        match options.delete_scope {
            LocalMirrorDeleteScope::FilteredSubset => MirrorMode::FilteredSubset,
            LocalMirrorDeleteScope::All => MirrorMode::All,
        }
    } else {
        MirrorMode::Off
    };
    let open = SessionOpen {
        initiator_role: TransferRole::Source as i32,
        compare_mode: compare_mode as i32,
        ignore_existing: options.ignore_existing,
        drop_windows_metadata: options.drop_windows_metadata,
        // The local carrier moves no bytes on any lane; in-stream keeps
        // the responder from binding a TCP data plane.
        in_stream_bytes: true,
        mirror_enabled: options.mirror,
        mirror_kind: mirror_kind as i32,
        source_removed_after: options.source_removed_after,
        ..Default::default()
    };

    // One merged unreadable list: scan-side (source instruments) and
    // apply-side (availability checks) — the move gate reads it whole.
    let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
        Arc::default();

    // Source chain: fs source → user filter (the universal
    // FilteredSource chokepoint, same as push/pull) → dest-subtree
    // exclusion when dst nests inside src.
    //
    // clp-1: the fs source carries the caller's progress lane, so its
    // enumeration liveness reports as events instead of raw stderr
    // lines that would fight the caller's live row. `prepare_source`
    // shares this instance and never scans, so the handle is inert
    // there.
    // LIST_JOBS "Running": a list's entries, and where the scan says each it
    // could not take.
    let selected =
        options
            .selection
            .as_ref()
            .map(|entries| crate::remote::transfer::source::Selected {
                entries: Arc::clone(entries),
                skips: Arc::default(),
            });
    // TREE_FIDELITY D3 (`tf-5e`): the operand as it was typed — `link`, the
    // link itself; `link/`, what it points to.
    let fs_source: Arc<dyn TransferSource> = Arc::new(
        FsTransferSource::of_operand(src_root.to_path_buf())
            .with_selection(selected.clone())
            .with_excluded_subtree(nested_dest_rel.clone())
            // A handle that only feeds a job log draws nothing, so the
            // source keeps its plain heartbeat (JOB_LOGS jl-2).
            .with_progress(
                options
                    .progress_events
                    .clone()
                    .filter(RemoteTransferProgress::has_ui),
            )
            .with_phase_probe(phase_probe.clone())
            // audit-16: a sink-less run (no progress lane attached) only
            // prints the raw enumeration heartbeat under `--verbose`, or
            // when `-p` was requested at all (clp-2 residue c: `-p` on a
            // redirected/non-TTY stderr can't draw a row, so the sink
            // never attaches either — that fallback keeps the heartbeat
            // as the only liveness signal and predates this gate).
            .with_verbose(options.verbose || options.progress),
    );
    // cr-g3fix6-2: a mirror that deletes only within the filter's scope
    // records what the walk prunes; the session's source half sends it to
    // the destination's deletion pass (`ManifestPruned`).
    let filtered: Arc<dyn TransferSource> = Arc::new(
        FilteredSource::new(Arc::clone(&fs_source), options.filter.clone_without_cache())
            .recording_pruned(super::mirrors_filtered_subset(&open)),
    );
    let scan_source: Arc<dyn TransferSource> = match nested_dest_rel {
        Some(rel) => Arc::new(DestSubtreeExcludedSource {
            inner: filtered,
            exclude_rel: crate::raw_name::raw_relative_bytes(&rel)
                .unwrap_or_else(|| relative_path_to_posix(&rel).into_bytes()),
        }),
        None => filtered,
    };

    // Local write backend — the old orchestrator's exact construction.
    // ls-4/r11: in TEST builds only, an injected override wins so a test can
    // observe the pipeline's real concurrency through this exact entry point
    // (see `SinkOverride`). Production builds compile neither the field nor
    // this branch.
    #[cfg(test)]
    let test_override: Option<Arc<dyn TransferSink>> = options
        .sink_override
        .as_ref()
        .map(|SinkOverride(sink)| Arc::clone(sink));
    #[cfg(not(test))]
    let test_override: Option<Arc<dyn TransferSink>> = None;
    // TRANSFER_RULINGS T2: the claims of the run this session is part of —
    // the caller's, where its passes share them, or this session's own.
    let claims = options.claims.clone().unwrap_or_default();
    let sink: Arc<dyn TransferSink> = if let Some(sink) = test_override {
        sink
    } else if options.null_sink {
        Arc::new(NullSink::new())
    } else {
        // TRANSFER_RULINGS T2: its writers claim what they open, in the
        // run's claims — the same the diff claims in.
        Arc::new(FsTransferSink::new(
            src_root.to_path_buf(),
            dst_root.to_path_buf(),
            FsSinkConfig {
                preserve_times: options.preserve_times,
                dry_run: options.dry_run,
                checksum: if options.checksum {
                    Some(crate::checksum::ChecksumType::Blake3)
                } else {
                    None
                },
                resume: options.resume,
                compare_mode,
                ignore_existing: options.ignore_existing,
                claims: Some(Arc::clone(&claims)),
            },
        ))
    };

    // ls-5: the session's destination directory-sweep cache. In TEST
    // builds an injected instance wins for the same reason `SinkOverride`
    // exists — so a test can hold the very cache the session answers from
    // and assert it DID answer, which no tree comparison can see.
    #[cfg(test)]
    let dir_stats = options.dir_stat_probe.clone().unwrap_or_default();
    #[cfg(not(test))]
    let dir_stats = Arc::new(super::dir_stat::DirStatCache::default());

    let stats = Arc::new(LocalApplyStats::default());
    let local_apply = LocalApply {
        src_root: src_root.to_path_buf(),
        sink,
        prepare_source: Arc::clone(&fs_source),
        plan_options: PlanOptions::default(),
        mirror_scope_filter: options.filter.clone_without_cache(),
        dry_run: options.dry_run,
        null_sink: options.null_sink,
        sink_workers: options.effective_sink_workers(),
        stats: Arc::clone(&stats),
        phase_probe: phase_probe.clone(),
        checker_pool: checker_pool.clone(),
        dir_stats,
        claims,
        retry_places: options.retry_places.clone(),
    };

    let source_cfg = SourceSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::initiator(open),
        plan_options: PlanOptions::default(),
        data_plane_host: None,
        instruments: SourceInstruments {
            // The LOCAL carrier's source sends no payload record, so it
            // has no per-file completion to report — the destination's
            // apply pipeline owns the whole per-file lane. Keeping this
            // `None` is also what keeps pfc-4's source-side completion
            // retraction (`source_send_half`, cr-pfc2-2) out of a lane
            // that never completed anything.
            progress: None,
            unreadable: Some(Arc::clone(&unreadable)),
            trace_data_plane: false,
            session_phase_trace: Default::default(),
            lifecycle_trace: Default::default(),
            small_file_probe: SmallFileProbe::disabled(),
            // ph-1c: the local carrier records via its own return path.
            on_terminal_summary: None,
            // ph-5: the LOCAL carrier moves bytes in-process — there is
            // no network dial to seed or record; local worker scaling
            // is the checker/apply pools (ph-4).
            stream_seed: None,
            settled_streams_out: None,
            #[cfg(test)]
            dial_test_samples: None,
            #[cfg(test)]
            dial_terminal_test_gate: None,
            #[cfg(test)]
            dial_proposal_test_gate: None,
            #[cfg(test)]
            dial_membership_test_gate: None,
        },
    };
    let dest_cfg = DestinationSessionConfig {
        hello: HelloConfig::default(),
        endpoint: SessionEndpoint::Responder,
        data_plane_host: None,
        receiver_capacity: None,
        instruments: DestinationInstruments {
            small_file_probe: SmallFileProbe::disabled(),
            // clp-1: the destination end of the caller's one lane — its
            // diff reports the files-to-transfer denominator and the
            // local apply pipeline reports bytes and per-file
            // completions (a file the sink contained as failed never
            // completes here, D-2026-07-30-1).
            progress: options.progress_events.clone(),
            ..Default::default()
        },
        local_apply: Some(local_apply),
    };

    let (a, b) = in_process_pair();
    // win-1: both roles are polled from this one future, so each is boxed
    // — the join then holds two pointers instead of two whole sessions.
    // ci-win-stack-budget: and each is built apart, so that this frame does
    // not hold the two sessions on their way to the heap either.
    let dst_target = DestinationTarget::Fixed(dst_root.to_path_buf());
    let (source_result, dest_result) = tokio::join!(
        super::boxed_apart(|| run_source(source_cfg, a, scan_source)),
        super::boxed_apart(|| run_destination(dest_cfg, b, dst_target)),
    );
    // ls-1: emit before the fault match, so a failed session still yields its
    // breakdown — a run that died slowly is exactly the one worth timing.
    // cr-ls1-4: and say so in the artifact. On a failure the spans are a
    // floor, not a measurement, because the work inside them stopped early;
    // an unflagged truncated phase would read as a fast one.
    phase_probe.emit(
        started.elapsed(),
        dest_result.is_err() || source_result.is_err(),
    );
    // The destination is the scorer and holds the primary fault
    // (refusals, apply failures, delete failures); a source-only
    // failure (scan abort) surfaces when the destination succeeded.
    // local-move-loses-uncarried: the source end's summary carries the
    // ticket for its account of what it sent (a move's, or none).
    let (outcome, source_ticket) = match dest_result {
        Ok(outcome) => (outcome, source_result?.source_ticket),
        Err(err) => return Err(err),
    };

    let scanned_files = stats.scanned_files.load(Ordering::Relaxed) as usize;
    let scanned_dirs = stats.scanned_dirs.load(Ordering::Relaxed) as usize;
    let scanned_bytes = stats.scanned_bytes.load(Ordering::Relaxed);
    // For people: each as `path (reason)`; nothing reads them back.
    let unreadable_paths = unreadable
        .lock()
        .map_err(|err| eyre!("unreadable-path accumulator poisoned: {err}"))?
        .iter()
        .map(ToString::to_string)
        .collect();

    // json-transferred-zero: a copy that sent nothing and failed nothing is
    // up to date (or found an empty source) whatever its comparison. The
    // classification mirrored the old fast-path gate, which a checksum or a
    // comparison other than size and time skipped: such a run with nothing
    // to do said "Copy complete", "Copied: 0 file(s)", and `transferred` in
    // `--json`. A mirror is not classified (its closing line is the
    // owner's question of one report for every route).
    let classified = !options.mirror;
    let copied_files = outcome.summary.files_transferred as usize;
    // TRANSFER_RULINGS T1: "up to date" says every file is of the source's
    // size and second — never of a run in which a file failed, which is
    // not (a run whose only change failed printed "Up to date").
    // cr-r50-5: and "empty" says the scan found nothing to carry — never of
    // one that selected an entry and could not carry it (a time it could
    // not read), which is a run with a failure.
    // TREE_FIDELITY D3, D9 (slice 3): and "empty" is of a source with no
    // directory below it either; "up to date" of a run that made none.
    // TREE_FIDELITY D9 (slice 4): and "empty" never of a source that holds
    // what is not carried — (slice 5) nor of one that holds a link: the
    // session says whether its manifest named anything beyond the root.
    let not_carried = crate::not_carried::NotCarriedCounts::from_wire(&outcome.summary.not_carried);
    let outcome_class = if classified
        && scanned_files == 0
        && scanned_dirs == 0
        && outcome.summary.source_empty
        && outcome.summary.files_failed == 0
        && not_carried.is_empty()
    {
        TransferOutcome::SourceEmpty
    } else if classified
        && copied_files == 0
        && outcome.summary.directories_made == 0
        && outcome.summary.links_made == 0
        && outcome.summary.files_failed == 0
    {
        TransferOutcome::UpToDate
    } else {
        TransferOutcome::Transferred
    };

    let summary = LocalMirrorSummary {
        planned_files: outcome.needed_paths.len(),
        copied_files,
        total_bytes: outcome.summary.bytes_transferred,
        scanned_files,
        scanned_bytes,
        deleted_files: stats.deleted_files.load(Ordering::Relaxed) as usize,
        deleted_dirs: stats.deleted_dirs.load(Ordering::Relaxed) as usize,
        scanned_dirs,
        directories_made: outcome.summary.directories_made,
        links_made: outcome.summary.links_made,
        dry_run: options.dry_run,
        duration: started.elapsed(),
        tar_shard_tasks: stats.tar_shard_tasks.load(Ordering::Relaxed) as usize,
        tar_shard_files: stats.tar_shard_files.load(Ordering::Relaxed) as usize,
        tar_shard_bytes: stats.tar_shard_bytes.load(Ordering::Relaxed),
        raw_bundle_tasks: 0,
        raw_bundle_files: 0,
        raw_bundle_bytes: 0,
        large_tasks: stats.large_tasks.load(Ordering::Relaxed) as usize,
        large_bytes: stats.large_bytes.load(Ordering::Relaxed),
        outcome: outcome_class,
        unreadable_paths,
        // pfc-4: the destination's failure report, taken from the same
        // summary the wire carriers return, so the local surface pfc-5
        // renders is the remote one.
        files_failed: outcome.summary.files_failed,
        failures: crate::transfers::failures::failures_of(&outcome.summary),
        failed_paths: outcome.summary.failed_paths.clone(),
        failed_paths_truncated: outcome.summary.failed_paths_truncated,
        failed_paths_raw: outcome.summary.failed_paths_raw.clone(),
        failed_paths_unread: outcome.summary.failed_paths_unread.clone(),
        failed_paths_kind: outcome.summary.failed_paths_kind.clone(),
        left_in_place: outcome.summary.left_in_place.clone(),
        left_in_place_truncated: outcome.summary.left_in_place_truncated,
        left_in_place_raw: outcome.summary.left_in_place_raw.clone(),
        removed_incomplete: outcome.summary.removed_incomplete.clone(),
        removed_incomplete_truncated: outcome.summary.removed_incomplete_truncated,
        removed_incomplete_raw: outcome.summary.removed_incomplete_raw.clone(),
        clashes: crate::remote::transfer::sink::clashes_from_wire(&outcome.summary.clashes),
        clashes_truncated: outcome.summary.clashes_truncated,
        // TRANSFER_RULINGS T2 (a later retry): what stood at each failed
        // entry's place as the session ended.
        failed_paths_place: outcome.summary.failed_paths_place.clone(),
        unseen_clash: outcome.unseen_clash.clone(),
        // pfc-6: destination-local, so it comes off the outcome rather
        // than the wire summary the carriers exchange.
        files_repaired: outcome.files_repaired,
        source_ticket,
        // TREE_FIDELITY D9 (slice 4): what the source did not carry.
        not_carried,
        not_carried_named: crate::not_carried::named_from_wire(&outcome.summary.not_carried_named),
        not_carried_named_truncated: outcome.summary.not_carried_named_truncated,
        selection: selected.map(|selected| {
            let (skipped, skipped_named) = selected.skips.take();
            SelectionRun {
                entries: selected.entries.len() as u64,
                skipped,
                skipped_named,
            }
        }),
    };

    record_local_history(&summary, &options, dst_root, checker_pool.settled_limit());

    Ok(summary)
}

/// Perf-history row for a local session run (D3 in the slice doc:
/// `blit profile` keeps its local data feed; the predictor retired
/// with ph-3 in favour of the settled-dial seed store, so the whole
/// wall time lands in `transfer_duration_ms`).
///
/// `settled_checkers` is the comparison concurrency the checker dial
/// actually settled on (`None` while probing or pinned); alongside the
/// record it teaches the ph-3 seed store, gated inside
/// [`crate::seed_store`] on min-samples and never from a dry-run or
/// measurement lane.
fn record_local_history(
    summary: &LocalMirrorSummary,
    options: &LocalMirrorOptions,
    dest_root: &Path,
    settled_checkers: Option<usize>,
) {
    if !options.perf_history {
        return;
    }
    let record = build_local_record(summary, options, dest_root);
    if let Err(err) = crate::perf_history::append_local_record(&record) {
        if options.verbose {
            // Through the log facade so a live progress row can route it
            // above the row instead of being scrolled away by it.
            log::warn!("failed to update performance history: {err:?}");
        }
    }
    // ph-3: persist the settled dials beside the record, keyed exactly
    // like the record's route, so seed rows and history rows can be
    // cross-read during diagnosis.
    if record.run_kind == crate::perf_history::RunKind::Real {
        let route = crate::perf_history::RouteTag {
            topology: record.topology,
            local_role: record.local_role,
            initiator: record.initiator,
            peer_key: record.peer_key.clone(),
        };
        crate::seed_store::record_settled_user(
            &route,
            crate::seed_store::SettledDials {
                checkers: settled_checkers.map(|n| n as u32),
                workers: None,
            },
            summary.scanned_files,
            summary.scanned_bytes,
        );
    }
}

/// Construct the local session's [`PerformanceRecord`] without
/// touching disk — split from the writer so the record-shape contract
/// (R44-F1's "train and query on the same feature vector" invariant,
/// carried forward as "record scanned features") stays unit-testable,
/// the same rationale the engine's `build_performance_record` had.
///
/// `dest_root` is threaded in from [`run_local_session`] (the only
/// caller, and the one place that holds both roots) purely to key the
/// v3 route: neither `LocalMirrorSummary` nor `LocalMirrorOptions`
/// carries where the bytes landed.
fn build_local_record(
    summary: &LocalMirrorSummary,
    options: &LocalMirrorOptions,
    dest_root: &Path,
) -> crate::perf_history::PerformanceRecord {
    use crate::perf_history::{
        Initiator, LocalRole, OptionSnapshot, PerformanceRecord, RouteTag, Topology, TransferMode,
    };
    let snapshot = OptionSnapshot {
        dry_run: options.dry_run,
        // The engine-era option axes retired at otp-11b; the persisted
        // snapshot schema keeps the fields — record the historical
        // defaults (the only values production ever produced).
        preserve_symlinks: true,
        include_symlinks: true,
        skip_unchanged: true,
        checksum: options.checksum,
        compare_mode: options
            .compare_mode
            .resolve_compare_snapshot(options.checksum),
        workers: options.workers,
    };
    let mode = if options.mirror {
        TransferMode::Mirror
    } else {
        TransferMode::Copy
    };
    // `--null` runs keep the old `null_sink` tag: RunKind derivation
    // keys on it (perf_history.rs), and a `"session"` tag would
    // classify diagnostics runs as Real and contaminate profiling
    // (review otp-11a F9).
    let fast_path = if options.null_sink {
        "null_sink"
    } else {
        "session"
    };
    let mut record = PerformanceRecord::new(
        mode,
        None,
        None,
        summary.scanned_files,
        summary.scanned_bytes,
        snapshot,
        Some(fast_path.to_string()),
        0,
        summary.duration.as_millis(),
        0,
        0,
    )
    // v3 (ph-1): both ends are this machine, so the process owns the
    // SOURCE role by the `LocalRole` convention, and the destination
    // root is the whole peer identity — there is no host to name.
    .with_route(RouteTag {
        topology: Topology::Local,
        local_role: LocalRole::Source,
        initiator: Initiator::Cli,
        peer_key: Some(dest_root.display().to_string()),
    });
    record.tar_shard_tasks = summary.tar_shard_tasks as u32;
    record.tar_shard_files = summary.tar_shard_files as u32;
    record.tar_shard_bytes = summary.tar_shard_bytes;
    record.large_tasks = summary.large_tasks as u32;
    record.large_bytes = summary.large_bytes;
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generated::{ComparisonMode, TransferSummary};
    use crate::transfer_session::DestinationOutcome;

    /// Delegates scan/prepare/open to a real fs source but REMOVES one
    /// file from disk the moment its header has been scanned — before
    /// the diff plans it — the deterministic stand-in for a file
    /// vanishing between a CLEAN scan and the apply (a mode-000 fixture
    /// is caught at scan time instead). ssc-4 (D3, D-2026-09-28-4): with
    /// the availability pre-check retired, that file is the packer's /
    /// sink's per-file failure and the run completes; a restored
    /// pre-check would silently drop it from the plan instead.
    struct VanishingSource {
        inner: Arc<dyn TransferSource>,
        vanish: String,
    }

    #[async_trait]
    impl TransferSource for VanishingSource {
        fn scan(
            &self,
            filter: Option<FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(64);
            let vanish = self.vanish.clone();
            let root = self.inner.root().to_path_buf();
            let task = tokio::spawn(async move {
                while let Some(header) = inner_rx.recv().await {
                    let gone = header.relative_path == vanish;
                    if tx.send(header).await.is_err() {
                        break;
                    }
                    if gone {
                        std::fs::remove_file(root.join(&vanish))
                            .expect("remove the vanishing file");
                    }
                }
            });
            scan.add_auxiliary(task);
            (rx, scan)
        }

        async fn prepare_payload(
            &self,
            payload: TransferPayload,
        ) -> eyre::Result<crate::remote::transfer::payload::PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// ssc-2 on the LOCAL route: a shard member that grew between the
    /// scan and the pack is the sink's own recorded failure; its
    /// shard-mates extract, the run completes with `files_failed` 1.
    /// Pre-ssc-2 the packer streamed the grown member to EOF under its
    /// stale header size and the extractor died on the overflow
    /// (`tar shard entry: numeric field was not a number …`).
    struct ShardGrowSource {
        inner: Arc<dyn TransferSource>,
        grow: String,
        applied: StdMutex<bool>,
    }

    #[async_trait::async_trait]
    impl TransferSource for ShardGrowSource {
        fn scan(
            &self,
            filter: Option<FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(
            &self,
            payload: TransferPayload,
        ) -> eyre::Result<crate::remote::transfer::payload::PreparedPayload> {
            {
                let mut applied = self.applied.lock().expect("applied lock");
                if !*applied {
                    use std::io::Write;
                    let mut f = std::fs::OpenOptions::new()
                        .append(true)
                        .open(self.inner.root().join(&self.grow))
                        .expect("open for append");
                    f.write_all(&[0xAB; 1000]).expect("grow");
                    *applied = true;
                }
            }
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// checker-dial-cheap-checks: the local carrier's comparison resolves
    /// each entry's place through its sink's containment cache, as the
    /// wire's does — a run with nothing to do, whose writers write nothing,
    /// proves the destination's tree of real directories by the walk of its
    /// root (once for each checker that meets it unproven at once), beside
    /// the root's own entry's. Walking each place alone, the cache was never
    /// asked.
    #[tokio::test]
    async fn the_local_comparison_resolves_through_the_sinks_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        for at in 0..30 {
            for root in [&src_root, &dst_root] {
                std::fs::create_dir_all(root.join(format!("d{at:02}"))).expect("mkdir");
                std::fs::write(root.join(format!("d{at:02}/f")), b"same").expect("write");
            }
        }
        // Converged: every file of the source's size and second.
        let stamp = crate::wire_metadata::system_time_of(1_700_000_000);
        for at in 0..30 {
            for root in [&src_root, &dst_root] {
                std::fs::set_times(
                    root.join(format!("d{at:02}/f")),
                    std::fs::FileTimes::new().set_modified(stamp),
                )
                .expect("time");
            }
        }
        let sink = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_root.clone(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink: Arc::clone(&sink) as Arc<dyn TransferSink>,
            prepare_source: Arc::new(FsTransferSource::new(src_root.clone())),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(4).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            ..Default::default()
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments::default(),
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments::default(),
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result) = tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        );
        let summary = source_result.expect("source completes");
        dest_result.expect("destination completes");
        assert_eq!(summary.files_transferred, 0, "nothing to do: {summary:?}");
        // The root's proof, once for each of the 4 checkers that meets it
        // unproven at once, and the root's own entry, which always takes its
        // walk.
        let walks = sink.containment_walks();
        assert!(
            (1..=4 + 1).contains(&walks),
            "the comparison asked the sink's cache, which walked the root once for each \
             checker at most: {walks}"
        );
    }

    #[tokio::test]
    async fn local_shard_member_that_grew_is_reported_and_its_mates_land() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(src_root.join("sub")).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("a.txt"), vec![1u8; 4096]).expect("write");
        std::fs::write(src_root.join("wal.txt"), vec![2u8; 4096]).expect("write");
        std::fs::write(src_root.join("sub/c.txt"), vec![3u8; 4096]).expect("write");

        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            ..Default::default()
        };
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let fs_source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_root.clone(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink,
            prepare_source: Arc::new(ShardGrowSource {
                inner: fs_source,
                grow: "wal.txt".to_string(),
                applied: StdMutex::new(false),
            }),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                progress: None,
                unreadable: Some(Arc::clone(&unreadable)),
                trace_data_plane: false,
                session_phase_trace: Default::default(),
                lifecycle_trace: Default::default(),
                small_file_probe: SmallFileProbe::disabled(),
                on_terminal_summary: None,
                stream_seed: None,
                settled_streams_out: None,
                #[cfg(test)]
                dial_test_samples: None,
                #[cfg(test)]
                dial_terminal_test_gate: None,
                #[cfg(test)]
                dial_proposal_test_gate: None,
                #[cfg(test)]
                dial_membership_test_gate: None,
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                small_file_probe: SmallFileProbe::disabled(),
                ..Default::default()
            },
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, dest_result): (
            eyre::Result<TransferSummary>,
            eyre::Result<DestinationOutcome>,
        ) = tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        );
        let summary = source_result.expect("source completes");
        let dest = dest_result.expect("a drifted shard member never ends the local run");
        assert_eq!(summary, dest.summary);
        assert_eq!(summary.files_failed, 1, "the grown member is reported");
        assert_eq!(summary.files_transferred, 2, "its shard-mates land");
        assert_eq!(summary.failures[0].relative_path, "wal.txt");
        assert!(
            summary.failures[0]
                .reason
                .starts_with("source: changed size during transfer"),
            "{}",
            summary.failures[0].reason
        );
        assert_eq!(
            std::fs::read(dst_root.join("a.txt")).unwrap(),
            vec![1u8; 4096]
        );
        assert_eq!(
            std::fs::read(dst_root.join("sub/c.txt")).unwrap(),
            vec![3u8; 4096]
        );
        assert!(
            !dst_root.join("wal.txt").exists(),
            "nothing of the grown member lands"
        );
    }

    /// ssc-4 A8 (D3, D-2026-09-28-4) — flipped from R46-F2's
    /// `mirror_refuses_when_availability_drops_after_clean_scan`: a source
    /// entry that vanishes AFTER a clean scan is that file's failure
    /// (`files_failed` 1, the `source:` reason, exit-2 material), the
    /// mirror COMPLETES and still deletes the extraneous entry. The file
    /// was enumerated, so its destination counterpart is never
    /// extraneous and its unopenability cannot make a deletion unsafe.
    /// (Timing at the CLI level cannot be made deterministic — the
    /// window is between enumeration and apply inside one process — so
    /// A8 is pinned here at the session level.)
    #[tokio::test]
    async fn mirror_completes_and_reports_a_file_that_vanished_after_a_clean_scan() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("ok.txt"), b"fine").expect("write");
        std::fs::write(src_root.join("gone.txt"), b"vanishes").expect("write");
        std::fs::write(dst_root.join("extraneous.txt"), b"would die").expect("write");

        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            mirror_enabled: true,
            mirror_kind: MirrorMode::All as i32,
            ..Default::default()
        };
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let fs_source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        // The same wrapper scans AND prepares, as the production local
        // route uses one source for both.
        let vanishing: Arc<dyn TransferSource> = Arc::new(VanishingSource {
            inner: fs_source,
            vanish: "gone.txt".to_string(),
        });
        let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_root.clone(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink,
            prepare_source: Arc::clone(&vanishing),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                progress: None,
                unreadable: Some(Arc::clone(&unreadable)),
                trace_data_plane: false,
                session_phase_trace: Default::default(),
                lifecycle_trace: Default::default(),
                small_file_probe: SmallFileProbe::disabled(),
                on_terminal_summary: None,
                stream_seed: None,
                settled_streams_out: None,
                #[cfg(test)]
                dial_test_samples: None,
                #[cfg(test)]
                dial_terminal_test_gate: None,
                #[cfg(test)]
                dial_proposal_test_gate: None,
                #[cfg(test)]
                dial_membership_test_gate: None,
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                small_file_probe: SmallFileProbe::disabled(),
                ..Default::default()
            },
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> = Arc::clone(&vanishing);
        let (_, dest_result): (
            eyre::Result<TransferSummary>,
            eyre::Result<DestinationOutcome>,
        ) = tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        );

        let dest = dest_result.expect("a vanished source file never ends the local mirror");
        assert_eq!(
            dest.summary.files_failed, 1,
            "the vanished file is reported"
        );
        assert_eq!(dest.summary.failures[0].relative_path, "gone.txt");
        assert!(
            // On Windows the source reads the file's attributes before
            // opening it (Windows-metadata hydration), so a vanished file
            // is reported at that step; elsewhere the open is first.
            {
                let reason = &dest.summary.failures[0].reason;
                reason.starts_with("source: cannot open:")
                    || (cfg!(windows) && reason.starts_with("source: cannot read metadata:"))
            },
            "{}",
            dest.summary.failures[0].reason
        );
        assert_eq!(dest.summary.files_transferred, 1, "ok.txt lands");
        assert_eq!(std::fs::read(dst_root.join("ok.txt")).unwrap(), b"fine");
        assert!(!dst_root.join("gone.txt").exists());
        assert!(
            !dst_root.join("extraneous.txt").exists(),
            "the mirror completes and deletes the extraneous entry"
        );
    }

    /// cr-ssc1-1 (A19) on the local route: the vanished source FILE's
    /// destination counterpart is a populated DIRECTORY; the mirror
    /// completes, reports the file, deletes the unrelated extraneous
    /// entry, and leaves that directory and everything under it alone.
    #[tokio::test]
    async fn mirror_shields_the_destination_subtree_of_a_vanished_source_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        // Source: `node` is a FILE that vanishes after the scan; at the
        // destination `node/` is a populated DIRECTORY (cr-ssc1-1, A19).
        std::fs::write(src_root.join("ok.txt"), b"fine").expect("write");
        std::fs::write(src_root.join("node"), b"vanishes").expect("write");
        std::fs::create_dir_all(dst_root.join("node/deeper")).expect("mkdir node");
        std::fs::write(dst_root.join("node/keep.txt"), b"precious").expect("write");
        std::fs::write(dst_root.join("node/deeper/also.txt"), b"precious too").expect("write");
        std::fs::write(dst_root.join("extraneous.txt"), b"would die").expect("write");

        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            mirror_enabled: true,
            mirror_kind: MirrorMode::All as i32,
            ..Default::default()
        };
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let fs_source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        // The same wrapper scans AND prepares, as the production local
        // route uses one source for both.
        let vanishing: Arc<dyn TransferSource> = Arc::new(VanishingSource {
            inner: fs_source,
            vanish: "node".to_string(),
        });
        let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_root.clone(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink,
            prepare_source: Arc::clone(&vanishing),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                progress: None,
                unreadable: Some(Arc::clone(&unreadable)),
                trace_data_plane: false,
                session_phase_trace: Default::default(),
                lifecycle_trace: Default::default(),
                small_file_probe: SmallFileProbe::disabled(),
                on_terminal_summary: None,
                stream_seed: None,
                settled_streams_out: None,
                #[cfg(test)]
                dial_test_samples: None,
                #[cfg(test)]
                dial_terminal_test_gate: None,
                #[cfg(test)]
                dial_proposal_test_gate: None,
                #[cfg(test)]
                dial_membership_test_gate: None,
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                small_file_probe: SmallFileProbe::disabled(),
                ..Default::default()
            },
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> = Arc::clone(&vanishing);
        let (_, dest_result): (
            eyre::Result<TransferSummary>,
            eyre::Result<DestinationOutcome>,
        ) = tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
        );

        let dest = dest_result.expect("a vanished source file never ends the local mirror");
        assert_eq!(
            dest.summary.files_failed, 1,
            "the vanished file is reported"
        );
        assert_eq!(dest.summary.failures[0].relative_path, "node");
        assert!(
            // On Windows the source reads the file's attributes before
            // opening it (Windows-metadata hydration), so a vanished file
            // is reported at that step; elsewhere the open is first.
            {
                let reason = &dest.summary.failures[0].reason;
                reason.starts_with("source: cannot open:")
                    || (cfg!(windows) && reason.starts_with("source: cannot read metadata:"))
            },
            "{}",
            dest.summary.failures[0].reason
        );
        assert_eq!(dest.summary.files_transferred, 1, "ok.txt lands");
        assert_eq!(std::fs::read(dst_root.join("ok.txt")).unwrap(), b"fine");
        assert!(
            !dst_root.join("extraneous.txt").exists(),
            "the unrelated extraneous entry still goes"
        );
        assert_eq!(
            std::fs::read(dst_root.join("node/keep.txt")).unwrap(),
            b"precious",
            "the vanished file's destination subtree is shielded from the delete pass"
        );
        assert_eq!(
            std::fs::read(dst_root.join("node/deeper/also.txt")).unwrap(),
            b"precious too",
            "every descendant is shielded"
        );
        assert_eq!(
            dest.summary.entries_deleted, 1,
            "exactly extraneous.txt went"
        );
    }

    /// A source wrapper that makes one file unopenable (mode 000) the
    /// first time a payload is prepared — a file the sink itself opens
    /// (a single-file payload) that fails at the source side.
    #[cfg(unix)]
    struct LockingSource {
        inner: Arc<dyn TransferSource>,
        lock: String,
        applied: StdMutex<bool>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl TransferSource for LockingSource {
        fn scan(
            &self,
            filter: Option<FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(
            &self,
            payload: TransferPayload,
        ) -> eyre::Result<crate::remote::transfer::payload::PreparedPayload> {
            {
                use std::os::unix::fs::PermissionsExt;
                let mut applied = self.applied.lock().expect("applied lock");
                if !*applied {
                    std::fs::set_permissions(
                        self.inner.root().join(&self.lock),
                        std::fs::Permissions::from_mode(0o0),
                    )
                    .expect("lock the file");
                    *applied = true;
                }
            }
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// Drive one local mirror session src→dst with `prepare_source`.
    async fn run_local_mirror(
        src_root: &Path,
        dst_root: &Path,
        prepare_source: Arc<dyn TransferSource>,
    ) -> (
        eyre::Result<TransferSummary>,
        eyre::Result<DestinationOutcome>,
    ) {
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            mirror_enabled: true,
            mirror_kind: MirrorMode::All as i32,
            ..Default::default()
        };
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.to_path_buf(),
            dst_root.to_path_buf(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.to_path_buf(),
            sink,
            prepare_source,
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                progress: None,
                unreadable: Some(Arc::clone(&unreadable)),
                trace_data_plane: false,
                session_phase_trace: Default::default(),
                lifecycle_trace: Default::default(),
                small_file_probe: SmallFileProbe::disabled(),
                on_terminal_summary: None,
                stream_seed: None,
                settled_streams_out: None,
                #[cfg(test)]
                dial_test_samples: None,
                #[cfg(test)]
                dial_terminal_test_gate: None,
                #[cfg(test)]
                dial_proposal_test_gate: None,
                #[cfg(test)]
                dial_membership_test_gate: None,
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                small_file_probe: SmallFileProbe::disabled(),
                ..Default::default()
            },
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.to_path_buf()));
        tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(
                dest_cfg,
                b,
                DestinationTarget::Fixed(dst_root.to_path_buf())
            ),
        )
    }

    /// ssc-4 A3 (local route): a single-file payload whose source the sink
    /// cannot open is that file's failure with the `source:` prefix; the
    /// mirror completes and the rest lands.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_single_file_that_cannot_be_opened_is_reported_with_the_source_prefix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        // Above the shard threshold: the sink itself opens these.
        std::fs::write(src_root.join("big_ok.bin"), vec![7u8; 2 * 1024 * 1024]).expect("write");
        std::fs::write(src_root.join("big_locked.bin"), vec![9u8; 2 * 1024 * 1024]).expect("write");
        let fs_source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        let (_, dest_result) = run_local_mirror(
            &src_root,
            &dst_root,
            Arc::new(LockingSource {
                inner: fs_source,
                lock: "big_locked.bin".to_string(),
                applied: StdMutex::new(false),
            }),
        )
        .await;
        let dest = dest_result.expect("an unopenable source file never ends the local run");
        if dest.summary.files_failed == 0 {
            eprintln!("running as a user that ignores mode 000; skipping");
            return;
        }
        assert_eq!(dest.summary.files_failed, 1);
        assert_eq!(dest.summary.failures[0].relative_path, "big_locked.bin");
        assert!(
            dest.summary.failures[0]
                .reason
                .starts_with("source: cannot open:"),
            "{}",
            dest.summary.failures[0].reason
        );
        assert_eq!(dest.summary.files_transferred, 1);
        assert!(dst_root.join("big_ok.bin").exists());
        assert!(!dst_root.join("big_locked.bin").exists());
    }

    /// ssc-4 A11 (local route, D-E): a file whose Windows-metadata
    /// hydration fails at preparation is a per-file skip — for a shard
    /// member AND a single-file payload — never a pipeline failure. The
    /// hydrator seam stands in for the Windows read that fails for a
    /// vanished / denied / drifted named stream.
    #[tokio::test]
    async fn local_hydration_failure_is_a_per_file_skip_on_shards_and_single_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("small_ok.txt"), vec![1u8; 4096]).expect("write");
        std::fs::write(src_root.join("small_meta.txt"), vec![2u8; 4096]).expect("write");
        std::fs::write(src_root.join("big_ok.bin"), vec![7u8; 2 * 1024 * 1024]).expect("write");
        std::fs::write(src_root.join("big_meta.bin"), vec![9u8; 2 * 1024 * 1024]).expect("write");
        let failing: crate::remote::transfer::payload::Hydrator =
            Arc::new(|path: &Path, _header: &mut FileHeader| {
                if path.ends_with("small_meta.txt") || path.ends_with("big_meta.bin") {
                    eyre::bail!(
                        "reading Windows named stream \"meta\": Access is denied. (os error 5)"
                    )
                }
                Ok(())
            });
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.clone()).with_hydrator(failing));
        let (_, dest_result) = run_local_mirror(&src_root, &dst_root, source).await;
        let dest = dest_result.expect("a hydration failure never ends the local run");
        assert_eq!(dest.summary.files_failed, 2, "{:?}", dest.summary.failures);
        assert_eq!(dest.summary.files_transferred, 2);
        let mut failed: Vec<(String, String)> = dest
            .summary
            .failures
            .iter()
            .map(|f| (f.relative_path.clone(), f.reason.clone()))
            .collect();
        failed.sort();
        assert_eq!(failed[0].0, "big_meta.bin");
        assert_eq!(failed[1].0, "small_meta.txt");
        for (_, reason) in &failed {
            assert!(
                reason.starts_with("source: cannot read metadata:"),
                "{reason}"
            );
        }
        assert!(dst_root.join("small_ok.txt").exists());
        assert!(dst_root.join("big_ok.bin").exists());
        assert!(!dst_root.join("small_meta.txt").exists());
        assert!(!dst_root.join("big_meta.bin").exists());
    }

    /// Wraps a real sink, holds each `write_payload` open for a fixed delay,
    /// and records the PEAK number of simultaneously in-flight calls.
    ///
    /// ls-4 (r10 `ls4-guard`): the only observer that can distinguish "the
    /// pipeline is configured for 8 workers" from "the pipeline ran 8
    /// workers". The first ls-4 guard asserted configuration plus tree
    /// equality, and the reviewer forced the production wiring back to one
    /// worker with every test staying green — a single worker produces the
    /// same correct tree, just slower.
    struct ConcurrencyProbeSink {
        inner: Arc<dyn TransferSink>,
        delay: std::time::Duration,
        in_flight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl TransferSink for ConcurrencyProbeSink {
        async fn write_payload(
            &self,
            payload: crate::remote::transfer::payload::PreparedPayload,
        ) -> eyre::Result<SinkOutcome> {
            use std::sync::atomic::Ordering;
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            // Long enough that overlap is unavoidable when workers exist,
            // and impossible when they do not.
            tokio::time::sleep(self.delay).await;
            let out = self.inner.write_payload(payload).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            out
        }

        async fn begin_record<'a>(
            &'a self,
            header: &FileHeader,
        ) -> eyre::Result<Box<dyn crate::remote::transfer::sink::RecordWriter + 'a>> {
            self.inner.begin_record(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// ls-4, the guard that observes EXECUTION: driven through
    /// `run_local_session` — the public entry every CLI copy takes — with an
    /// injected probe sink, this asserts more than one payload was in flight
    /// at once. Forcing the `sink_workers` wiring back to `1` reds it, which
    /// is precisely the mutation the r10 reviewer showed the configuration
    /// assertions could not see.
    #[tokio::test]
    async fn a_normal_session_holds_multiple_payloads_in_flight() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        // Each file exceeds the tar-shard threshold so it plans as its own
        // `File` payload; enough of them that overlap is not a coin flip.
        let body = vec![b'p'; 1024 * 1024 + 1];
        for index in 0..12 {
            std::fs::write(src_root.join(format!("big{index}.bin")), &body).expect("write");
        }

        let probe = Arc::new(ConcurrencyProbeSink {
            inner: Arc::new(FsTransferSink::new(
                src_root.clone(),
                dst_root.clone(),
                FsSinkConfig::default(),
            )),
            delay: std::time::Duration::from_millis(40),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
        });

        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                sink_override: Some(SinkOverride(Arc::clone(&probe) as Arc<dyn TransferSink>)),
                ..Default::default()
            },
        )
        .await
        .expect("session");
        assert_eq!(summary.copied_files, 12, "the probe must not drop work");

        let peak = probe.peak.load(Ordering::SeqCst);
        assert!(
            peak > 1,
            "peak in-flight payloads was {peak}; the apply pipeline executed \
             sequentially, whatever its configuration says"
        );
    }

    /// ls-5 guard: a converged mirror ANSWERS from directory sweeps. The
    /// tree comparison cannot see this — a per-file-stat session produces
    /// the identical tree, just slower — so the test holds the very cache
    /// the session uses (`dir_stat_probe`, the cr-ls1-9 injection lesson)
    /// and asserts every resolution came from it. Reverting the
    /// `resolve_destination_target` wiring back to `std::fs::metadata`
    /// zeroes the hit counter and reds this.
    #[tokio::test]
    async fn a_converged_mirror_answers_from_directory_sweeps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        for dir in ["alpha", "beta", "gamma"] {
            std::fs::create_dir_all(src_root.join(dir)).expect("mkdir");
            for file in 0..3 {
                std::fs::write(src_root.join(dir).join(format!("f{file}.txt")), b"stable")
                    .expect("write");
            }
        }
        run_local_session(&src_root, &dst_root, LocalMirrorOptions::default())
            .await
            .expect("seed session");

        let cache = Arc::new(super::super::dir_stat::DirStatCache::default());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                dir_stat_probe: Some(Arc::clone(&cache)),
                ..Default::default()
            },
        )
        .await
        .expect("converged session");
        assert_eq!(summary.copied_files, 0, "the tree was already converged");
        assert_eq!(
            cache.fallbacks(),
            0,
            "a converged tree of plain files needs no authoritative per-file stat"
        );
        assert!(cache.sweeps() >= 3, "one sweep per destination directory");
        // TREE_FIDELITY slice 3: nine files and the three directories they
        // are in (the root is looked at by its own path, not swept).
        assert_eq!(
            cache.hits(),
            12,
            "every manifest entry must resolve from the sweep cache; zero hits \
             means the session went back to per-file stats"
        );
    }

    /// ls-5 guard for the trusted-absent arm: a fresh copy into a
    /// destination that does not exist yet answers from the sweep's
    /// NotFound rather than stat-ing every child. Reverting AbsentDir to
    /// Unsweepable zeroes the hit counter and reds this.
    ///
    /// cr-ls5-2 narrowed what this can assert: the first transfer verdict
    /// marks the session as writing, so absences judged AFTER it fall back
    /// by design and the old `fallbacks() == 0` contract is no longer the
    /// right one for any session that copies anything. The spirit survives
    /// deterministically in the hit: a verdict requires a lookup, so the
    /// session's FIRST lookup cannot be preceded by any mark, and it is the
    /// absent directory's sweep that answers it.
    #[tokio::test]
    async fn a_fresh_copy_trusts_the_sweeps_absent_answer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(src_root.join("nested")).expect("mkdir");
        for file in 0..4 {
            std::fs::write(src_root.join("nested").join(format!("f{file}.txt")), b"new")
                .expect("write");
        }

        let cache = Arc::new(super::super::dir_stat::DirStatCache::default());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                dir_stat_probe: Some(Arc::clone(&cache)),
                ..Default::default()
            },
        )
        .await
        .expect("fresh session");
        assert_eq!(summary.copied_files, 4);
        assert!(
            cache.hits() >= 1,
            "an absent destination directory is a trusted absent until this \
             session writes into it, never a per-file stat storm from the \
             first entry on"
        );
    }

    /// cr-ls5-2 guard: a snapshot may not outlive this session's own
    /// writes. The manifest is diffed in `DEST_DIFF_CHUNK` (128) chunks and
    /// chunk N's payloads land while chunk N+1 is being diffed, so the 129th
    /// and 130th entries are judged against a directory the session has
    /// already written 128 files into. Their absence answers must come from
    /// the authoritative stat — the pre-write listing cannot see a freshly
    /// written file, nor the 8.3 alias or case variant it is reachable under.
    ///
    /// Deterministic in both directions: chunk 2 has exactly two entries and
    /// both are judged after the session has announced writes, and with the
    /// mark removed a fresh absent-directory copy takes ZERO fallbacks, so
    /// this reds.
    #[tokio::test]
    async fn a_later_chunk_stops_trusting_absence_once_the_session_has_written() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir");
        // 130 > 128: forces a second diff chunk, whose verdicts are reached
        // strictly after the first chunk's were recorded.
        for file in 0..130 {
            std::fs::write(src_root.join(format!("f{file:03}.txt")), b"new").expect("write");
        }

        let cache = Arc::new(super::super::dir_stat::DirStatCache::default());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                dir_stat_probe: Some(Arc::clone(&cache)),
                ..Default::default()
            },
        )
        .await
        .expect("fresh session");
        assert_eq!(summary.copied_files, 130, "every source file must land");
        assert!(
            cache.fallbacks() >= 2,
            "entries judged after the session wrote into their destination \
             directory must be resolved by the authoritative stat; got {} \
             fallbacks",
            cache.fallbacks()
        );
    }

    /// ls-5 trust boundary: a destination name that differs from the
    /// manifest's only by case must NEVER be judged absent from the sweep
    /// alone. On this case-sensitive filesystem the authoritative fallback
    /// stat misses and the file copies; trusting the sweep's absent would
    /// also copy — so the FALLBACK COUNTER is the assertion that matters,
    /// and the case-insensitive half of the argument (where trusting
    /// absent means a permanent re-copy loop, or worse a false skip on a
    /// case-sensitive SMB backend) rides the same counter.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_case_folded_near_miss_is_never_trusted_as_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("readme.txt"), b"source body").expect("write src");
        std::fs::write(dst_root.join("README.txt"), b"other file").expect("write dst");

        let cache = Arc::new(super::super::dir_stat::DirStatCache::default());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                dir_stat_probe: Some(Arc::clone(&cache)),
                ..Default::default()
            },
        )
        .await
        .expect("session");
        assert_eq!(
            summary.copied_files, 1,
            "the lowercase file is genuinely absent"
        );
        assert!(
            cache.fallbacks() >= 1,
            "a folded-name near-miss must consult the authoritative stat, \
             not the sweep's absence"
        );
        assert_eq!(
            std::fs::read(dst_root.join("readme.txt")).expect("copied file"),
            b"source body"
        );
    }

    /// A sink that takes a known, large amount of time per payload. Wraps a
    /// real sink so the transfer still succeeds and the rest of the session
    /// behaves normally — only the writer is slow.
    struct SlowSink {
        inner: Arc<dyn TransferSink>,
        delay: std::time::Duration,
    }

    #[async_trait]
    impl TransferSink for SlowSink {
        async fn write_payload(
            &self,
            payload: crate::remote::transfer::payload::PreparedPayload,
        ) -> eyre::Result<SinkOutcome> {
            tokio::time::sleep(self.delay).await;
            self.inner.write_payload(payload).await
        }

        async fn begin_record<'a>(
            &'a self,
            header: &FileHeader,
        ) -> eyre::Result<Box<dyn crate::remote::transfer::sink::RecordWriter + 'a>> {
            self.inner.begin_record(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-ls1-1: a sink slower than the planner must show up as
    /// APPLY_BACKPRESSURE, not vanish.
    ///
    /// This is the guard the first cut of ls-1 lacked. With the queue await
    /// untimed, this exact shape — writer slower than reader — put its cost
    /// in no phase at all, which is the misattribution the whole slice
    /// exists to prevent. The payload queue holds `DEFAULT_PAYLOAD_PREFETCH`
    /// entries, so with more files than that and a real per-payload delay,
    /// the diff loop MUST block on the queue.
    #[tokio::test]
    async fn a_slow_sink_is_attributed_to_apply_backpressure() {
        use super::super::phase_probe::LocalPhaseReport;

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        // Each file is >= 1 MiB so it plans as its own `File` payload rather
        // than being amortised into a tar shard, and there are several times
        // `DEFAULT_PAYLOAD_PREFETCH` of them — otherwise every payload fits
        // in the queue, the diff loop never blocks, and the slow sink shows
        // up as tail drain instead. That was the original defect's blind
        // spot, so the fixture has to be past the queue depth to test it.
        const FILES: usize = DEFAULT_PAYLOAD_PREFETCH * 4;
        let body = vec![b'z'; 1024 * 1024 + 1];
        for index in 0..FILES {
            std::fs::write(src_root.join(format!("big{index}.bin")), &body).expect("write");
        }

        let delay = std::time::Duration::from_millis(40);
        let reports: Arc<StdMutex<Vec<LocalPhaseReport>>> = Arc::default();
        let seen = Arc::clone(&reports);
        let probe = LocalPhaseProbe::capture("cr-ls1-1", move |report| {
            seen.lock().expect("sink poisoned").push(report);
        });

        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                phase_probe: probe.clone(),
                ..Default::default()
            },
        )
        .await
        .expect("session");
        assert_eq!(summary.copied_files, FILES);

        // The session above uses the real sink; the point of the fixture is
        // the ASSERTION SHAPE, so re-run the same tree through a slow sink
        // at the LocalApply seam where a custom sink can be injected.
        let dst_slow = tmp.path().join("dst-slow");
        std::fs::create_dir_all(&dst_slow).expect("mkdir dst-slow");
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            Arc::default();
        let real: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_slow.clone(),
            FsSinkConfig::default(),
        ));
        let slow_reports: Arc<StdMutex<Vec<LocalPhaseReport>>> = Arc::default();
        let slow_seen = Arc::clone(&slow_reports);
        let slow_probe = LocalPhaseProbe::capture("cr-ls1-1-slow", move |report| {
            slow_seen.lock().expect("sink poisoned").push(report);
        });
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink: Arc::new(SlowSink { inner: real, delay }),
            prepare_source: Arc::new(FsTransferSource::new(src_root.clone())),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: slow_probe.clone(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            ..Default::default()
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                progress: None,
                unreadable: Some(Arc::clone(&unreadable)),
                trace_data_plane: false,
                session_phase_trace: Default::default(),
                lifecycle_trace: Default::default(),
                small_file_probe: SmallFileProbe::disabled(),
                on_terminal_summary: None,
                stream_seed: None,
                settled_streams_out: None,
                #[cfg(test)]
                dial_test_samples: None,
                #[cfg(test)]
                dial_terminal_test_gate: None,
                #[cfg(test)]
                dial_proposal_test_gate: None,
                #[cfg(test)]
                dial_membership_test_gate: None,
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments {
                small_file_probe: SmallFileProbe::disabled(),
                ..Default::default()
            },
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let scan_source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.clone()).with_phase_probe(slow_probe.clone()));
        let (_, dest_result): (
            eyre::Result<TransferSummary>,
            eyre::Result<DestinationOutcome>,
        ) = tokio::join!(
            run_source(source_cfg, a, scan_source),
            run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_slow.clone())),
        );
        dest_result.expect("slow-sink session still succeeds");
        slow_probe.emit(std::time::Duration::from_secs(1), false);

        let captured = slow_reports.lock().expect("sink poisoned");
        let report = captured.first().expect("one report");
        let phase = |wanted: LocalPhase| {
            report
                .phases
                .iter()
                .find(|(candidate, _)| *candidate == wanted)
                .map(|(_, aggregate)| aggregate.clone())
                .expect("every phase is reported")
        };

        let backpressure = phase(LocalPhase::ApplyBackpressure);
        assert!(
            backpressure.samples > 0,
            "every queue push is timed — this reads 0 if the span is removed"
        );
        // The binding half. With FILES payloads at `delay` each, one sink
        // worker, and a queue only DEFAULT_PAYLOAD_PREFETCH deep, the diff
        // loop must block for roughly (FILES - depth) * delay. Assert a
        // conservative fraction of that so the guard is decisive without
        // being timing-flaky: anything at or below one delay means the queue
        // never actually backed up and the fixture stopped testing the
        // defect.
        let blocked_pushes = (FILES - DEFAULT_PAYLOAD_PREFETCH) as u64;
        let expected_floor = delay.as_nanos() as u64 * blocked_pushes / 2;
        assert!(
            backpressure.total_ns >= expected_floor,
            "a slow sink must cost measurable APPLY_BACKPRESSURE: got {} ns \
             across {} samples, expected at least {} ns",
            backpressure.total_ns,
            backpressure.samples,
            expected_floor
        );
    }

    /// A source tree with one file whose destination position is blocked
    /// by a directory — the portable way to fail exactly one file's write.
    /// Both files are sized past the planner's 1 MiB small-file cut so each
    /// is planned as its own single-file payload: tar-shard members are a
    /// separate containment slice, and a shard here would prove nothing
    /// about the single-file write paths.
    fn one_blocked_file_fixture(tmp: &Path) -> (PathBuf, PathBuf) {
        let src_root = tmp.join("src");
        let dst_root = tmp.join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        let body = vec![b'x'; 1_048_576 + 1];
        std::fs::write(src_root.join("ok.bin"), &body).expect("write");
        std::fs::write(src_root.join("blocked.bin"), &body).expect("write");
        std::fs::create_dir_all(dst_root.join("blocked.bin")).expect("mkdir blocker");
        (src_root, dst_root)
    }

    /// pfc-5, replacing pfc-2's interim `!mirror_enabled` refusal (which
    /// this test previously pinned): containment now applies to NON-mirror
    /// sessions too — audit-17's closure shape, a plain `copy` surviving one
    /// file the destination filesystem rejects. Q1(b) moved to the caller's
    /// source-delete gate, which reads the `files_failed` this summary
    /// carries; the session no longer guesses whether a delete follows.
    #[tokio::test]
    async fn non_mirror_session_contains_a_per_file_failure_and_reports_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src_root, dst_root) = one_blocked_file_fixture(tmp.path());

        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: false,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("one file's write failure must not fault a non-mirror session");

        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].relative_path, "blocked.bin");
        assert_eq!(
            summary.copied_files, 1,
            "the failed file is never a copied file"
        );
        assert_eq!(
            std::fs::metadata(dst_root.join("ok.bin"))
                .expect("the rest of the manifest landed")
                .len(),
            1_048_577
        );
    }

    /// Every entry under `root` — a file by its bytes, a directory as
    /// `None` — keyed by its path below `root`.
    fn tree_of(root: &Path) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
        fn walk(
            root: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<String, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(dir).expect("read a folder of the tree") {
                let path = entry.expect("an entry").path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.is_dir() {
                    out.insert(rel, None);
                    walk(root, &path, out);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).expect("read a file")));
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    /// mirror-list-deletes-unlisted: the local session entry refuses a
    /// mirror given a list of files — typed, under either delete scope,
    /// with a list of names, one that names nothing and a retry's exact
    /// paths alike, dry run or not — and nothing at either end changes. A
    /// copy given the same list still runs. Measured before the refusal:
    /// under `All`, every destination entry the list did not name deleted,
    /// and with a list naming nothing, all of them.
    #[tokio::test]
    async fn a_local_mirror_given_a_list_is_refused_and_changes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src_root, dst_root) = (tmp.path().join("src"), tmp.path().join("dst"));
        for (root, files) in [
            (&src_root, &[("a.txt", "alpha"), ("sub/c.txt", "deep")][..]),
            (
                &dst_root,
                &[
                    ("a.txt", "old"),
                    ("only.txt", "kept"),
                    ("keep/p.txt", "kept"),
                ],
            ),
        ] {
            for (rel, body) in files {
                let path = root.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            }
        }
        std::fs::create_dir_all(dst_root.join("empty")).unwrap();
        let (src_before, dst_before) = (tree_of(&src_root), tree_of(&dst_root));

        let lists: [(&str, Vec<&str>, bool); 3] = [
            ("a list of names", vec!["a.txt"], false),
            ("a list that names nothing", vec![], false),
            ("a retry's exact paths", vec!["a.txt"], true),
        ];
        for (what, names, exact) in lists {
            for delete_scope in [
                LocalMirrorDeleteScope::All,
                LocalMirrorDeleteScope::FilteredSubset,
            ] {
                for dry_run in [false, true] {
                    let mut filter = FileFilter::default();
                    filter.files_from = Some(names.iter().map(PathBuf::from).collect());
                    filter.files_from_exact = exact;
                    let options = LocalMirrorOptions {
                        mirror: true,
                        delete_scope,
                        dry_run,
                        filter,
                        perf_history: false,
                        ..LocalMirrorOptions::default()
                    };
                    let case = format!("{what}, {delete_scope:?}, dry run {dry_run}");
                    let refused = run_local_session(&src_root, &dst_root, options.clone())
                        .await
                        .expect_err(&case);
                    assert!(
                        refused
                            .downcast_ref::<super::super::MirrorListRefusal>()
                            .is_some(),
                        "{case}: refused as itself: {refused:#}"
                    );
                    // The CLI's and the TUI's chokepoint says the same.
                    let refused = crate::transfers::local::run(&src_root, &dst_root, options)
                        .await
                        .expect_err(&case);
                    assert!(
                        refused
                            .chain()
                            .any(|cause| cause.is::<super::super::MirrorListRefusal>()),
                        "{case}: {refused:#}"
                    );
                    assert_eq!(tree_of(&dst_root), dst_before, "{case}: the destination");
                    assert_eq!(tree_of(&src_root), src_before, "{case}: the source");
                }
            }
        }

        // LIST_JOBS slice 2: a copy takes no list of names — refused, typed,
        // nothing changed — and takes a retry's exact paths: the one file
        // named, nothing deleted.
        let mut names = FileFilter::default();
        names.files_from = Some([PathBuf::from("a.txt")].into_iter().collect());
        let refused = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                filter: names,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect_err("a copy of a list of names is refused");
        assert!(
            refused
                .downcast_ref::<super::super::ListLinesRefusal>()
                .is_some(),
            "{refused:#}"
        );
        assert_eq!(tree_of(&dst_root), dst_before, "the destination");
        let mut filter = FileFilter::default();
        filter.files_from = Some([PathBuf::from("a.txt")].into_iter().collect());
        filter.files_from_exact = true;
        let copied = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: false,
                filter,
                compare_mode: LocalCompareMode::Force,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("a copy of a retry's list runs");
        assert_eq!(copied.copied_files, 1);
        assert_eq!(
            std::fs::read_to_string(dst_root.join("a.txt")).unwrap(),
            "alpha"
        );
        assert!(dst_root.join("only.txt").exists() && dst_root.join("keep/p.txt").exists());
        assert!(
            !dst_root.join("sub/c.txt").exists(),
            "not listed: not copied"
        );
    }

    /// cr-rework-1: the exact left-in-place set reaches the summary past the
    /// 64-entry report cap. Seventy new files are copied with resume and
    /// every metadata tail fails, so each keeps a resume partial of a file
    /// that did not exist before — this run's own incomplete copy. The
    /// summary names all seventy (the retry loop's `--ignore-existing`
    /// override reads this set), though the report holds 64.
    /// JOB_LOGS review cr-jl4fix2-1: a failed write of a file whose name is
    /// not UTF-8 is left in place by its own bytes — the summary names it
    /// in the raw list, not the text one (Linux only: the one platform that
    /// holds such names; runs in CI).
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn a_raw_named_write_is_left_in_place_by_its_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        let body = vec![7u8; 1_048_577];
        let raw_name = std::ffi::OsStr::from_bytes(b"own\xff.bin");
        std::fs::write(src_root.join(raw_name), &body).unwrap();
        std::fs::write(src_root.join("plain.bin"), &body).unwrap();
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst_root.clone());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                resume: true,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await;
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .retain(|p| p != &dst_root);
        let summary = summary.expect("per-file failures never fault the session");
        assert_eq!(summary.files_failed, 2);
        assert_eq!(summary.left_in_place, ["plain.bin"], "text-named only");
        assert_eq!(summary.left_in_place_raw, [b"own\xff.bin".to_vec()]);
        assert!(!summary.left_in_place_truncated);
        let own = summary
            .failures
            .iter()
            .find(|failure| failure.raw_relative_path.is_some())
            .expect("the raw-named failure carries its bytes");
        assert_eq!(own.raw_relative_path.as_deref(), Some(&b"own\xff.bin"[..]));
    }

    #[tokio::test]
    async fn the_left_in_place_set_reaches_the_summary_past_the_report_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        // Past the small-file batching threshold, so each is one payload.
        let body = vec![7u8; 1_048_577];
        for i in 0..70 {
            std::fs::write(src_root.join(format!("f{i:02}.bin")), &body).unwrap();
        }
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst_root.clone());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                resume: true,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await;
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .retain(|p| p != &dst_root);
        let summary = summary.expect("per-file failures never fault the session");
        assert_eq!(summary.files_failed, 70);
        assert_eq!(summary.failures.len(), 64, "the report is capped");
        assert_eq!(
            summary.left_in_place.len(),
            70,
            "the left-in-place set is exact: {:?}",
            summary.left_in_place
        );
        assert!(!summary.left_in_place_truncated);
    }

    /// cr-rework-3: the exact removed set reaches the summary past the
    /// report cap. Seventy files copied without resume, every metadata
    /// tail failed: each target is removed, and the summary names all
    /// seventy as removed — none as left in place.
    #[tokio::test]
    async fn the_removed_set_reaches_the_summary_past_the_report_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        let body = vec![9u8; 1_048_577];
        for i in 0..70 {
            std::fs::write(src_root.join(format!("g{i:02}.bin")), &body).unwrap();
        }
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst_root.clone());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await;
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .retain(|p| p != &dst_root);
        let summary = summary.expect("per-file failures never fault the session");
        assert_eq!(summary.files_failed, 70);
        assert_eq!(summary.failures.len(), 64, "the report is capped");
        assert_eq!(
            summary.removed_incomplete.len(),
            70,
            "the removed set is exact"
        );
        assert!(!summary.removed_incomplete_truncated);
        assert!(summary.left_in_place.is_empty());
    }

    /// ci-claim-outlives-file: a run whose every write failed and was removed
    /// holds no claim on any file — each claim ends with the file it names.
    /// Kept, the run held numbers the system had given back: ext4 and XFS give
    /// each to the next file made, which failed as "the same file as" one
    /// removed before it — on CI's Linux runner (2026-11-29) 26 of the 70
    /// above, an empty file left at each name and none retried. A filesystem
    /// that never gives a number back (tmpfs, btrfs) cannot show that; the
    /// claims left behind it can, on any.
    #[tokio::test]
    async fn a_run_holds_no_claim_on_a_file_it_removed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        let body = vec![5u8; 1_048_577];
        for i in 0..8 {
            std::fs::write(src_root.join(format!("h{i}.bin")), &body).unwrap();
        }
        let claims = Arc::new(crate::claims::DestinationClaims::new());
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .push(dst_root.clone());
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                claims: Some(Arc::clone(&claims)),
                ..LocalMirrorOptions::default()
            },
        )
        .await;
        crate::remote::transfer::sink::METADATA_TAIL_FAULT_PREFIXES
            .lock()
            .unwrap()
            .retain(|p| p != &dst_root);
        let summary = summary.expect("per-file failures never fault the session");
        assert_eq!(summary.files_failed, 8);
        assert_eq!(summary.removed_incomplete.len(), 8, "every write removed");
        assert_eq!(
            claims.len(),
            0,
            "a file the run removed is still claimed: the next file given its number fails"
        );
    }

    /// The same failure in a mirror is contained the same way, and the
    /// delete phase still runs (Q1(a)): the session completes and the rest
    /// of the manifest lands.
    #[tokio::test]
    async fn mirror_contains_a_per_file_failure_and_transfers_the_rest() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src_root, dst_root) = one_blocked_file_fixture(tmp.path());

        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: true,
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("one file's write failure must not fault a mirror");

        assert_eq!(
            summary.copied_files, 1,
            "the failed file is never a copied file"
        );
        assert_eq!(
            std::fs::metadata(dst_root.join("ok.bin"))
                .expect("the rest of the manifest landed")
                .len(),
            1_048_577
        );
    }

    /// clp-1 wiring: a local session with a progress sink attached
    /// delivers BOTH roles' events onto the caller's one channel — the
    /// destination diff's transfer denominator and the apply pipeline's
    /// per-file completions and bytes. Without the wiring the session
    /// runs with `progress: None` and the caller's row has nothing to
    /// render.
    #[tokio::test]
    async fn progress_sink_receives_both_roles_events() {
        use crate::remote::transfer::{ProgressEvent, ProgressTotals};

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::write(src_root.join("a.txt"), b"first").expect("write");
        std::fs::write(src_root.join("b.txt"), b"second").expect("write");

        let (tx, mut rx) = mpsc::unbounded_channel::<ProgressEvent>();
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                progress: true,
                progress_events: Some(RemoteTransferProgress::new(tx)),
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("local session with progress attached");
        assert_eq!(summary.copied_files, 2);

        let mut totals = ProgressTotals::default();
        let mut completed: Vec<String> = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let ProgressEvent::FileComplete { path, .. } = &event {
                completed.push(path.clone());
            }
            totals.apply(&event);
        }
        assert_eq!(
            totals.manifest_files, 2,
            "the destination diff reports the files it needs"
        );
        assert_eq!(
            totals.enumerated_files, 2,
            "the source-side enumeration heartbeat reports through the same sink"
        );
        completed.sort();
        assert_eq!(
            completed,
            vec!["a.txt".to_string(), "b.txt".to_string()],
            "the apply pipeline reports each finished file"
        );
        assert_eq!(totals.files, 2);
        assert_eq!(totals.bytes, 11, "bytes ride the Payload lane only");
    }

    /// clp-2: the two phase facts the counters cannot express ride the
    /// same one lane. The diff finishing is what tells an up-to-date
    /// tree from a scan still running (both sit at zero needed files),
    /// and the delete pass is what tells a mirror's purge from the copy
    /// that preceded it. The purge signal is necessarily last: the pass
    /// runs only after every apply has joined.
    #[tokio::test]
    async fn progress_sink_receives_the_phase_signals() {
        use crate::remote::transfer::ProgressEvent;

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("a.txt"), b"first").expect("write");
        std::fs::write(dst_root.join("extraneous.txt"), b"stale").expect("write");

        let (tx, mut rx) = mpsc::unbounded_channel::<ProgressEvent>();
        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: true,
                progress: true,
                progress_events: Some(RemoteTransferProgress::new(tx)),
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("local mirror with progress attached");
        assert_eq!(summary.deleted_files, 1, "the extraneous file is purged");

        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        let count =
            |wanted: fn(&ProgressEvent) -> bool| events.iter().filter(|e| wanted(e)).count();
        assert_eq!(
            count(|e| matches!(e, ProgressEvent::DiffComplete)),
            1,
            "the destination reports its diff finishing exactly once"
        );
        assert_eq!(
            count(|e| matches!(e, ProgressEvent::DeleteBegin)),
            1,
            "the mirror-delete pass announces itself exactly once"
        );
        // The purge is the last thing the lane reports, not a stale copy
        // event: after its announcement come only its removals (jl-1b
        // names each one).
        let begin = events
            .iter()
            .position(|e| matches!(e, ProgressEvent::DeleteBegin))
            .unwrap();
        assert_eq!(
            events[begin + 1..]
                .iter()
                .map(|e| match e {
                    ProgressEvent::Deleted { path, .. } => path.as_str(),
                    other => panic!("a copy event after the purge began: {other:?}"),
                })
                .collect::<Vec<_>>(),
            ["extraneous.txt"]
        );
    }

    /// A dry run plans the delete pass without removing anything, so the
    /// row must never claim it is deleting.
    #[tokio::test]
    async fn dry_run_mirror_does_not_announce_deletion() {
        use crate::remote::transfer::ProgressEvent;

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("a.txt"), b"first").expect("write");
        std::fs::write(dst_root.join("extraneous.txt"), b"stale").expect("write");

        let (tx, mut rx) = mpsc::unbounded_channel::<ProgressEvent>();
        run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: true,
                dry_run: true,
                progress: true,
                progress_events: Some(RemoteTransferProgress::new(tx)),
                perf_history: false,
                ..LocalMirrorOptions::default()
            },
        )
        .await
        .expect("dry-run mirror with progress attached");
        assert!(
            dst_root.join("extraneous.txt").exists(),
            "a dry run deletes nothing"
        );

        let mut delete_begin = 0usize;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, ProgressEvent::DeleteBegin) {
                delete_begin += 1;
            }
        }
        assert_eq!(
            delete_begin, 0,
            "a dry run must not announce a deletion it will not perform"
        );
    }

    #[test]
    fn dest_subtree_rel_detects_nesting() {
        assert_eq!(
            dest_subtree_rel(Path::new("/a/src"), Path::new("/a/src/nested/dst")),
            Some("nested/dst".to_string())
        );
        assert_eq!(
            dest_subtree_rel(Path::new("/a/src"), Path::new("/a/dst")),
            None
        );
        // dst == src is not a nested-subtree shape (strip yields empty).
        assert_eq!(
            dest_subtree_rel(Path::new("/a/src"), Path::new("/a/src")),
            None
        );

        // Mixed `./` prefix (`./src` vs `src/backup`) is detected via canonical_target_path.
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let dot_src = tmp.path().join(".").join("src");
        let nested_backup = src_dir.join("backup");
        assert_eq!(
            dest_subtree_rel(&dot_src, &nested_backup),
            Some("backup".to_string())
        );
    }

    /// TREE_FIDELITY D2 (slice 2), locally: a directory the walk saw,
    /// exchanged for a link out of the source before its files are read —
    /// one small enough for a shard, one copied alone — is not followed:
    /// nothing outside is copied, though what is outside has the sizes the
    /// manifest promised. Each of its files fails alone; the rest is copied.
    /// Copied by a path built again, the files outside were copied in.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_directory_exchanged_for_a_link_before_its_read_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src_root, dst_root, outside) =
            (root.join("src"), root.join("dst"), root.join("outside"));
        std::fs::create_dir_all(src_root.join("d")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // As the CLI makes it before a copy begins.
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::write(src_root.join("good.txt"), b"good").unwrap();
        std::fs::write(src_root.join("d/small.txt"), b"inside").unwrap();
        std::fs::write(src_root.join("d/big.bin"), vec![b'i'; 3 << 20]).unwrap();
        std::fs::write(outside.join("small.txt"), b"SECRET").unwrap();
        std::fs::write(outside.join("big.bin"), vec![b'S'; 3 << 20]).unwrap();
        let _seam = crate::rooted::exchange_for_a_link_before_its_read(&src_root, "d", &outside);
        let summary = run_local_session(&src_root, &dst_root, LocalMirrorOptions::default())
            .await
            .expect("the run goes on past the entries it refuses");
        assert!(
            std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
            "the seam ran"
        );
        for name in ["d/small.txt", "d/big.bin"] {
            if let Ok(bytes) = std::fs::read(dst_root.join(name)) {
                assert!(
                    !bytes.contains(&b'S'),
                    "{name}: what lies outside the source was copied"
                );
            }
        }
        assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
        assert_eq!(summary.files_failed, 2, "{summary:?}");
    }

    /// TREE_FIDELITY D2 (slice 2), locally: a source directory exchanged
    /// for a link out of the source while the tree is walked — after its
    /// parent was listed, before it is entered — is a link when the walk
    /// reaches it: nothing beneath what it points to is listed, copied or
    /// tried; the rest is copied, no file failed. The control, nothing
    /// exchanged, copies every file. Walked by path, the outside tree's
    /// names entered the list and each failed at its read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_directory_exchanged_for_a_link_while_it_is_walked_is_not_walked_through() {
        for exchanged in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let (src_root, dst_root, outside, aside) = (
                root.join("src"),
                root.join("dst"),
                root.join("outside"),
                root.join("aside"),
            );
            std::fs::create_dir_all(src_root.join("d")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(&aside).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            std::fs::write(src_root.join("d/f.txt"), b"inside").unwrap();
            std::fs::write(outside.join("f.txt"), b"OUTSIDE!!").unwrap();
            std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
            let _seam = exchanged.then(|| {
                crate::enumeration::walk_by_descriptor_tests::exchange_for_a_link_before_it_is_entered(
                    &src_root,
                    "d",
                    &aside.join("d"),
                    &outside,
                )
            });
            let summary = run_local_session(&src_root, &dst_root, LocalMirrorOptions::default())
                .await
                .expect("the run completes");
            assert_eq!(
                std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
                exchanged,
                "exchanged {exchanged}: the seam ran"
            );
            // TREE_FIDELITY D2 (slice 5): what the walk reached is a link,
            // and is carried as the link it then is — holding its target,
            // never what lies beneath it: the destination has that link, and
            // nothing was copied through it.
            if exchanged {
                assert_eq!(
                    std::fs::read_link(dst_root.join("d")).ok(),
                    Some(outside.clone()),
                    "exchanged: the link carried as itself"
                );
                assert_eq!(summary.links_made, 1, "{summary:?}");
                assert_eq!(
                    std::fs::read(outside.join("f.txt")).unwrap(),
                    b"OUTSIDE!!",
                    "nothing written through it"
                );
                assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 2);
            } else {
                assert!(
                    std::fs::symlink_metadata(dst_root.join("d/secret.txt")).is_err(),
                    "the outside tree's file was copied"
                );
                assert_eq!(std::fs::read(dst_root.join("d/f.txt")).unwrap(), b"inside");
            }
            assert!(
                summary.failed_paths.is_empty(),
                "exchanged {exchanged}: {summary:?}"
            );
            assert_eq!(
                summary.files_failed, 0,
                "exchanged {exchanged}: {summary:?}"
            );
            assert_eq!(summary.copied_files, if exchanged { 1 } else { 2 });
            assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
        }
    }

    /// TREE_FIDELITY slice 2 (dest-link-out-ends-run's known gap), locally:
    /// a destination directory the comparison found and granted, exchanged
    /// for a link out of the destination before the copy reaches its files —
    /// one copied alone, one in a batch of small files — fails each alone;
    /// nothing is written outside, and the rest is copied. The writers' own
    /// checks ended the whole run.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_put_at_an_entrys_place_after_the_comparison_fails_that_entry_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (src_root, dst_root, outside) =
            (root.join("src"), root.join("dst"), root.join("outside"));
        std::fs::create_dir_all(src_root.join("a")).unwrap();
        std::fs::create_dir_all(dst_root.join("a")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(src_root.join("good.txt"), b"good").unwrap();
        std::fs::write(src_root.join("a/small.txt"), b"small").unwrap();
        std::fs::write(src_root.join("a/big.bin"), vec![b'b'; 3 << 20]).unwrap();
        let _seam = crate::remote::transfer::sink::a_link_put_in_place_before_the_writer_checks(
            &dst_root, "a", &outside,
        );
        let summary = run_local_session(&src_root, &dst_root, LocalMirrorOptions::default())
            .await
            .expect("the run goes on past the entries it refuses");
        assert!(
            std::fs::symlink_metadata(dst_root.join("a")).is_ok_and(|a| a.is_symlink()),
            "the seam ran"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing is written outside the destination"
        );
        assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
        assert_eq!(summary.files_failed, 2, "{summary:?}");
        let mut failed = summary.failed_paths.clone();
        failed.sort();
        assert_eq!(failed, ["a/big.bin", "a/small.txt"]);
    }

    #[tokio::test]
    async fn run_local_session_excludes_nested_dest_with_mixed_dot_slash_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let backup_dir = src_dir.join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hello").unwrap();
        std::fs::write(backup_dir.join("existing.txt"), b"existing").unwrap();

        // Pass `src` via `src/backup/..` so lexical `dst_root.strip_prefix(src_root)` fails.
        let dotdot_src = backup_dir.join("..");
        let summary = run_local_session(&dotdot_src, &backup_dir, LocalMirrorOptions::default())
            .await
            .expect("nested copy must succeed");

        assert_eq!(summary.scanned_files, 1);
        assert_eq!(
            std::fs::read(backup_dir.join("hello.txt")).unwrap(),
            b"hello"
        );
        assert!(
            !backup_dir.join("backup").exists(),
            "nested destination must not copy itself into backup/backup"
        );
    }

    /// R44-F1 carried forward: the record's `(file_count, total_bytes)`
    /// are the SCANNED features, not the copied counts.
    #[test]
    fn local_record_uses_scanned_features_not_copied() {
        let summary = LocalMirrorSummary {
            scanned_files: 1000,
            scanned_bytes: 10 * 1024 * 1024,
            planned_files: 5,
            copied_files: 5,
            total_bytes: 100 * 1024,
            duration: std::time::Duration::from_millis(200),
            ..LocalMirrorSummary::default()
        };
        let record = build_local_record(
            &summary,
            &LocalMirrorOptions::default(),
            Path::new("/dest/root"),
        );
        assert_eq!(record.file_count, 1000);
        assert_eq!(record.total_bytes, summary.scanned_bytes);
        assert_eq!(record.transfer_duration_ms, 200);
        assert_eq!(record.fast_path.as_deref(), Some("session"));
    }

    /// ph-1: a local record carries its route, so `blit profile` can
    /// keep local-disk numbers out of the remote aggregates and a seed
    /// lookup can find the previous run to THIS destination. Pre-ph-1
    /// every record was route-less, which is exactly why the v0–v2
    /// migration defaults are local/source/cli.
    #[test]
    fn local_record_carries_the_local_cli_route() {
        use crate::perf_history::{Initiator, LocalRole, Topology};
        let dest = Path::new("/dest/root");
        let record = build_local_record(
            &LocalMirrorSummary::default(),
            &LocalMirrorOptions::default(),
            dest,
        );
        assert_eq!(record.topology, Topology::Local);
        assert_eq!(record.local_role, LocalRole::Source);
        assert_eq!(record.initiator, Initiator::Cli);
        assert_eq!(
            record.peer_key.as_deref(),
            Some(dest.display().to_string().as_str()),
            "the destination root is the local route's whole peer identity"
        );
    }

    /// Bucket-shape fields still reflect actual apply activity.
    #[test]
    fn local_record_carries_bucket_counters() {
        let summary = LocalMirrorSummary {
            scanned_files: 100,
            scanned_bytes: 1_000_000,
            tar_shard_tasks: 2,
            tar_shard_files: 7,
            tar_shard_bytes: 30_000,
            large_tasks: 1,
            large_bytes: 5_000,
            ..LocalMirrorSummary::default()
        };
        let record = build_local_record(
            &summary,
            &LocalMirrorOptions::default(),
            Path::new("/dest/root"),
        );
        assert_eq!(record.tar_shard_tasks, 2);
        assert_eq!(record.tar_shard_files, 7);
        assert_eq!(record.tar_shard_bytes, 30_000);
        assert_eq!(record.large_tasks, 1);
        assert_eq!(record.large_bytes, 5_000);
    }

    /// review otp-11a F9: `--null` runs keep the `null_sink` tag so
    /// RunKind derivation classifies them as diagnostics, and dry-run
    /// records carry `dry_run` for the same lane split.
    #[test]
    fn local_record_null_and_dry_run_lanes() {
        use crate::perf_history::RunKind;
        let summary = LocalMirrorSummary::default();
        let dest = Path::new("/dest/root");
        let null = build_local_record(
            &summary,
            &LocalMirrorOptions {
                null_sink: true,
                ..LocalMirrorOptions::default()
            },
            dest,
        );
        assert_eq!(null.fast_path.as_deref(), Some("null_sink"));
        assert_eq!(null.run_kind, RunKind::NullSink);
        let dry = build_local_record(
            &summary,
            &LocalMirrorOptions {
                dry_run: true,
                ..LocalMirrorOptions::default()
            },
            dest,
        );
        assert_eq!(dry.run_kind, RunKind::DryRun);
    }

    /// ue-r2-1c single-home mapping: every `LocalCompareMode` variant
    /// resolves onto its wire `ComparisonMode`, and the legacy
    /// `--checksum` bool upgrades the SizeMtime default only.
    #[test]
    fn compare_mode_resolves_onto_wire_enum() {
        assert_eq!(
            LocalCompareMode::SizeMtime.resolve_comparison_mode(false),
            ComparisonMode::SizeMtime
        );
        assert_eq!(
            LocalCompareMode::SizeMtime.resolve_comparison_mode(true),
            ComparisonMode::Checksum
        );
        assert_eq!(
            LocalCompareMode::Checksum.resolve_comparison_mode(false),
            ComparisonMode::Checksum
        );
        assert_eq!(
            LocalCompareMode::SizeOnly.resolve_comparison_mode(true),
            ComparisonMode::SizeOnly,
            "legacy checksum must not override an explicit non-default mode"
        );
        assert_eq!(
            LocalCompareMode::Force.resolve_comparison_mode(false),
            ComparisonMode::Force
        );
        assert_eq!(
            LocalCompareMode::IgnoreTimes.resolve_comparison_mode(false),
            ComparisonMode::IgnoreTimes
        );
    }

    /// The perf-history snapshot mapping mirrors the wire mapping
    /// (tuning buckets key on the full comparison policy, R59 #5).
    #[test]
    fn compare_mode_resolves_onto_snapshot_enum() {
        use crate::perf_history::CompareModeSnapshot;
        assert_eq!(
            LocalCompareMode::SizeMtime.resolve_compare_snapshot(true),
            CompareModeSnapshot::Checksum
        );
        assert_eq!(
            LocalCompareMode::IgnoreTimes.resolve_compare_snapshot(false),
            CompareModeSnapshot::IgnoreTimes
        );
        assert_eq!(
            LocalCompareMode::SizeMtime.resolve_compare_snapshot(false),
            CompareModeSnapshot::SizeMtime
        );
    }

    /// The dest-subtree exclusion wrapper forwards everything outside
    /// the excluded prefix and drops everything under it (the manifest
    /// the destination diff sees never contains the destination).
    #[tokio::test]
    async fn dest_subtree_excluded_source_filters_the_stream() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        std::fs::create_dir_all(src_root.join("backup")).expect("mkdir");
        std::fs::write(src_root.join("a.txt"), b"keep").expect("write");
        std::fs::write(src_root.join("b.txt"), b"keep").expect("write");
        std::fs::write(src_root.join("backup/old.txt"), b"drop").expect("write");

        let wrapper = DestSubtreeExcludedSource {
            inner: Arc::new(FsTransferSource::new(src_root.clone())),
            exclude_rel: b"backup".to_vec(),
        };
        let (mut rx, mut scan) = wrapper.scan(None, Arc::default());
        let mut forwarded = Vec::new();
        while let Some(h) = rx.recv().await {
            forwarded.push(h.relative_path);
        }
        forwarded.sort();
        // TREE_FIDELITY slice 3: and the source's own root, a directory.
        assert_eq!(
            forwarded,
            vec![String::new(), "a.txt".to_string(), "b.txt".to_string()]
        );
        let count = scan.finish().await.expect("scan");
        assert_eq!(count, 2, "the forwarded count excludes the subtree");
    }

    /// The streaming-overlap property, ported from the engine's
    /// `first_work_lands_before_enumeration_completes`: with more than
    /// one diff chunk of files, the first destination writes land
    /// while the source scan is still running. A gating source holds
    /// the manifest stream open after `DEST_DIFF_CHUNK` + a few
    /// entries until the test observes a file at the destination.
    #[tokio::test]
    async fn first_apply_lands_before_enumeration_completes() {
        use tokio::sync::oneshot;

        struct GatedSource {
            inner: Arc<dyn TransferSource>,
            gate: StdMutex<Option<oneshot::Receiver<()>>>,
        }

        #[async_trait]
        impl TransferSource for GatedSource {
            fn scan(
                &self,
                filter: Option<FileFilter>,
                unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
            ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
                let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
                let (tx, rx) = mpsc::channel(8);
                let gate = self
                    .gate
                    .lock()
                    .expect("gate lock")
                    .take()
                    .expect("scan called once");
                let handle = tokio::spawn(async move {
                    let mut forwarded = 0u64;
                    let mut gate = Some(gate);
                    while let Some(h) = inner_rx.recv().await {
                        forwarded += 1;
                        if tx.send(h).await.is_err() {
                            break;
                        }
                        // Hold the manifest open once a full diff chunk
                        // (plus slack) is out, until the gate fires.
                        if forwarded == 160 {
                            if let Some(g) = gate.take() {
                                let _ = g.await;
                            }
                        }
                    }
                    Ok(forwarded)
                });
                scan.replace_primary(handle);
                (rx, scan)
            }

            async fn prepare_payload(
                &self,
                payload: TransferPayload,
            ) -> eyre::Result<crate::remote::transfer::payload::PreparedPayload> {
                self.inner.prepare_payload(payload).await
            }

            async fn open_file(&self, header: &FileHeader) -> eyre::Result<OpenedSourceFile> {
                self.inner.open_file(header).await
            }

            fn root(&self) -> &Path {
                self.inner.root()
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("mkdir");
        std::fs::create_dir_all(&dst_root).expect("mkdir");
        for i in 0..200 {
            std::fs::write(src_root.join(format!("f{i:03}.txt")), b"payload").expect("write");
        }

        let (gate_tx, gate_rx) = oneshot::channel();
        // Watcher: fire the gate as soon as ANY file lands at the dest —
        // proof that apply work started before the scan completed.
        let dst_watch = dst_root.clone();
        let watcher = tokio::spawn(async move {
            for _ in 0..1000 {
                let landed = std::fs::read_dir(&dst_watch)
                    .map(|d| d.count())
                    .unwrap_or(0);
                if landed > 0 {
                    let _ = gate_tx.send(());
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            false
        });

        let scan_source: Arc<dyn TransferSource> = Arc::new(GatedSource {
            inner: Arc::new(FsTransferSource::new(src_root.clone())),
            gate: StdMutex::new(Some(gate_rx)),
        });
        let sink: Arc<dyn TransferSink> = Arc::new(FsTransferSink::new(
            src_root.clone(),
            dst_root.clone(),
            FsSinkConfig::default(),
        ));
        let local_apply = LocalApply {
            src_root: src_root.clone(),
            sink,
            prepare_source: Arc::new(FsTransferSource::new(src_root.clone())),
            plan_options: PlanOptions::default(),
            mirror_scope_filter: FileFilter::default(),
            dry_run: false,
            null_sink: false,
            sink_workers: 1,
            stats: Arc::new(LocalApplyStats::default()),
            phase_probe: LocalPhaseProbe::disabled(),
            checker_pool: CheckerPool::new(1).expect("checker pool"),
            dir_stats: Arc::default(),
            claims: Arc::default(),
            retry_places: None,
        };
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            ..Default::default()
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments::default(),
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: DestinationInstruments::default(),
            local_apply: Some(local_apply),
        };
        let (a, b) = in_process_pair();
        let (source_result, dest_result) =
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(
                    run_source(source_cfg, a, scan_source),
                    run_destination(dest_cfg, b, DestinationTarget::Fixed(dst_root.clone())),
                )
            })
            .await
            .expect("session timed out — apply never overlapped the gated scan");
        source_result.expect("source");
        let outcome = dest_result.expect("destination");
        assert_eq!(outcome.summary.files_transferred, 200);
        assert!(
            watcher.await.expect("watcher"),
            "a destination write must land before enumeration completes"
        );
    }

    /// TRANSFER_RULINGS T1 (AC-1): a source file whose time cannot be read
    /// fails as that entry — it was carried as 0, which is 1970 and the
    /// same as a destination of that second. Its neighbour lands; the run
    /// counts the one failure and names it; a mirror leaves the failed
    /// entry's destination alone and still removes what is extraneous (the
    /// scan accounted for every entry, so it is complete).
    #[tokio::test]
    async fn a_source_file_whose_time_cannot_be_read_fails_as_that_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        std::fs::write(src_root.join("good.txt"), b"good").expect("write");
        std::fs::write(src_root.join("untimed.txt"), b"source").expect("write");
        std::fs::write(dst_root.join("untimed.txt"), b"theirs").expect("write");
        std::fs::write(dst_root.join("extra.txt"), b"extraneous").expect("write");
        // The destination's copy at 1970 itself, the second a zero passes for.
        std::fs::set_times(
            dst_root.join("untimed.txt"),
            std::fs::FileTimes::new().set_modified(crate::wire_metadata::system_time_of(0)),
        )
        .expect("set mtime");
        let _unread =
            crate::remote::transfer::source::time_unreadable_at(src_root.join("untimed.txt"));

        let summary = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                mirror: true,
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the run completes; the entry fails alone");

        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_eq!(summary.failures.len(), 1, "{summary:?}");
        assert_eq!(summary.failures[0].relative_path, "untimed.txt");
        assert!(
            summary.failures[0]
                .reason
                .contains(crate::remote::transfer::source::TIME_UNREADABLE_REASON),
            "{:?}",
            summary.failures[0]
        );
        assert_eq!(
            std::fs::read(dst_root.join("good.txt")).expect("read"),
            b"good"
        );
        assert_eq!(
            std::fs::read(dst_root.join("untimed.txt")).expect("read"),
            b"theirs",
            "the failed entry's destination is left alone"
        );
        assert!(
            !dst_root.join("extra.txt").exists(),
            "the scan is complete: the mirror removes what is extraneous"
        );

        // Again, with nothing else to copy: the failure is all there is,
        // and a run with a failure is not "up to date".
        let again = run_local_session(
            &src_root,
            &dst_root,
            LocalMirrorOptions {
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the second run completes");
        assert_eq!((again.copied_files, again.files_failed), (0, 1));
        assert_ne!(again.outcome, TransferOutcome::UpToDate, "{again:?}");
    }

    /// cr-r50-1: a failed entry whose name is not UTF-8 is shielded from a
    /// mirror's deletions by its own bytes. Its time could not be read, so
    /// it is on no manifest, and it was shielded by its lossy text — which
    /// names no destination entry: the dry run counted its destination file
    /// as removed, and the run removed it. The extraneous neighbour still
    /// goes. (Linux only: the one platform that holds such names.)
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn a_mirror_leaves_a_failed_raw_named_entry_by_its_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");
        let raw_name = std::ffi::OsStr::from_bytes(b"untimed\xff.txt");
        std::fs::write(src_root.join("good.txt"), b"good").expect("write");
        std::fs::write(src_root.join(raw_name), b"source").expect("write");
        std::fs::write(dst_root.join(raw_name), b"theirs").expect("write");
        std::fs::write(dst_root.join("extra.txt"), b"extraneous").expect("write");
        let _unread = crate::remote::transfer::source::time_unreadable_at(src_root.join(raw_name));

        for dry_run in [true, false] {
            let summary = run_local_session(
                &src_root,
                &dst_root,
                LocalMirrorOptions {
                    mirror: true,
                    dry_run,
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .expect("the run completes; the entry fails alone");
            assert_eq!(summary.files_failed, 1, "dry run {dry_run}: {summary:?}");
            assert_eq!(
                (summary.deleted_files, summary.deleted_dirs),
                (1, 0),
                "dry run {dry_run}: the extraneous file alone is removed: {summary:?}"
            );
            assert_eq!(
                std::fs::read(dst_root.join(raw_name)).expect("the failed entry's file stays"),
                b"theirs",
                "dry run {dry_run}"
            );
        }
        assert!(
            !dst_root.join("extra.txt").exists(),
            "the extraneous file goes"
        );
    }

    /// cr-r50-1: every directory above a failed entry is kept. The entry
    /// is on no manifest, so nothing else kept its parent, which the plan
    /// took for extraneous: with `--delete-scope all` its removal, not
    /// empty, ended the mirror; a dry run counted it removed. What else in
    /// it is extraneous still goes.
    #[tokio::test]
    async fn a_mirror_keeps_the_directories_above_a_failed_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(src_root.join("d/e")).expect("mkdir src");
        std::fs::create_dir_all(dst_root.join("d/e")).expect("mkdir dst");
        std::fs::write(src_root.join("good.txt"), b"good").expect("write");
        std::fs::write(src_root.join("d/e/untimed.txt"), b"source").expect("write");
        std::fs::write(dst_root.join("d/e/untimed.txt"), b"theirs").expect("write");
        std::fs::write(dst_root.join("d/extra.txt"), b"extraneous").expect("write");
        let _unread =
            crate::remote::transfer::source::time_unreadable_at(src_root.join("d/e/untimed.txt"));

        for dry_run in [true, false] {
            let summary = run_local_session(
                &src_root,
                &dst_root,
                LocalMirrorOptions {
                    mirror: true,
                    delete_scope: LocalMirrorDeleteScope::All,
                    dry_run,
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("dry run {dry_run}: the mirror completes: {e:#}"));
            assert_eq!(summary.files_failed, 1, "dry run {dry_run}: {summary:?}");
            assert_eq!(
                (summary.deleted_files, summary.deleted_dirs),
                (1, 0),
                "dry run {dry_run}: the extraneous file alone is removed: {summary:?}"
            );
            assert_eq!(
                std::fs::read(dst_root.join("d/e/untimed.txt")).expect("the failed entry stays"),
                b"theirs",
                "dry run {dry_run}"
            );
        }
        assert!(
            !dst_root.join("d/extra.txt").exists(),
            "the extraneous file goes"
        );
    }

    /// cr-r50-4: a destination file of the source's size whose time cannot
    /// be read cannot be compared, and is that entry's failure — not copied,
    /// left as it stands, reported with the run's failures (exit 2), never
    /// "up to date"; a mirror keeps it. It was copied over. The modes that
    /// read no time are what they were.
    #[tokio::test]
    async fn a_destination_whose_time_cannot_be_read_is_not_compared() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        let reset = || {
            let _ = std::fs::remove_dir_all(&src_root);
            let _ = std::fs::remove_dir_all(&dst_root);
            std::fs::create_dir_all(&src_root).expect("mkdir src");
            std::fs::create_dir_all(&dst_root).expect("mkdir dst");
            std::fs::write(src_root.join("good.txt"), b"good").expect("write");
            std::fs::write(src_root.join("untimed.txt"), b"source").expect("write");
            std::fs::write(dst_root.join("untimed.txt"), b"theirs").expect("write");
        };
        let _unread = crate::wire_metadata::time_unreadable_at(dst_root.join("untimed.txt"));
        let run = |compare_mode: LocalCompareMode, mirror: bool| {
            run_local_session(
                &src_root,
                &dst_root,
                LocalMirrorOptions {
                    compare_mode,
                    checksum: compare_mode == LocalCompareMode::Checksum,
                    mirror,
                    perf_history: false,
                    ..Default::default()
                },
            )
        };

        for mirror in [false, true] {
            reset();
            let summary = run(LocalCompareMode::SizeMtime, mirror)
                .await
                .expect("the run completes; the entry fails alone");
            assert_eq!(summary.files_failed, 1, "mirror {mirror}: {summary:?}");
            assert_eq!(summary.failures[0].relative_path, "untimed.txt");
            assert_eq!(
                summary.failures[0].reason,
                crate::manifest::Uncomparable::DestinationTimeUnread.reason(),
                "mirror {mirror}"
            );
            assert_eq!(
                std::fs::read(dst_root.join("untimed.txt")).expect("read"),
                b"theirs",
                "mirror {mirror}: the destination is left as it stands"
            );
            assert_eq!(
                std::fs::read(dst_root.join("good.txt")).expect("read"),
                b"good"
            );
            assert_ne!(summary.outcome, TransferOutcome::UpToDate, "{summary:?}");
        }

        // `--size-only` reads no time: of one size, up to date.
        reset();
        let summary = run(LocalCompareMode::SizeOnly, false)
            .await
            .expect("size-only");
        assert_eq!(summary.files_failed, 0, "{summary:?}");
        assert_eq!(
            std::fs::read(dst_root.join("untimed.txt")).expect("read"),
            b"theirs"
        );
        // `--checksum`, `--ignore-times`, `--force` read no time: copied.
        for mode in [
            LocalCompareMode::Checksum,
            LocalCompareMode::IgnoreTimes,
            LocalCompareMode::Force,
        ] {
            reset();
            let summary = run(mode, false).await.expect("a mode that reads no time");
            assert_eq!(summary.files_failed, 0, "{mode:?}: {summary:?}");
            assert_eq!(
                std::fs::read(dst_root.join("untimed.txt")).expect("read"),
                b"source",
                "{mode:?}"
            );
        }
    }

    /// cr-r50-5: the run's selection is applied before an entry's time is
    /// asked for, so only an entry it selects can fail over its time: with
    /// `--include '*.txt'` an unselected `.bin` whose time cannot be read
    /// failed the run. A size bound is applied so too. And a scan that
    /// selected an entry and could not carry it is a run with a failure,
    /// never "Source is empty": with the one selected file's time unread,
    /// the local outcome said `SourceEmpty`. An age bound needs the time it
    /// cannot have: the entry is selected, and fails.
    #[tokio::test]
    async fn only_a_selected_entry_fails_over_its_time() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(src_root.join("d")).expect("mkdir src");
        std::fs::write(src_root.join("note.txt"), b"selected").expect("write");
        std::fs::write(src_root.join("d/blob.bin"), b"left out").expect("write");
        std::fs::write(src_root.join("big.txt"), vec![b'x'; 4096]).expect("write");
        let _bin = crate::remote::transfer::source::time_unreadable_at(src_root.join("d/blob.bin"));
        let _big = crate::remote::transfer::source::time_unreadable_at(src_root.join("big.txt"));
        let run = |filter: FileFilter| {
            let _ = std::fs::remove_dir_all(&dst_root);
            run_local_session(
                &src_root,
                &dst_root,
                LocalMirrorOptions {
                    filter,
                    perf_history: false,
                    ..Default::default()
                },
            )
        };

        // `*.txt` and at most 1 KiB: neither unread file is selected.
        let filter = |include: &str, set: fn(&mut FileFilter)| {
            let mut filter = FileFilter::default();
            filter.include_files = vec![include.to_string()];
            set(&mut filter);
            filter
        };
        let selecting = || filter("*.txt", |f| f.max_size = Some(1024));
        let summary = run(selecting()).await.expect("the run completes");
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (1, 0),
            "an unselected entry fails nothing: {summary:?}"
        );
        assert_eq!(summary.outcome, TransferOutcome::Transferred);
        assert_eq!(
            std::fs::read(dst_root.join("note.txt")).expect("read"),
            b"selected"
        );

        // `*.bin` alone: the one selected file cannot be carried.
        let summary = run(filter("*.bin", |_| {}))
            .await
            .expect("the run completes");
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (0, 1),
            "{summary:?}"
        );
        assert_eq!(summary.failures[0].relative_path, "d/blob.bin");
        assert_eq!(
            summary.outcome,
            TransferOutcome::Transferred,
            "a run with a failure, never an empty source: {summary:?}"
        );

        // An age bound needs the time: the entry is selected, and fails.
        let summary = run(filter("*.bin", |f| {
            f.max_age = Some(std::time::Duration::from_secs(3600));
            f.reference_time = Some(std::time::SystemTime::now());
        }))
        .await
        .expect("the run completes");
        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_eq!(summary.failures[0].relative_path, "d/blob.bin");
    }

    /// A mirror of `src_root` onto a fresh `dst_root` holding `stale.txt`
    /// and `stale.bin`, both outside the source: what `filter` selects of
    /// them is deleted only by a scan that is complete.
    async fn mirror_onto_stale(
        src_root: &Path,
        dst_root: &Path,
        filter: FileFilter,
    ) -> LocalMirrorSummary {
        let _ = std::fs::remove_dir_all(dst_root);
        std::fs::create_dir_all(dst_root).expect("mkdir dst");
        std::fs::write(dst_root.join("stale.txt"), b"stale").expect("write");
        std::fs::write(dst_root.join("stale.bin"), b"stale").expect("write");
        run_local_session(
            src_root,
            dst_root,
            LocalMirrorOptions {
                filter,
                mirror: true,
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the mirror completes")
    }

    fn including(pattern: &str) -> FileFilter {
        let mut filter = FileFilter::default();
        filter.include_files = vec![pattern.to_string()];
        filter
    }

    /// unselected-vanished-blocks: a file gone between the walk and its open
    /// fails the run, and makes its scan incomplete, only when the run
    /// selects it — by what the walk's look found of it. With `--include
    /// '*.txt'` an unselected `.bin` that vanished withheld a mirror's
    /// deletions and failed the run.
    #[tokio::test]
    async fn only_a_selected_entry_that_vanished_withholds_a_mirrors_deletions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(src_root.join("d")).expect("mkdir src");
        std::fs::write(src_root.join("note.txt"), b"selected").expect("write");
        let blob = src_root.join("d/blob.bin");
        let _gone = crate::remote::transfer::source::gone_at_scan_open(blob.clone());

        std::fs::write(&blob, b"left out").expect("write");
        let summary = mirror_onto_stale(&src_root, &dst_root, including("*.txt")).await;
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (1, 0),
            "an unselected entry fails nothing: {summary:?}"
        );
        assert!(
            !dst_root.join("stale.txt").exists(),
            "the scan is complete: the mirror deletes"
        );
        assert!(!blob.exists(), "it did vanish");

        // `*.bin`: the one selected file is gone; the mirror keeps its own.
        std::fs::write(&blob, b"selected now").expect("write");
        let summary = mirror_onto_stale(&src_root, &dst_root, including("*.bin")).await;
        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_eq!(summary.failures[0].relative_path, "d/blob.bin");
        assert!(
            dst_root.join("stale.bin").exists(),
            "an incomplete scan deletes nothing"
        );
    }

    /// unselected-vanished-blocks: an entry the walk lists and cannot look at
    /// fails the run only when the run's rules take its name — the run's
    /// includes, not the walk's excludes alone (scan-entry-look-ends-run
    /// asked those). Its size and time are not known; a rule that needs them
    /// takes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_selected_entry_that_cannot_be_looked_at_withholds_a_mirrors_deletions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        let half = src_root.join("half");
        std::fs::create_dir_all(&half).expect("mkdir src");
        std::fs::write(src_root.join("note.txt"), b"selected").expect("write");
        std::fs::write(half.join("blob.bin"), b"cannot be looked at").expect("write");
        // Listed, and not entered: every look below it is refused.
        std::fs::set_permissions(&half, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = Restore(half.clone());
        if std::fs::symlink_metadata(half.join("blob.bin")).is_ok() {
            eprintln!("skipping: running privileged, a look below mode 644 is not refused");
            return;
        }

        let summary = mirror_onto_stale(&src_root, &dst_root, including("*.txt")).await;
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (1, 0),
            "an unselected entry fails nothing: {summary:?}"
        );
        assert!(!dst_root.join("stale.txt").exists(), "the mirror deletes");

        let mut sized = including("*.bin");
        sized.max_size = Some(1);
        let summary = mirror_onto_stale(&src_root, &dst_root, sized).await;
        assert_eq!(summary.files_failed, 1, "selected by its name: {summary:?}");
        assert_eq!(summary.failures[0].relative_path, "half/blob.bin");
        assert!(dst_root.join("stale.bin").exists(), "nothing deleted");
    }

    /// unselected-vanished-blocks: a directory the walk cannot read, or
    /// cannot look at, fails a run only when the run could select something
    /// in it. Its contents are not known, so only a list can say it selects
    /// nothing there: a copy `--files-from` naming `note.txt` failed over a
    /// directory it never named. (And an entry whose look fails below a
    /// directory that can be listed and not entered, by its name.)
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_a_list_names_nothing_in_fails_nothing_when_it_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        let locked = src_root.join("locked");
        let half = src_root.join("half");
        std::fs::create_dir_all(&locked).expect("mkdir src");
        std::fs::create_dir_all(half.join("sub")).expect("mkdir src");
        std::fs::write(src_root.join("note.txt"), b"listed").expect("write");
        std::fs::write(locked.join("inside.txt"), b"unread").expect("write");
        std::fs::write(half.join("f.txt"), b"not looked at").expect("write");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        // Listed, and not entered: the look at `half/sub` and `half/f.txt`
        // is refused.
        std::fs::set_permissions(&half, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let _restore = (Restore(locked.clone()), Restore(half.clone()));
        if std::fs::read_dir(&locked).is_ok() {
            eprintln!("skipping: running privileged, a directory of mode 000 can be read");
            return;
        }
        let listing = |names: &[&str]| {
            let _ = std::fs::remove_dir_all(&dst_root);
            run_local_session(
                &src_root,
                &dst_root,
                LocalMirrorOptions {
                    // LIST_JOBS slice 2: a retry's list — the only list a
                    // transfer reads.
                    filter: {
                        let mut filter = FileFilter::default();
                        filter.files_from = Some(names.iter().map(PathBuf::from).collect());
                        filter.files_from_exact = true;
                        filter
                    },
                    perf_history: false,
                    ..Default::default()
                },
            )
        };

        // A run scoped by a list already failed only what the list names
        // (cr-ssc6-1); what the scan could not read is what made it
        // incomplete — what a mirror or a move reads — and the job's log
        // said "could not read during the scan" of each.
        let summary = listing(&["note.txt"]).await.expect("the copy completes");
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (1, 0),
            "a directory the list names nothing in fails nothing: {summary:?}"
        );
        assert!(
            summary.unreadable_paths.is_empty(),
            "the scan is complete: {:?}",
            summary.unreadable_paths
        );

        let summary = listing(&["note.txt", "locked/inside.txt"])
            .await
            .expect("the copy completes");
        assert_eq!(
            (summary.copied_files, summary.files_failed),
            (1, 1),
            "{summary:?}"
        );
        assert_eq!(
            summary.failures[0].relative_path, "locked/inside.txt",
            "the listed name in the directory that cannot be read fails"
        );
        assert_eq!(
            summary.unreadable_paths.len(),
            1,
            "the directory it is in, and nothing the list does not name: {:?}",
            summary.unreadable_paths
        );
    }

    /// json-transferred-zero: a copy that sent nothing and failed nothing
    /// is up to date — or found its source empty — whatever its comparison;
    /// one in which a file failed is neither. Under a checksum or another
    /// comparison than size and time such a run was `Transferred`.
    #[tokio::test]
    async fn nothing_to_do_is_up_to_date_whatever_the_comparison() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src_root, dst_root) = (tmp.path().join("src"), tmp.path().join("dst"));
        std::fs::create_dir_all(&src_root).expect("mkdir src");
        std::fs::write(src_root.join("a.txt"), b"one").expect("write");
        std::fs::write(src_root.join("b.txt"), b"two").expect("write");
        let run = |src: PathBuf, options: LocalMirrorOptions| {
            let dst = dst_root.clone();
            async move {
                run_local_session(
                    &src,
                    &dst,
                    LocalMirrorOptions {
                        perf_history: false,
                        ..options
                    },
                )
                .await
                .expect("the run completes")
            }
        };
        run(src_root.clone(), LocalMirrorOptions::default()).await;
        let comparisons = [
            LocalMirrorOptions::default(),
            LocalMirrorOptions {
                checksum: true,
                compare_mode: LocalCompareMode::Checksum,
                ..Default::default()
            },
            LocalMirrorOptions {
                compare_mode: LocalCompareMode::SizeOnly,
                ..Default::default()
            },
            LocalMirrorOptions {
                checksum: true,
                compare_mode: LocalCompareMode::Checksum,
                ignore_existing: true,
                ..Default::default()
            },
        ];
        for options in comparisons.clone() {
            let case = format!("{:?} {:?}", options.compare_mode, options.checksum);
            let summary = run(src_root.clone(), options).await;
            assert_eq!(
                (summary.copied_files, summary.outcome),
                (0, TransferOutcome::UpToDate),
                "{case}"
            );
        }

        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).expect("mkdir");
        for options in comparisons.clone() {
            let summary = run(empty.clone(), options).await;
            assert_eq!(summary.outcome, TransferOutcome::SourceEmpty);
        }

        // A directory stands where a changed file goes: it fails, and
        // nothing is copied.
        std::fs::write(src_root.join("c.txt"), b"three").expect("write");
        std::fs::create_dir_all(dst_root.join("c.txt/in")).expect("block");
        for options in comparisons {
            let case = format!("{:?} {:?}", options.compare_mode, options.checksum);
            let summary = run(src_root.clone(), options).await;
            assert_eq!(
                (summary.copied_files, summary.files_failed),
                (0, 1),
                "{case}"
            );
            assert!(
                !matches!(
                    summary.outcome,
                    TransferOutcome::UpToDate | TransferOutcome::SourceEmpty
                ),
                "{case}: a run with a failure is neither up to date nor empty"
            );
        }
    }
}

/// TREE_FIDELITY slice 5 (D1, D2, D5, D6, D9, D12): links carried as links,
/// through the whole local session.
#[cfg(all(test, target_os = "linux"))]
mod link_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src, dst, outside) = (root.join("src"), root.join("dst"), root.join("outside"));
        for dir in [&src, &dst, &outside] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(src.join("a.txt"), b"a").expect("write");
        std::fs::write(outside.join("target.txt"), b"outside").expect("write");
        (tmp, src, dst, outside)
    }

    fn failure_at<'a>(summary: &'a LocalMirrorSummary, name: &str) -> &'a FileFailure {
        summary
            .failures
            .iter()
            .find(|failure| failure.relative_path == name)
            .unwrap_or_else(|| panic!("{name} failed: {summary:?}"))
    }

    /// A link made, counted, and found already there the second time — the
    /// one that points out of the destination as much as any, for what
    /// stands at a link's own name is looked at as itself, never followed:
    /// up to date, not refused for where it leads. A dry run counts what it
    /// would make, and makes nothing.
    #[tokio::test]
    async fn a_link_is_made_counted_and_up_to_date_the_second_time() {
        let (_tmp, src, dst, outside) = tree();
        symlink(outside.join("target.txt"), src.join("out")).unwrap();
        symlink("a.txt", src.join("in")).unwrap();
        let dry = run_local_session(
            &src,
            &dst,
            LocalMirrorOptions {
                dry_run: true,
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("a dry run");
        assert_eq!(dry.links_made, 2, "would make: {dry:?}");
        assert!(std::fs::symlink_metadata(dst.join("out")).is_err());
        for pass in ["first", "second"] {
            let summary = run_local_session(
                &src,
                &dst,
                LocalMirrorOptions {
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{pass}: {e:#}"));
            assert_eq!(summary.files_failed, 0, "{pass}: {summary:?}");
            assert_eq!(
                summary.links_made,
                if pass == "first" { 2 } else { 0 },
                "{pass}: {summary:?}"
            );
            assert_eq!(
                std::fs::read_link(dst.join("out")).unwrap(),
                outside.join("target.txt")
            );
            assert_eq!(
                std::fs::read_link(dst.join("in")).unwrap(),
                Path::new("a.txt")
            );
        }
        assert_eq!(
            std::fs::read(outside.join("target.txt")).unwrap(),
            b"outside",
            "nothing written through it"
        );
    }

    /// TREE_FIDELITY D4 (slice 5): a link is taken or left by its name as a
    /// file is — an exclude leaves one out — and no size or age takes it: the
    /// filter after the walk passes a link's entry over as it passes a
    /// directory's, for a link has neither. And `--checksum` hashes no link
    /// (it has no content): the run carries it as any run does.
    #[tokio::test]
    async fn a_link_is_taken_by_its_name_and_no_size_or_age_or_hash_takes_it() {
        let (_tmp, src, dst, _outside) = tree();
        std::fs::write(src.join("big.bin"), vec![b'b'; 4096]).unwrap();
        symlink("a.txt", src.join("keep")).unwrap();
        symlink("a.txt", src.join("skip-me")).unwrap();
        let mut filter = FileFilter::default();
        filter.exclude_files = vec!["skip-*".into()];
        filter.min_size = Some(1024);
        filter.max_age = Some(std::time::Duration::from_secs(1));
        filter.reference_time =
            Some(std::time::SystemTime::now() + std::time::Duration::from_secs(86_400));
        for checksum in [false, true] {
            let _ = std::fs::remove_dir_all(&dst);
            let summary = run_local_session(
                &src,
                &dst,
                LocalMirrorOptions {
                    filter: filter.clone_without_cache(),
                    checksum,
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("checksum {checksum}: {e:#}"));
            assert_eq!(summary.files_failed, 0, "checksum {checksum}: {summary:?}");
            assert_eq!(summary.links_made, 1, "checksum {checksum}: {summary:?}");
            assert_eq!(
                std::fs::read_link(dst.join("keep")).unwrap(),
                Path::new("a.txt")
            );
            assert!(std::fs::symlink_metadata(dst.join("skip-me")).is_err());
            assert!(!dst.join("a.txt").exists(), "a file the size takes is left");
            assert!(
                !dst.join("big.bin").exists(),
                "a file the age takes is left"
            );
        }
    }

    /// TREE_FIDELITY D12: a destination links are not carried to yet — a
    /// Windows or a macOS one, answered here through the seam that makes this
    /// destination answer as one — fails each link's entry in a kind of its
    /// own, said as a link's, the rest copied; what stands at its name is
    /// left, by a mirror too; and the failed paths say each is a link's.
    #[tokio::test]
    async fn a_destination_links_are_not_carried_to_fails_each_in_a_kind_of_its_own() {
        let (_tmp, src, dst, _outside) = tree();
        symlink("a.txt", src.join("latest")).unwrap();
        std::fs::create_dir_all(dst.join("latest")).unwrap();
        std::fs::write(dst.join("latest/kept"), b"kept").unwrap();
        let _refused = crate::link::links_refused_beneath(&dst);
        let summary = run_local_session(
            &src,
            &dst,
            LocalMirrorOptions {
                mirror: true,
                delete_scope: LocalMirrorDeleteScope::All,
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the mirror runs");
        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_eq!(summary.links_made, 0, "{summary:?}");
        let failed = failure_at(&summary, "latest");
        assert_eq!(failed.entry_kind, crate::generated::ManifestEntryKind::Link);
        assert_eq!(
            failed.link_failure,
            crate::generated::LinkFailure::NotOnThisSystem
        );
        assert_eq!(
            summary.failed_paths_kind,
            vec![crate::generated::ManifestEntryKind::Link as i32],
            "{summary:?}"
        );
        assert_eq!(std::fs::read(dst.join("latest/kept")).unwrap(), b"kept");
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"a");
    }

    /// TREE_FIDELITY D3, D12 (`tf-5e`): a source that is one link, typed as
    /// itself, to a destination links are not carried to yet — a Windows or
    /// a macOS one, answered through the seam — fails that one entry in the
    /// kind such a link's fails in, said as a link's: nothing is made at the
    /// destination's name, and nothing else is copied; a move's caller,
    /// holding a failed entry, removes nothing of its source (the gate of
    /// D-2026-07-30-1). And to a destination whose filesystem makes no links
    /// (the system's `EPERM`), the same, in that kind.
    #[tokio::test]
    async fn a_link_typed_as_the_source_to_a_destination_that_makes_none_fails_alone() {
        let (tmp, src, dst, _outside) = tree();
        let link = tmp.path().join("operand");
        symlink("src", &link).unwrap();
        let place = dst.join("operand");
        {
            let _refused = crate::link::links_refused_beneath(&dst);
            let summary = run_local_session(
                &link,
                &place,
                LocalMirrorOptions {
                    source_removed_after: true,
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .expect("the run completes");
            assert_eq!(
                (
                    summary.files_failed,
                    summary.links_made,
                    summary.copied_files
                ),
                (1, 0, 0),
                "{summary:?}"
            );
            let failed = failure_at(&summary, "");
            assert_eq!(failed.entry_kind, crate::generated::ManifestEntryKind::Link);
            assert_eq!(
                failed.link_failure,
                crate::generated::LinkFailure::NotOnThisSystem
            );
            assert!(std::fs::symlink_metadata(&place).is_err(), "nothing made");
        }
        let _none = crate::copy::LinkMakingRefused::new("operand", libc::EPERM);
        let summary = run_local_session(
            &link,
            &place,
            LocalMirrorOptions {
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the run completes");
        assert_eq!(
            (summary.files_failed, summary.links_made),
            (1, 0),
            "{summary:?}"
        );
        assert_eq!(
            failure_at(&summary, "").link_failure,
            crate::generated::LinkFailure::NotOnThisFilesystem
        );
        assert!(std::fs::symlink_metadata(&place).is_err(), "nothing made");
        assert!(std::fs::symlink_metadata(&link).is_ok_and(|l| l.file_type().is_symlink()));
        let _ = src;
    }

    /// TREE_FIDELITY D3 (`tf-5e`): a source that is one file typed as itself,
    /// exchanged for a link out of the tree between the walk's look at it and
    /// the copy's read, is not read through: that one entry fails, as a file
    /// that was not read, and nothing outside lands at the destination. Read
    /// by its path, the copy followed the link and wrote what it points to
    /// under the file's name.
    #[tokio::test]
    async fn a_file_typed_as_the_source_exchanged_for_a_link_before_its_read_is_not_followed() {
        let (_tmp, src, dst, outside) = tree();
        let one = src.join("a.txt");
        // Of the source file's size, so that no length check can tell them
        // apart: only the read that is not followed can.
        std::fs::write(outside.join("same.txt"), b"X").unwrap();
        let (at, to) = (one.clone(), outside.join("same.txt"));
        let _seam = crate::rooted::before_each_rooted_read(&one, move |_| {
            if std::fs::symlink_metadata(&at).is_ok_and(|found| found.is_file()) {
                std::fs::remove_file(&at).unwrap();
                symlink(&to, &at).unwrap();
            }
        });
        let place = dst.join("a.txt");
        let summary = run_local_session(
            &one,
            &place,
            LocalMirrorOptions {
                perf_history: false,
                ..Default::default()
            },
        )
        .await
        .expect("the run completes");
        assert_eq!(summary.files_failed, 1, "{summary:?}");
        assert_ne!(
            std::fs::read(&place).ok().as_deref(),
            Some(&b"X"[..]),
            "nothing outside is read"
        );
    }

    /// TREE_FIDELITY D5, D12: a link entry beneath a destination directory
    /// that is a link out of the destination is refused at the comparison —
    /// a dry run, which makes no link and so meets no writer's refusal,
    /// says so: the entry failed, nothing would be made, nothing outside is
    /// touched. A run fails it alike, and makes nothing outside.
    #[tokio::test]
    async fn a_link_beneath_a_link_out_is_refused_at_the_comparison() {
        let (_tmp, src, dst, outside) = tree();
        std::fs::create_dir_all(src.join("away")).unwrap();
        symlink("x", src.join("away/l")).unwrap();
        symlink(&outside, dst.join("away")).unwrap();
        for dry_run in [true, false] {
            let summary = run_local_session(
                &src,
                &dst,
                LocalMirrorOptions {
                    dry_run,
                    perf_history: false,
                    ..Default::default()
                },
            )
            .await
            .expect("the run completes");
            assert_eq!(summary.links_made, 0, "dry run {dry_run}: {summary:?}");
            let refused = failure_at(&summary, "away/l");
            assert_eq!(
                refused.entry_kind,
                crate::generated::ManifestEntryKind::Link,
                "dry run {dry_run}"
            );
            assert!(std::fs::symlink_metadata(outside.join("l")).is_err());
        }
    }
}
