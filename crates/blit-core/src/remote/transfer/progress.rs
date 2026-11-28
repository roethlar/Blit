use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// One progress observation from a transfer producer.
///
/// **Contract (w6-1)** — every producer, every direction, both
/// transports:
///
/// - **Bytes ride `Payload` only.** Transferred bytes are reported
///   exclusively as `Payload { bytes, .. }` deltas (chunk- or
///   file-granular, producer's choice). `FileComplete` carries no byte
///   field at all, so no fold can double-count a file's bytes — the
///   class of bug filed as design-1. `SummaryReconciled` is the ONE
///   exception, and it is not a delta: it replaces the byte total with
///   the destination's authoritative count (see below).
/// - **Files are counted exactly once**, through exactly one of two
///   lanes per file:
///   - *per-file lane*: one `FileComplete { path }` per finished file,
///     with `Payload.files == 0` on that producer — used wherever the
///     producer sees individual files (receive pipelines, send
///     pipelines);
///   - *aggregate lane*: `Payload { files: delta, .. }` — used where
///     only counters are visible (the delegated `BytesProgress` bridge,
///     tar-shard batch appliers). Files counted this way get no
///     `FileComplete`.
/// - `FileComplete.path` is the source-relative wire path (POSIX
///   separators), never an absolute local path.
/// - `ManifestBatch { files, bytes }` is the enumeration denominator
///   ("N of M files" and expected payload bytes); it never adds to
///   transferred totals. Its meaning is
///   direction-flavored (pull: full source manifest; push: need-list
///   batches; delegated: post-hoc summary) — consumers must treat it
///   as "expected files", nothing stronger.
/// - `Enumerated { files }` is SOURCE-walk liveness, a lane of its own
///   (clp-1). It is neither a denominator nor transferred work: the
///   scan has merely *seen* that many entries, most of which the
///   destination diff may never need. Folding it into `ManifestBatch`
///   would double-count "M" on a local session, where both the source
///   walk and the destination diff report on the one channel.
/// - `SummaryReconciled { files_failed, bytes_landed }` is the SOURCE
///   side's one correction (pfc-4). A send-side completion is not
///   destination confirmation, and a send-side byte report is the
///   PLANNED record size, so both lanes are optimistic about a file the
///   destination could not write. When the destination's summary
///   reports per-file failures the SOURCE retracts exactly that many of
///   its own completions and adopts the summary's byte total. Emitted
///   once, at the summary boundary, only by a producer whose reports
///   were optimistic.
/// - `DiffComplete` and `DeleteBegin` are PHASE signals (clp-2), not
///   counters: they carry nothing, move no total, and a consumer that
///   only tracks numbers ignores them. They exist because the counters
///   alone cannot distinguish an up-to-date tree from a scan still
///   running (both sit at zero needed files), nor a mirror's delete
///   pass from the copy that preceded it.
///
/// [`ProgressTotals`] is the single shared fold for this contract;
/// consumers must not re-derive per-direction folding rules.
#[derive(Debug, Clone)]
pub enum ProgressEvent {
    /// Enumeration denominator: `files` more files and their declared
    /// payload `bytes` are expected.
    ManifestBatch { files: usize, bytes: u64 },
    /// Source-walk liveness: the manifest scan has discovered `files`
    /// more entries. Deliberately carries no bytes and no denominator
    /// meaning — see the contract above.
    Enumerated { files: u64 },
    /// Transfer delta: `bytes` more bytes moved; `files` more files
    /// finished on the aggregate lane (0 on per-file-lane producers).
    Payload { files: usize, bytes: u64 },
    /// Per-file lane: the file at the source-relative wire `path`
    /// finished. Deliberately carries no byte count — bytes ride
    /// [`ProgressEvent::Payload`] only. `raw` (manifest-key-display-text):
    /// the name's exact bytes where it is not text — the file is known by
    /// them, never by the text alone, which two names can share.
    FileComplete { path: String, raw: Option<Vec<u8>> },
    /// Per-file lane, DESTINATION side (JOB_LOGS jl-1b): the file at the
    /// wire `path` did not land, and `reason` says why — so a job log can
    /// name every failed file as it fails. Moves no count: the
    /// destination's summary `files_failed` is authoritative.
    FileFailed {
        path: String,
        reason: String,
        /// D-2026-11-24-1: the failure left this run's incomplete copy in
        /// place — never read from `reason`. `None` (cr-ecm37-3): that is
        /// not known; the destination could not be looked at.
        left_in_place: Option<bool>,
        /// manifest-key-display-text: the name's exact bytes where it is
        /// not text.
        raw: Option<Vec<u8>>,
    },
    /// DESTINATION side (JOB_LOGS jl-1b): the mirror-delete pass removed
    /// the entry at the wire `path`; a directory's path ends in `/`. `raw`
    /// is the entry's exact name bytes when they are not valid UTF-8
    /// (review cr-jl1a-1). Moves no count: the summary's `entries_deleted`
    /// is authoritative.
    Deleted { path: String, raw: Option<Vec<u8>> },
    /// UI lane only (json-progress-not-json): the file at `path` — `raw`,
    /// its exact bytes where its name is not text — is `size` bytes long,
    /// as its manifest entry says: told where the entry is granted or
    /// asked for, before the file's own events, so a display can name each
    /// file with its size. Moves no count and is never folded: bytes ride
    /// `Payload` only.
    FileSize {
        path: String,
        raw: Option<Vec<u8>>,
        size: u64,
    },
    /// DESTINATION side, audit lane only (TREE_FIDELITY D9, slice 4): the
    /// entry at the wire `path` — `raw`, its exact bytes where its name is
    /// not text — was met by the source's walk and not carried, being a
    /// `kind`; so a job log names every one. Moves no count: the summary's
    /// `not_carried` is authoritative.
    NotCarried {
        path: String,
        raw: Option<Vec<u8>>,
        kind: crate::not_carried::NotCarriedKind,
    },
    /// Phase signal (clp-2): the DESTINATION has diffed the whole
    /// source manifest, so the `ManifestBatch` denominator is final.
    /// Zero needed files after this means "up to date", not "still
    /// scanning".
    DiffComplete,
    /// Phase signal (clp-2): the DESTINATION's mirror-delete pass has
    /// started. The pass plans and deletes inside one blocking call, so
    /// there is no per-entry lane to report against; without this a
    /// consumer would still show the copy phase while extraneous
    /// destination entries are being removed.
    DeleteBegin,
    /// Reconciliation (pfc-4, cr-pfc2-2): the destination's summary
    /// reports that `files_failed` of the files this producer already
    /// reported complete did not land, and that `bytes_landed` is the
    /// byte total it actually wrote. A SOURCE-side producer completes a
    /// file when it finishes SENDING it and reports that file's PLANNED
    /// size, neither of which is destination confirmation; the
    /// destination's `TransferSummary` is, and it arrives only at close.
    /// The SOURCE emits this exactly once at that summary boundary so
    /// its final counts are the ones that landed.
    ///
    /// `bytes_landed` REPLACES the running byte total instead of
    /// subtracting from it: the wire carries no per-failure byte
    /// attribution (the summary's `failures` list is a capped sample),
    /// so the exact byte retraction is not derivable from the report —
    /// only the authoritative total is.
    ///
    /// Destination-side producers never emit it — they already filter
    /// completions and bytes against the write outcome, and a second
    /// correction would subtract the same files twice.
    SummaryReconciled {
        files_failed: u64,
        /// cr-ssc4-3: the destination's authoritative count of files that
        /// landed. The fold ADOPTS it rather than subtracting
        /// `files_failed` from the optimistic completions, because a
        /// pre-announcement skip never emitted a completion to retract —
        /// subtracting it would under-report every mixed run.
        files_landed: u64,
        bytes_landed: u64,
    },
}

/// Running totals folded from a [`ProgressEvent`] stream under the
/// contract documented on the enum. This is the one shared
/// accumulator (w6-1) — the CLI progress monitor and all three TUI
/// transfer footers fold through it; per-direction folding rules no
/// longer exist.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProgressTotals {
    /// Files announced by enumeration (`ManifestBatch`) — the
    /// denominator, never part of transferred totals.
    pub manifest_files: u64,
    /// Bytes represented by the announced manifest entries. This is the
    /// byte denominator paired with `manifest_files`; it never adds to the
    /// transferred-byte count.
    pub manifest_bytes: u64,
    /// Entries the SOURCE walk has discovered (`Enumerated`). Liveness
    /// only: never a denominator, never transferred work.
    pub enumerated_files: u64,
    /// Files finished, counted once each via either lane — net of any
    /// `SummaryReconciled` retraction, so this is what LANDED.
    pub files: u64,
    /// Bytes transferred (`Payload` deltas, replaced once by
    /// `SummaryReconciled`'s authoritative total when the destination
    /// reports per-file failures) — so this too is what LANDED.
    pub bytes: u64,
    /// Files a `SummaryReconciled` retraction removed from `files`
    /// (pfc-4): per-file failures the destination contained. Kept
    /// separately so a consumer can say how many files did not land
    /// without re-deriving it from the summary.
    pub files_failed: u64,
}

impl ProgressTotals {
    /// Fold one event into the running totals.
    pub fn apply(&mut self, event: &ProgressEvent) {
        match event {
            ProgressEvent::ManifestBatch { files, bytes } => {
                self.manifest_files = self.manifest_files.saturating_add(*files as u64);
                self.manifest_bytes = self.manifest_bytes.saturating_add(*bytes);
            }
            ProgressEvent::Enumerated { files } => {
                self.enumerated_files = self.enumerated_files.saturating_add(*files);
            }
            ProgressEvent::Payload { files, bytes } => {
                self.files = self.files.saturating_add(*files as u64);
                self.bytes = self.bytes.saturating_add(*bytes);
            }
            ProgressEvent::FileComplete { .. } => {
                self.files = self.files.saturating_add(1);
            }
            ProgressEvent::SummaryReconciled {
                files_failed,
                files_landed,
                bytes_landed,
            } => {
                // cr-ssc4-3: adopt the destination's landed count. It is
                // authoritative in both directions — the optimistic
                // completions may be too high (a file the destination could
                // not write) or too low (a skip announced no completion to
                // retract).
                self.files = *files_landed;
                self.files_failed = self.files_failed.saturating_add(*files_failed);
                // Not a delta — the destination's total is authoritative
                // (see the variant's docs for why no delta exists).
                self.bytes = *bytes_landed;
            }
            // Phase signals carry no counts by construction (clp-2).
            ProgressEvent::DiffComplete | ProgressEvent::DeleteBegin => {}
            // Names for a job log; the summary owns these counts.
            ProgressEvent::FileFailed { .. }
            | ProgressEvent::Deleted { .. }
            | ProgressEvent::FileSize { .. }
            | ProgressEvent::NotCarried { .. } => {}
        }
    }

    /// True once any transfer work (not mere enumeration) has been
    /// observed — the "show live totals" gate consumers share.
    /// Reconciled-away work still counts: an all-failed session sent
    /// and retracted real transfer work, and hiding its final transfer
    /// event would misreport the run as enumeration-only (cr-pfc4-3).
    pub fn started(&self) -> bool {
        self.files > 0 || self.bytes > 0 || self.files_failed > 0
    }
}

/// Cumulative byte-progress reporter for data-plane write loops.
///
/// Lives here in `blit-core` so the data-plane functions
/// (`receive_stream_double_buffered`, &c.) can take an
/// `Option<&ByteProgressSink>` parameter without depending on
/// `blit-daemon`. The daemon constructs one per transfer
/// (cloned from the per-row `Arc<AtomicU64>` it stores in its
/// `ActiveJobs` registry) and threads it through the handler;
/// callers that don't need byte-level instrumentation pass
/// `None`.
///
/// Clone is cheap (`Arc` bump); `report` is cheap
/// (`AtomicU64::fetch_add` with `Relaxed` ordering). Outliving
/// the producer/consumer pair is benign — a stray report after
/// the daemon's row drains just bumps an orphaned atomic, no
/// row reappears.
#[derive(Clone)]
pub struct ByteProgressSink {
    counter: Arc<AtomicU64>,
}

impl ByteProgressSink {
    /// Construct a fresh sink backed by a new atomic. Daemon
    /// callers can ignore this and instead clone-from the
    /// counter their row already owns via `ByteProgressSink::from_counter`.
    pub fn new() -> Self {
        Self {
            counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Wrap an existing counter `Arc`. Daemon uses this so the
    /// sink it hands the data plane shares the atomic stored
    /// on the `ActiveJobs` row — `snapshot()` and Drop can read
    /// the same value the data plane is incrementing.
    pub fn from_counter(counter: Arc<AtomicU64>) -> Self {
        Self { counter }
    }

    /// Add `delta` bytes to the cumulative counter. Called by
    /// the data plane after each chunk write. `Relaxed`
    /// ordering is sufficient: readers only need eventual
    /// visibility, not synchronization with other memory
    /// operations.
    pub fn report(&self, delta: u64) {
        self.counter.fetch_add(delta, Ordering::Relaxed);
    }

    /// Take `delta` bytes back off the cumulative counter (pfc-4).
    ///
    /// The counter is reported chunk-by-chunk DURING a streamed write,
    /// before the flush and metadata tail that can still fail that one
    /// file; a failure contained there counts zero bytes for the file in
    /// the authoritative `TransferSummary`, so the live lane has to give
    /// the same bytes back or it reports work that the summary does not.
    /// Saturating, and `Relaxed` for the same reason as
    /// [`ByteProgressSink::report`]: readers need eventual visibility,
    /// not synchronization.
    pub fn withdraw(&self, delta: u64) {
        let _ = self
            .counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_sub(delta))
            });
    }

    /// Read the cumulative byte count. Progress bridges use this to publish
    /// periodic snapshots without owning a second counter.
    pub fn load(&self) -> u64 {
        self.counter.load(Ordering::Relaxed)
    }
}

impl Default for ByteProgressSink {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod progress_totals_tests {
    use super::*;

    /// TCP data-plane pull shape after w6-1: the receive pipeline
    /// emits `Payload { 0, bytes_written }` then `FileComplete` per
    /// file — totals must count the bytes exactly once (design-1's
    /// class, now unrepresentable because FileComplete has no byte
    /// field).
    /// cr-pfc4-3: an all-failed session sent real work and then
    /// retracted every completion — the observed-work gate must still
    /// read as started, or the consumer takes the manifest-only
    /// terminal branch and drops the final transfer event.
    #[test]
    fn a_fully_retracted_session_still_reads_as_started() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::Payload {
            files: 0,
            bytes: 10,
        });
        totals.apply(&ProgressEvent::FileComplete {
            path: "doomed.txt".into(),
            raw: None,
        });
        totals.apply(&ProgressEvent::SummaryReconciled {
            files_failed: 1,
            files_landed: 0,
            bytes_landed: 0,
        });
        assert_eq!(totals.files, 0, "every completion retracted");
        assert_eq!(totals.bytes, 0, "the destination landed nothing");
        assert!(
            totals.started(),
            "reconciled-away work is still observed work"
        );
    }

    #[test]
    fn tcp_pull_pair_counts_bytes_once_and_one_file() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::Payload {
            files: 0,
            bytes: 1024,
        });
        totals.apply(&ProgressEvent::FileComplete {
            path: "f.txt".into(),
            raw: None,
        });
        assert_eq!(totals.bytes, 1024);
        assert_eq!(totals.files, 1);
    }

    /// gRPC pull shape: chunk-granular `Payload`s then a
    /// `FileComplete` — chunks sum, the file counts once.
    #[test]
    fn grpc_pull_chunks_sum_then_file_counts_once() {
        let mut totals = ProgressTotals::default();
        for chunk in [4096u64, 4096, 2000] {
            totals.apply(&ProgressEvent::Payload {
                files: 0,
                bytes: chunk,
            });
        }
        totals.apply(&ProgressEvent::FileComplete {
            path: "big.bin".into(),
            raw: None,
        });
        assert_eq!(totals.bytes, 10192);
        assert_eq!(totals.files, 1);
    }

    /// Push send shape after w6-1: `Payload { 0, size }` +
    /// `FileComplete` per file (bytes moved off FileComplete by the
    /// contract).
    #[test]
    fn push_send_pairs_accumulate_per_file() {
        let mut totals = ProgressTotals::default();
        for (i, size) in [100u64, 200, 300].iter().enumerate() {
            totals.apply(&ProgressEvent::Payload {
                files: 0,
                bytes: *size,
            });
            totals.apply(&ProgressEvent::FileComplete {
                path: format!("f{i}"),
                raw: None,
            });
        }
        assert_eq!(totals.files, 3);
        assert_eq!(totals.bytes, 600);
    }

    /// Aggregate lane (delegated bridge, tar-shard appliers):
    /// `Payload` carries both deltas; no FileComplete arrives for
    /// those files.
    #[test]
    fn aggregate_lane_counts_files_and_bytes_from_payload() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::Payload {
            files: 2,
            bytes: 500,
        });
        totals.apply(&ProgressEvent::Payload {
            files: 1,
            bytes: 250,
        });
        assert_eq!(totals.files, 3);
        assert_eq!(totals.bytes, 750);
    }

    /// ManifestBatch is the denominator: it moves `manifest_files`
    /// only and never flips `started`.
    #[test]
    fn manifest_batch_is_denominator_only() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::ManifestBatch {
            files: 12,
            bytes: 4096,
        });
        assert_eq!(totals.manifest_files, 12);
        assert_eq!(totals.manifest_bytes, 4096);
        assert_eq!(totals.files, 0);
        assert_eq!(totals.bytes, 0);
        assert!(!totals.started());
        totals.apply(&ProgressEvent::Payload { files: 0, bytes: 1 });
        assert!(totals.started());
    }

    /// clp-1: source-walk liveness rides its own counter. It must not
    /// touch the denominator (`manifest_*`) or the transferred totals —
    /// on a local session both lanes report on ONE channel, so a shared
    /// counter would double-count "M" in "N of M".
    #[test]
    fn enumerated_is_liveness_only() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::Enumerated { files: 900 });
        totals.apply(&ProgressEvent::Enumerated { files: 100 });
        assert_eq!(totals.enumerated_files, 1000);
        assert_eq!(totals.manifest_files, 0);
        assert_eq!(totals.manifest_bytes, 0);
        assert_eq!(totals.files, 0);
        assert_eq!(totals.bytes, 0);
        assert!(!totals.started());
        // The denominator lane stays independent of the walk lane.
        totals.apply(&ProgressEvent::ManifestBatch {
            files: 3,
            bytes: 30,
        });
        assert_eq!(totals.manifest_files, 3);
        assert_eq!(totals.enumerated_files, 1000);
    }

    /// The reporter's walk lane lands on the walk counter and nowhere
    /// else (the send path, not just the fold).
    #[test]
    fn reported_enumerated_folds_onto_the_walk_counter() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        progress.report_enumerated(7);
        let mut totals = ProgressTotals::default();
        totals.apply(&rx.try_recv().expect("one enumeration event"));
        assert_eq!(totals.enumerated_files, 7);
        assert_eq!(totals.manifest_files, 0);
    }

    /// clp-2: the phase signals are counter-free. A consumer that only
    /// folds numbers (the daemon's jobs row, the TUI footers) must see
    /// no movement at all from them.
    #[test]
    fn phase_signals_move_no_totals() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::ManifestBatch {
            files: 2,
            bytes: 64,
        });
        let before = totals;
        totals.apply(&ProgressEvent::DiffComplete);
        totals.apply(&ProgressEvent::DeleteBegin);
        assert_eq!(totals, before);
        assert!(!totals.started());
    }

    /// pfc-4 / cr-pfc2-2: a SOURCE lane completes a file when it
    /// finishes sending it and reports that file's PLANNED size. When
    /// the destination's summary reports that some of those files never
    /// landed, the reconciliation removes exactly those from the
    /// completed count, records them as failed, and replaces the byte
    /// total with the destination's — here 20, the two files that did
    /// land, against the 30 the send lane had reported. The denominator
    /// is untouched: three files were still expected.
    #[test]
    fn a_summary_reconciliation_lands_both_lanes_on_the_destination_totals() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::ManifestBatch {
            files: 3,
            bytes: 30,
        });
        for path in ["a.bin", "b.bin", "c.bin"] {
            totals.apply(&ProgressEvent::Payload {
                files: 0,
                bytes: 10,
            });
            totals.apply(&ProgressEvent::FileComplete {
                path: path.into(),
                raw: None,
            });
        }
        assert_eq!(totals.files, 3);
        assert_eq!(totals.bytes, 30);

        totals.apply(&ProgressEvent::SummaryReconciled {
            files_failed: 1,
            files_landed: 2,
            bytes_landed: 20,
        });
        assert_eq!(totals.files, 2, "only what landed is counted complete");
        assert_eq!(totals.files_failed, 1);
        assert_eq!(
            totals.bytes, 20,
            "the failed file's planned bytes are not landed bytes"
        );
        assert_eq!(totals.manifest_files, 3, "the denominator is unchanged");
    }

    /// The retraction can never drive the landed count below zero,
    /// whatever a producer reports.
    #[test]
    fn a_summary_reconciliation_saturates_at_zero() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::FileComplete {
            path: "a".into(),
            raw: None,
        });
        totals.apply(&ProgressEvent::Payload { files: 0, bytes: 7 });
        totals.apply(&ProgressEvent::SummaryReconciled {
            files_landed: 0,
            files_failed: 9,
            bytes_landed: 0,
        });
        assert_eq!(totals.files, 0);
        assert_eq!(totals.files_failed, 9);
        assert_eq!(totals.bytes, 0, "nothing landed, so no bytes did either");
    }

    /// The reporter puts the reconciliation on the one lane.
    #[test]
    fn reported_summary_reconciliation_reaches_the_lane() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        progress.report_summary_reconciled(4, 9, 512);
        assert!(matches!(
            rx.try_recv().expect("reconciliation event"),
            ProgressEvent::SummaryReconciled {
                files_failed: 4,
                files_landed: 9,
                bytes_landed: 512
            }
        ));
    }

    /// cr-ssc4-3: a pre-announcement skip never emitted a completion, so
    /// there is nothing to retract for it — the fold adopts the
    /// destination's landed count. One landed file plus one skipped file
    /// ends at 1 landed, not 0.
    #[test]
    fn a_skip_that_never_completed_does_not_retract_a_landed_file() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::ManifestBatch {
            files: 2,
            bytes: 20,
        });
        totals.apply(&ProgressEvent::Payload {
            files: 0,
            bytes: 10,
        });
        totals.apply(&ProgressEvent::FileComplete {
            path: "landed.bin".into(),
            raw: None,
        });
        // The skipped file announced nothing; the destination reports it
        // failed and exactly one file landed.
        totals.apply(&ProgressEvent::SummaryReconciled {
            files_failed: 1,
            files_landed: 1,
            bytes_landed: 10,
        });
        assert_eq!(totals.files, 1, "the landed file stays counted");
        assert_eq!(totals.files_failed, 1);
        assert_eq!(totals.bytes, 10);
    }

    /// Both phase reporters put their event on the one lane.
    #[tokio::test]
    async fn reported_phase_signals_reach_the_lane() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        progress.report_diff_complete().await;
        progress.report_delete_begin().await;
        assert!(matches!(
            rx.try_recv().expect("diff-complete signal"),
            ProgressEvent::DiffComplete
        ));
        assert!(matches!(
            rx.try_recv().expect("delete-begin signal"),
            ProgressEvent::DeleteBegin
        ));
    }

    /// cr-ecm37-3: a file whose failure may or may not have left its copy is
    /// reported so on the per-file lane — not known, never "nothing left".
    #[tokio::test]
    async fn an_unknown_leftover_is_reported_not_known() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let progress = RemoteTransferProgress::new(tx);
        let outcome = crate::remote::transfer::sink::SinkOutcome::failed_unknown("u.bin", "unseen");
        progress
            .report_file_outcome(crate::entry_name::EntryName::from("u.bin"), &outcome)
            .await;
        match rx.try_recv() {
            Ok(ProgressEvent::FileFailed { left_in_place, .. }) => assert_eq!(left_in_place, None),
            other => panic!("{other:?}"),
        }
    }

    /// Review cr-jl1b-2: the facts a job log keeps ride a bounded lane, so
    /// while its reader lags the producer waits — nothing piles up in memory
    /// and nothing is dropped — and every event still reaches the UI lane.
    #[tokio::test]
    async fn a_full_audit_lane_makes_the_producer_wait() {
        let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
        let (audit, receiver) = audit_lane(1);
        let progress = RemoteTransferProgress::new(ui_tx).with_audit(audit);
        progress.report_manifest_batch(3, 30);
        let producer = tokio::spawn(async move {
            progress.report_diff_complete().await;
            for n in 0..3 {
                progress.report_file_complete(format!("f{n}")).await;
            }
            progress.report_file_failed("g", "denied".into()).await;
            let deleting = progress.clone();
            tokio::task::spawn_blocking(move || deleting.report_deleted("old".into(), None))
                .await
                .unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !producer.is_finished(),
            "the producer ran ahead of a lane holding one event"
        );
        let mut audited = Vec::new();
        while let Some(event) = receiver.recv().await {
            audited.push(format!("{event:?}"));
        }
        producer.await.unwrap();

        assert_eq!(
            audited,
            [
                "DiffComplete",
                r#"FileComplete { path: "f0", raw: None }"#,
                r#"FileComplete { path: "f1", raw: None }"#,
                r#"FileComplete { path: "f2", raw: None }"#,
                r#"FileFailed { path: "g", reason: "denied", left_in_place: Some(false), raw: None }"#,
                r#"Deleted { path: "old", raw: None }"#,
            ]
        );
        assert_eq!(receiver.planned().get(), (3, 30));
        let mut ui = 0;
        while ui_rx.try_recv().is_ok() {
            ui += 1;
        }
        assert_eq!(ui, 7, "the UI lane still sees every event");
    }

    /// Totals saturate instead of wrapping on pathological inputs.
    #[test]
    fn totals_saturate_at_u64_max() {
        let mut totals = ProgressTotals::default();
        totals.apply(&ProgressEvent::Payload {
            files: 0,
            bytes: u64::MAX,
        });
        totals.apply(&ProgressEvent::Payload {
            files: 0,
            bytes: u64::MAX,
        });
        assert_eq!(totals.bytes, u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_accumulates_on_single_sink() {
        let sink = ByteProgressSink::new();
        sink.report(100);
        sink.report(50);
        assert_eq!(sink.load(), 150);
    }

    #[test]
    fn clones_share_underlying_counter() {
        let sink_a = ByteProgressSink::new();
        let sink_b = sink_a.clone();
        sink_a.report(10);
        sink_b.report(20);
        assert_eq!(sink_a.counter.load(Ordering::Relaxed), 30);
        assert_eq!(sink_b.counter.load(Ordering::Relaxed), 30);
    }

    #[test]
    fn from_counter_wraps_external_arc() {
        // Verifies the daemon-side construction path: an Arc
        // owned by the table row can be wrapped without copying
        // the atomic, and reports through the sink show up on
        // the original Arc.
        let counter = Arc::new(AtomicU64::new(0));
        let sink = ByteProgressSink::from_counter(Arc::clone(&counter));
        sink.report(4096);
        assert_eq!(counter.load(Ordering::Relaxed), 4096);
    }

    /// pfc-4: a contained tail failure gives back exactly the bytes it
    /// had reported live, and a withdrawal can never drive the counter
    /// below zero (the sink is shared, so a stray withdrawal must not
    /// wrap into a colossal byte count).
    #[test]
    fn withdraw_gives_bytes_back_and_never_underflows() {
        let sink = ByteProgressSink::new();
        sink.report(300);
        sink.withdraw(100);
        assert_eq!(sink.load(), 200);
        sink.withdraw(u64::MAX);
        assert_eq!(sink.load(), 0);
    }
}

// =====================================================================
// Per-stream telemetry (PR1 of the adaptive-streams work).
//
// The adaptive stream controller (added in a later PR) needs a live,
// per-stream view of throughput and write-backpressure to steer
// AIMD decisions. This module provides the lock-free counters plus a
// zero-cost `Probe` abstraction so the byte-copy hot path pays nothing
// when telemetry is off.
//
// Hot-path discipline mirrors `ByteProgressSink`: writers only do
// `Relaxed` atomic adds; a sampler task reads `snapshot()` on a timer.
// =====================================================================

/// Cache-line-aligned wrapper so independent per-stream counters never
/// share a cache line (false sharing would tax the hot path under high
/// stream counts). A local 8-line equivalent of
/// `crossbeam_utils::CachePadded`, kept here to avoid adding a
/// dependency for one type. 64 bytes covers x86-64 / aarch64 lines.
#[repr(align(64))]
#[derive(Debug, Default)]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Identifies one data-plane stream within a transfer. Stable for the
/// life of the stream; an `ADD`'d stream gets a fresh id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StreamId(pub u32);

/// Coarse lifecycle state of a single stream, stored as a `u8` atomic so
/// the sampler can read it lock-free. The controller uses it to exclude
/// draining/closed streams from marginal-gain math.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamState {
    /// Connected, handshake done, no payload written yet.
    Starting = 0,
    /// Actively transferring payloads.
    Active = 1,
    /// `stop` requested; finishing in-flight payload then closing.
    Draining = 2,
    /// `RECORD_END` emitted, socket closed.
    Closed = 3,
}

impl StreamState {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => StreamState::Active,
            2 => StreamState::Draining,
            3 => StreamState::Closed,
            _ => StreamState::Starting,
        }
    }
}

/// Lock-free per-stream counters. Cache-padded so independent streams
/// never share a cache line (false sharing would otherwise tax the hot
/// path under high stream counts). Only the owning send loop writes
/// `bytes_sent` / `write_blocked_nanos`; the sampler reads a snapshot.
#[derive(Debug)]
pub struct StreamTelemetry {
    bytes_sent: CachePadded<AtomicU64>,
    write_blocked_nanos: CachePadded<AtomicU64>,
    state: AtomicU8,
    /// Bumped each time the controller resizes; lets a stale snapshot be
    /// discarded across a resize boundary.
    generation: AtomicU64,
}

impl StreamTelemetry {
    pub fn new() -> Self {
        Self {
            bytes_sent: CachePadded::new(AtomicU64::new(0)),
            write_blocked_nanos: CachePadded::new(AtomicU64::new(0)),
            state: AtomicU8::new(StreamState::Starting as u8),
            generation: AtomicU64::new(0),
        }
    }
}

impl Default for StreamTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

/// Plain `Copy` view of a [`StreamTelemetry`], taken by the sampler each
/// tick. Decoupled from the atomics so the sampler never holds a
/// reference into the shared handle.
#[derive(Clone, Copy, Debug)]
pub struct StreamTelemetrySnapshot {
    pub id: StreamId,
    pub bytes_sent: u64,
    pub write_blocked_nanos: u64,
    pub state: StreamState,
    pub generation: u64,
}

/// Cloneable handle to one stream's telemetry, held by the send loop.
/// Clone is a cheap `Arc` bump; the increments are `Relaxed`. Mirrors
/// the `ByteProgressSink` pattern so the data plane can carry it the
/// same way it carries byte progress.
#[derive(Clone, Debug)]
pub struct StreamProbe {
    id: StreamId,
    inner: Arc<StreamTelemetry>,
}

impl StreamProbe {
    pub fn new(id: StreamId) -> Self {
        Self {
            id,
            inner: Arc::new(StreamTelemetry::new()),
        }
    }

    pub fn from_telemetry(id: StreamId, inner: Arc<StreamTelemetry>) -> Self {
        Self { id, inner }
    }

    pub fn id(&self) -> StreamId {
        self.id
    }

    /// Shared `Arc` so a sampler can hold the telemetry independently of
    /// the send loop's probe.
    pub fn telemetry(&self) -> Arc<StreamTelemetry> {
        Arc::clone(&self.inner)
    }

    /// Add `delta` bytes that just landed on the wire. `Relaxed` is
    /// sufficient: the sampler only needs eventual visibility.
    #[inline]
    pub fn record_bytes(&self, delta: u64) {
        self.inner.bytes_sent.fetch_add(delta, Ordering::Relaxed);
    }

    /// Add nanoseconds spent blocked on a socket write — the signal the
    /// controller uses to tell "link-bound" from "source-bound".
    #[inline]
    pub fn add_write_blocked(&self, nanos: u64) {
        self.inner
            .write_blocked_nanos
            .fetch_add(nanos, Ordering::Relaxed);
    }

    pub fn set_state(&self, state: StreamState) {
        self.inner.state.store(state as u8, Ordering::Relaxed);
    }

    pub fn set_generation(&self, generation: u64) {
        self.inner.generation.store(generation, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> StreamTelemetrySnapshot {
        StreamTelemetrySnapshot {
            id: self.id,
            bytes_sent: self.inner.bytes_sent.load(Ordering::Relaxed),
            write_blocked_nanos: self.inner.write_blocked_nanos.load(Ordering::Relaxed),
            state: StreamState::from_u8(self.inner.state.load(Ordering::Relaxed)),
            generation: self.inner.generation.load(Ordering::Relaxed),
        }
    }
}

/// Exact live-membership registry for per-stream telemetry.
///
/// Stream identity, rather than insertion order, is the contract: an
/// elastic-pipeline retirement names the [`StreamId`] whose probe must leave
/// the tuner view. Duplicate registration is refused without replacing the
/// probe already bound to that member.
#[derive(Debug, Default)]
pub struct StreamProbeRegistry {
    probes: HashMap<StreamId, StreamProbe>,
}

impl StreamProbeRegistry {
    /// Build a registry from a fixed initial stream set.
    ///
    /// Initial member IDs are an internal invariant, so a duplicate is a
    /// construction bug and fails immediately instead of silently replacing
    /// the first stream's telemetry.
    pub fn from_probes(probes: Vec<StreamProbe>) -> Self {
        let mut registry = Self::default();
        for probe in probes {
            let id = probe.id();
            assert!(registry.register(probe), "duplicate stream probe id {id:?}");
        }
        registry
    }

    /// Register one live member. Returns `false` on a duplicate and leaves
    /// the existing probe untouched.
    pub fn register(&mut self, probe: StreamProbe) -> bool {
        let id = probe.id();
        match self.probes.entry(id) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(probe);
                true
            }
        }
    }

    /// Remove exactly the named member's probe.
    pub fn unregister(&mut self, id: StreamId) -> Option<StreamProbe> {
        self.probes.remove(&id)
    }

    pub fn contains(&self, id: StreamId) -> bool {
        self.probes.contains_key(&id)
    }

    pub fn len(&self) -> usize {
        self.probes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.probes.is_empty()
    }

    pub fn values(&self) -> impl Iterator<Item = &StreamProbe> {
        self.probes.values()
    }
}

/// Growable per-transfer probe registry shared by the sampler and elastic
/// membership controller. The mutex is held only for a snapshot fold or one
/// exact membership update.
pub type SharedStreamProbes = Arc<Mutex<StreamProbeRegistry>>;

/// Zero-cost telemetry abstraction for the byte-copy hot path.
///
/// The send loop is generic over `P: Probe`. The associated
/// `const ACTIVE` lets the timing instrumentation (`Instant::now()`)
/// be compile-time elided for the [`NoProbe`] monomorphization: an
/// `if P::ACTIVE { … }` guarding the clock reads folds to nothing when
/// `ACTIVE == false`, and the empty `#[inline(always)]` methods emit no
/// code. The result is byte-identical codegen to the pre-telemetry hot
/// loop — the hard "zero added cost on the byte-copy hot path"
/// constraint, satisfied at compile time rather than via a runtime
/// branch.
pub trait Probe: Send + Sync + 'static {
    /// When `false`, callers must skip all instrumentation work
    /// (including clock reads) so the optimizer drops it entirely.
    const ACTIVE: bool;
    fn record_bytes(&self, delta: u64);
    fn note_write_blocked(&self, nanos: u64);
}

/// The default probe: every method is an inlined no-op and `ACTIVE`
/// is `false`, so a `DataPlaneSession<NoProbe>` send loop compiles to
/// exactly today's code.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoProbe;

impl Probe for NoProbe {
    const ACTIVE: bool = false;
    #[inline(always)]
    fn record_bytes(&self, _delta: u64) {}
    #[inline(always)]
    fn note_write_blocked(&self, _nanos: u64) {}
}

/// The instrumented probe, constructed only under adaptive mode. Wraps
/// a [`StreamProbe`] and forwards into its lock-free counters.
#[derive(Clone, Debug)]
pub struct LiveProbe(pub StreamProbe);

impl Probe for LiveProbe {
    const ACTIVE: bool = true;
    #[inline(always)]
    fn record_bytes(&self, delta: u64) {
        self.0.record_bytes(delta);
    }
    #[inline(always)]
    fn note_write_blocked(&self, nanos: u64) {
        self.0.add_write_blocked(nanos);
    }
}

/// The reason [`RemoteTransferProgress::report_file_outcome`] gives a failed
/// file whose own reason the capped failure list did not keep.
pub const REASON_NOT_KEPT: &str =
    "failed (its reason was not kept: more files in its batch failed than a report holds)";

/// How many events the audit lane holds before a producer waits.
pub const AUDIT_LANE_DEPTH: usize = 1024;

/// The sending end of an audit lane (JOB_LOGS, review cr-jl1b-2): the facts
/// a job log keeps — each file landed, sent, failed or deleted, and the
/// phase changes — on a bounded lane of their own, so a producer waits
/// while the log falls behind instead of a queue growing without bound.
/// The UI lane stays unbounded and best-effort. Planned totals are shared
/// counters, not events: they only ever add up.
#[derive(Clone)]
pub struct AuditSender {
    tx: flume::Sender<ProgressEvent>,
    planned: Arc<PlannedTotals>,
}

/// The receiving end of an audit lane; see [`audit_lane`].
pub struct AuditReceiver {
    rx: flume::Receiver<ProgressEvent>,
    planned: Arc<PlannedTotals>,
}

/// The files and bytes the destination's diff decided to send so far.
#[derive(Debug, Default)]
pub struct PlannedTotals {
    files: AtomicU64,
    bytes: AtomicU64,
    /// cancelled-record-zero-counts: the bytes the lane's producer reported
    /// moved (`Payload`) — written at the receiving end — so a run that ends
    /// before its summary knows its bytes. A shared counter, not an event.
    moved: AtomicU64,
}

impl PlannedTotals {
    pub fn get(&self) -> (u64, u64) {
        (
            self.files.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }

    /// The bytes the lane's producer reported moved so far.
    pub fn moved(&self) -> u64 {
        self.moved.load(Ordering::Relaxed)
    }
}

/// A new audit lane holding at most `capacity` events.
pub fn audit_lane(capacity: usize) -> (AuditSender, AuditReceiver) {
    let (tx, rx) = flume::bounded(capacity);
    let planned = Arc::new(PlannedTotals::default());
    (
        AuditSender {
            tx,
            planned: Arc::clone(&planned),
        },
        AuditReceiver { rx, planned },
    )
}

impl AuditReceiver {
    /// The next event; `None` once every sender is gone and the lane is
    /// drained.
    pub async fn recv(&self) -> Option<ProgressEvent> {
        self.rx.recv_async().await.ok()
    }

    pub fn planned(&self) -> Arc<PlannedTotals> {
        Arc::clone(&self.planned)
    }
}

#[derive(Clone)]
pub struct RemoteTransferProgress {
    sender: UnboundedSender<ProgressEvent>,
    /// The audit lane a job log reads, when one is attached.
    audit: Option<AuditSender>,
    /// Whether anything reads the UI lane; false for a handle made only to
    /// feed a log ([`audit_only`](Self::audit_only)).
    ui: bool,
}

/// Hand-written so option structs that carry a sink (e.g.
/// `LocalMirrorOptions`) keep their `Debug` derive without exposing
/// channel internals.
impl std::fmt::Debug for RemoteTransferProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteTransferProgress")
    }
}

impl RemoteTransferProgress {
    pub fn new(sender: UnboundedSender<ProgressEvent>) -> Self {
        Self {
            sender,
            audit: None,
            ui: true,
        }
    }

    /// A handle that feeds only a job log's audit lane (JOB_LOGS jl-2), for
    /// a run that shows no live progress: nothing reads its UI lane, and
    /// [`has_ui`](Self::has_ui) says so, so a source still prints its plain
    /// scan heartbeat.
    pub fn audit_only(audit: AuditSender) -> Self {
        let (sender, _) = tokio::sync::mpsc::unbounded_channel();
        Self {
            sender,
            audit: Some(audit),
            ui: false,
        }
    }

    /// Whether a live display reads this handle's events.
    pub fn has_ui(&self) -> bool {
        self.ui
    }

    /// Also put the per-file facts on `audit`, a bounded lane a job log
    /// reads; the reporters below then wait while it is full.
    pub fn with_audit(mut self, audit: AuditSender) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Put `event` on the audit lane, waiting while it is full.
    async fn audit(&self, event: ProgressEvent) {
        if let Some(audit) = &self.audit {
            let _ = audit.tx.send_async(event).await;
        }
    }

    /// Announce `files` more expected files (the denominator). Never
    /// adds to transferred totals.
    pub fn report_manifest_batch(&self, files: usize, bytes: u64) {
        if let Some(audit) = &self.audit {
            audit
                .planned
                .files
                .fetch_add(files as u64, Ordering::Relaxed);
            audit.planned.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        let _ = self
            .sender
            .send(ProgressEvent::ManifestBatch { files, bytes });
    }

    /// Report `files` more entries seen by the SOURCE walk (clp-1).
    /// Liveness only — not a denominator, not transferred work.
    pub fn report_enumerated(&self, files: u64) {
        let _ = self.sender.send(ProgressEvent::Enumerated { files });
    }

    /// Report a transfer delta. `bytes` is the only byte channel in
    /// the contract; `files` is nonzero only on the aggregate lane
    /// (producers with no per-file visibility — see the enum docs).
    pub fn report_payload(&self, files: usize, bytes: u64) {
        if let Some(audit) = &self.audit {
            audit.planned.moved.fetch_add(bytes, Ordering::Relaxed);
        }
        let _ = self.sender.send(ProgressEvent::Payload { files, bytes });
    }

    /// Report one finished file on the per-file lane. `path` is the
    /// source-relative wire path. Carries no bytes by construction —
    /// report those via [`report_payload`](Self::report_payload).
    pub async fn report_file_complete(&self, name: impl Into<crate::entry_name::EntryName>) {
        let name = name.into();
        let event = ProgressEvent::FileComplete {
            path: name.text,
            raw: name.raw,
        };
        if self.audit.is_some() {
            self.audit(event.clone()).await;
        }
        let _ = self.sender.send(event);
    }

    /// Report how one file's record ended on the DESTINATION: complete,
    /// or — when `outcome` holds it as a contained failure — failed, with
    /// the reason the outcome kept. A shard's outcome keeps at most
    /// [`super::sink::MAX_REPORTED_FILE_FAILURES`] reasons; a member past
    /// that is reported failed with [`REASON_NOT_KEPT`].
    pub async fn report_file_outcome(
        &self,
        name: crate::entry_name::EntryName,
        outcome: &super::sink::SinkOutcome,
    ) {
        // manifest-key-display-text: the outcome is asked of the entry by
        // its exact name — a twin of its text is another entry.
        if outcome.file_failed(&name) {
            let kept = outcome.failures.iter().find(|failure| {
                crate::entry_name::exact_of(
                    &failure.relative_path,
                    failure.raw_relative_path.as_deref(),
                ) == name.exact()
            });
            let reason = kept.map_or(REASON_NOT_KEPT, |failure| failure.reason.as_str());
            // cr-ecm37-3: and not known, where the destination could not tell.
            let left = (!outcome.left_unknown_holds(&name)).then(|| {
                kept.is_some_and(|failure| failure.left_in_place)
                    || outcome.left_in_place_holds(&name)
            });
            let reason = reason.to_string();
            self.report_file_failed_leaving(name, reason, left).await;
        } else {
            self.report_file_complete(name).await;
        }
    }

    /// Report a file that did not land on the DESTINATION — see
    /// [`ProgressEvent::FileFailed`].
    pub async fn report_file_failed(
        &self,
        name: impl Into<crate::entry_name::EntryName>,
        reason: String,
    ) {
        self.report_file_failed_leaving(name, reason, Some(false))
            .await;
    }

    /// [`report_file_failed`](Self::report_file_failed), saying whether the
    /// failure left this run's incomplete copy in place (D-2026-11-24-1).
    pub async fn report_file_failed_leaving(
        &self,
        name: impl Into<crate::entry_name::EntryName>,
        reason: String,
        left_in_place: Option<bool>,
    ) {
        let name = name.into();
        let event = ProgressEvent::FileFailed {
            path: name.text,
            reason,
            left_in_place,
            raw: name.raw,
        };
        if self.audit.is_some() {
            self.audit(event.clone()).await;
        }
        let _ = self.sender.send(event);
    }

    /// Report an entry the mirror-delete pass removed — see
    /// [`ProgressEvent::Deleted`]. Called from the pass's blocking thread,
    /// so a full audit lane blocks that thread, never a runtime worker.
    pub fn report_deleted(&self, path: String, raw: Option<Vec<u8>>) {
        if let Some(audit) = &self.audit {
            let _ = audit.tx.send(ProgressEvent::Deleted {
                path: path.clone(),
                raw: raw.clone(),
            });
        }
        let _ = self.sender.send(ProgressEvent::Deleted { path, raw });
    }

    /// TREE_FIDELITY D9 (slice 4): report an entry the source did not carry
    /// — see [`ProgressEvent::NotCarried`]. Audit lane only: the run's log
    /// names every one; what a person is shown is the summary's.
    pub async fn report_not_carried(
        &self,
        path: String,
        raw: Option<Vec<u8>>,
        kind: crate::not_carried::NotCarriedKind,
    ) {
        self.audit(ProgressEvent::NotCarried { path, raw, kind })
            .await;
    }

    /// Say how long the file of the manifest entry `header` is — see
    /// [`ProgressEvent::FileSize`]. UI lane only, and only where a display
    /// reads it.
    pub fn report_file_size(&self, header: &crate::generated::FileHeader) {
        if self.ui {
            let _ = self.sender.send(ProgressEvent::FileSize {
                path: header.relative_path.clone(),
                raw: header.raw_relative_path.clone(),
                size: header.size,
            });
        }
    }

    /// Report that the destination's diff has consumed the whole source
    /// manifest (clp-2). Phase signal only — see
    /// [`ProgressEvent::DiffComplete`].
    pub async fn report_diff_complete(&self) {
        self.audit(ProgressEvent::DiffComplete).await;
        let _ = self.sender.send(ProgressEvent::DiffComplete);
    }

    /// Report that the mirror-delete pass has started (clp-2). Phase
    /// signal only — see [`ProgressEvent::DeleteBegin`].
    pub async fn report_delete_begin(&self) {
        self.audit(ProgressEvent::DeleteBegin).await;
        let _ = self.sender.send(ProgressEvent::DeleteBegin);
    }

    /// Reconcile this end's optimistic reports against the
    /// destination's summary (pfc-4) — see
    /// [`ProgressEvent::SummaryReconciled`]. SOURCE side only, once, at
    /// the summary boundary.
    pub fn report_summary_reconciled(
        &self,
        files_failed: u64,
        files_landed: u64,
        bytes_landed: u64,
    ) {
        let _ = self.sender.send(ProgressEvent::SummaryReconciled {
            files_failed,
            files_landed,
            bytes_landed,
        });
    }
}

#[cfg(test)]
mod stream_telemetry_tests {
    use super::*;

    #[test]
    fn live_probe_accumulates_bytes_and_block_time() {
        let probe = StreamProbe::new(StreamId(7));
        let live = LiveProbe(probe.clone());
        // Drive through the Probe trait, exactly as the hot loop does.
        Probe::record_bytes(&live, 1000);
        Probe::record_bytes(&live, 500);
        Probe::note_write_blocked(&live, 250_000);
        let snap = probe.snapshot();
        assert_eq!(snap.id, StreamId(7));
        assert_eq!(snap.bytes_sent, 1500);
        assert_eq!(snap.write_blocked_nanos, 250_000);
        assert_eq!(snap.state, StreamState::Starting);
    }

    // The optimizer relies on these constants to elide the
    // instrumentation branches; pin them at compile time (a runtime
    // `assert!` on a const is a clippy `assertions_on_constants` lint).
    const _: () = assert!(!<NoProbe as Probe>::ACTIVE);
    const _: () = assert!(<LiveProbe as Probe>::ACTIVE);

    #[test]
    fn no_probe_is_inert() {
        // NoProbe must compile to a no-op; there is no observable state,
        // so the contract is simply that the trait calls type-check and
        // run without effect.
        let n = NoProbe;
        Probe::record_bytes(&n, 123);
        Probe::note_write_blocked(&n, 456);
    }

    #[test]
    fn state_and_generation_round_trip() {
        let probe = StreamProbe::new(StreamId(0));
        probe.set_state(StreamState::Draining);
        probe.set_generation(42);
        let snap = probe.snapshot();
        assert_eq!(snap.state, StreamState::Draining);
        assert_eq!(snap.generation, 42);
    }

    #[test]
    fn clones_share_counters() {
        let probe = StreamProbe::new(StreamId(1));
        let clone = probe.clone();
        probe.record_bytes(10);
        clone.record_bytes(20);
        assert_eq!(probe.snapshot().bytes_sent, 30);
        // The telemetry Arc is shared.
        let tel = probe.telemetry();
        assert!(Arc::strong_count(&tel) >= 2);
    }

    #[test]
    fn registry_refuses_duplicate_without_replacing_existing_probe() {
        let existing = StreamProbe::new(StreamId(7));
        existing.record_bytes(11);
        let duplicate = StreamProbe::new(StreamId(7));
        duplicate.record_bytes(99);

        let mut registry = StreamProbeRegistry::default();
        assert!(registry.is_empty());
        assert!(registry.register(existing));
        assert!(!registry.register(duplicate));
        assert_eq!(registry.len(), 1);

        let retained = registry
            .unregister(StreamId(7))
            .expect("the first probe remains registered");
        assert_eq!(retained.snapshot().bytes_sent, 11);
        assert!(registry.is_empty());
    }

    #[test]
    fn registry_unregisters_exact_non_tail_member() {
        let mut registry = StreamProbeRegistry::from_probes(vec![
            StreamProbe::new(StreamId(10)),
            StreamProbe::new(StreamId(20)),
            StreamProbe::new(StreamId(30)),
        ]);

        let removed = registry
            .unregister(StreamId(20))
            .expect("middle member is present");
        assert_eq!(removed.id(), StreamId(20));
        assert!(registry.contains(StreamId(10)));
        assert!(!registry.contains(StreamId(20)));
        assert!(registry.contains(StreamId(30)));
        assert_eq!(registry.len(), 2);

        let remaining: std::collections::HashSet<_> =
            registry.values().map(StreamProbe::id).collect();
        assert_eq!(
            remaining,
            std::collections::HashSet::from([StreamId(10), StreamId(30)])
        );
    }
}
