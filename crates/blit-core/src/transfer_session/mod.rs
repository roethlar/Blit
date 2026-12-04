//! Unified transfer session — the ONE block of transfer code
//! (docs/plan/ONE_TRANSFER_PATH.md, D-2026-07-05-1).
//!
//! A transfer has a SOURCE role and a DESTINATION role; which end
//! initiated and which CLI verb was used select roles, never code.
//! Both roles run the drivers below over a [`transport::FrameTransport`];
//! the wire contract they implement — phases, frame table, record
//! grammar, error semantics — is `docs/TRANSFER_SESSION.md` (otp-1).
//!
//! otp-3 scope: the role-parameterized state machine over the existing
//! engine with the in-process transport and the in-stream byte
//! carrier. The TCP data plane, daemon serving, ActiveJobs/cancel and
//! progress wiring land at otp-4; mirror otp-6; resume otp-7;
//! delegated otp-9 (see the slice list in the plan).

pub mod checkers;
mod data_plane;
pub mod dir_stat;
pub mod local;
mod need_ledger;
pub mod phase_probe;
#[cfg(all(test, unix))]
mod scope_tests;
pub mod transport;

pub use checkers::{CheckerPool, DEFAULT_CHECKERS, MAX_CHECKERS};
pub use local::{
    run_local_session, LocalCompareMode, LocalMirrorDeleteScope, LocalMirrorOptions,
    LocalMirrorSummary, TransferOutcome, DEFAULT_SINK_WORKERS,
};
pub use phase_probe::{LocalPhase, LocalPhaseProbe, LocalPhaseReport, PhaseAggregate};

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use eyre::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::copy::DEFAULT_BLOCK_SIZE;
use crate::entry_name::EntryName;
use crate::generated::transfer_frame::Frame;
use crate::generated::{
    session_error, BlockHashList, BlockTransfer, BlockTransferComplete, CapacityProfile,
    ComparisonMode, DataPlaneResize, DataPlaneResizeAck, DataPlaneResizeOp, FileData, FileHeader,
    FilterSpec, ManifestComplete, ManifestPruned, MirrorMode, NeedBatch, NeedComplete, NeedEntry,
    ResumeWindowRequest, SessionAccept, SessionError, SessionHello, SessionOpen, SourceDone,
    TarShardComplete, TarShardHeader, TransferFrame, TransferRole, TransferSummary,
};
use crate::manifest::{header_transfer_status, CompareMode, CompareOptions, FileFacts, FileStatus};
use crate::remote::transfer::diff_planner;
use crate::remote::transfer::payload::{PreparedPayload, TransferPayload};
use crate::remote::transfer::session_phase::{
    BoundSessionPhaseTrace, SessionPhaseFields, SessionPhaseRole, SessionPhaseTrace,
};
use crate::remote::transfer::sink::{FsSinkConfig, FsTransferSink, TransferSink};
use crate::remote::transfer::small_file_probe::{
    BoundSmallFileProbe, SmallFileCarrier, SmallFileProbe,
};
#[cfg(test)]
use crate::remote::transfer::source::OpenedSourceFile;
#[cfg(test)]
use crate::remote::transfer::source::SourceScan;
use crate::remote::transfer::source::{FsTransferSource, TransferSource};
use crate::remote::transfer::stall_guard::TRANSFER_STALL_TIMEOUT;
use crate::remote::transfer::tar_safety::MAX_TAR_SHARD_BYTES;
use crate::remote::transfer::{
    changed_size_reason, AbortOnDrop, FaultedPath, MembershipOutcome, RemoteTransferProgress,
    CONTROL_PLANE_CHUNK_SIZE,
};
use crate::transfer_plan::PlanOptions;
use crate::windows_metadata::DestinationMetadataVerdict;
use transport::{FrameRx, FrameTransport, FrameTx};

/// Wire-shape version, bumped on any change to the frame set or
/// grammar. THE session gate (D-2026-08-18-2): `SessionHello`
/// exchanges it and session open exact-matches it — the build id
/// rides along as information, never a veto. The discipline this
/// makes load-bearing: any wire-shape or wire-behavior change bumps
/// this constant in the same commit, or mismatched builds
/// mis-cooperate instead of refusing.
/// v2: `SessionError.relative_path` (otp-7b-2, the D-2026-07-09-1 Q2
/// fault-summary rider).
/// v3: `SessionError.Code::CHECKSUM_DISABLED` + populated
/// `FileHeader.checksum` on a `COMPARISON_MODE_CHECKSUM` session
/// (otp-10b-1 — content compare on the session).
/// v4: explicit Windows settable attributes and bounded named `$DATA`
/// descriptors/content on manifest and payload records (rel-4).
/// v5: explicit source-side Windows metadata downgrade policy.
/// v6: `TransferSummary.files_failed` + capped `failures` list — the
/// destination's per-file failure report (pfc-4, D-2026-07-30-1). The
/// delegated RPC re-states this summary in its own
/// `DelegatedPullSummary`, which carries the same field pair
/// (`remote::transfer::delegated_summary`, cr-pfc4-1) — a future
/// summary field has to land there too or the delegated topology loses
/// it.
/// v7: source-side per-file containment (SOURCE_SIDE_CONTAINMENT ssc-1,
/// D-2026-09-29-4): `TransferFrame.file_skipped` (21) and `file_end`
/// (22, `RecordEnd{ok, reason}`), `BlockTransferComplete.ok/reason`,
/// `FileHeader.raw_relative_path` (7); on the data plane a SKIP record
/// tag, length-prefixed FILE record bodies closed by a status byte, and
/// a status on BLOCK_COMPLETE. The destination tracks every granted need
/// through one ledger (Granted → Active(lane) → Completed | Failed) and
/// a record is never inferred complete from a byte count alone.
/// v8: `TransferFrame.manifest_pruned` (23, `ManifestPruned{paths}`,
/// cr-g3fix6-2): on a mirror of a filtered subset the SOURCE names every
/// entry its walk pruned because an exclude named it, before
/// `ManifestComplete`, and the DESTINATION keeps the entry its own
/// filesystem pairs with each spelling out of the deletions.
/// v9: `FilterSpec.ignore_case` (9; EXCLUDE_CASE_MATCHING slice 3,
/// D-2026-11-20-1): the run's case mode travels in the open's filter, so
/// the SOURCE's walk and the DESTINATION's deletion scope read every
/// pattern as the initiator did. An older peer would read the patterns
/// exactly and, on a mirror, delete what this side was told to keep — it
/// is refused at HELLO like any other version mismatch.
/// v10: `FilterSpec.files_from_set` (10; cr-ecm4-2, cr-ecm5-1): a list of
/// exact names is in force even when it holds no name. A contract-9 peer
/// discards the field, reads an empty list as no list, applies the
/// patterns the list overrides and, on a mirror, deletes what the list
/// kept out of scope. The field first joined contract 9 unversioned, on
/// the reasoning that no release carried that contract; a daemon built
/// from a contract-9 revision already published on the development branch
/// accepted this side and deleted a destination-only file.
/// v11: no new field — a changed RULE (cr-ecm5-5, cr-ecm6-3). Under a list
/// of exact names the DESTINATION no longer takes a directory the list
/// does not name for a deletion candidate. Which end plans a mirror's
/// deletions depends on the route, so two builds that plan them
/// differently give one command two results: a contract-10 destination,
/// handed an empty list by this build, still removed a destination-only
/// empty directory. A rule that decides what is deleted is part of the
/// contract whether or not a field carries it.
/// v12: no new field — what a `FilterSpec.files_from` entry IS (cr-ecm7-1):
/// a name's components joined by `/`, read component by component. It was
/// the text the sending host writes a path in, read as the text of a path
/// on the receiving one: a Windows list's `sub\name.txt`, a file in a
/// folder, was one name to a Linux peer — and under the name-list deletion
/// rule of v11 that peer took the unrelated destination file called
/// exactly that for the one listed. Two ends that read an entry
/// differently select different files; the reading is part of the contract.
/// v13: the utility requests answer only their own contract
/// (UTILITY_VERBS_LOCAL_PARITY slice 1, AC-11). `Du` and `Df` replace
/// `DiskUsage` and `FilesystemStats`: request names a daemon of an earlier
/// contract does not serve, each carrying the asker's contract version,
/// which the daemon compares before it reads anything
/// (`admin::same_build`). The rows changed with the names — `du` reports
/// allocated space per printed line, `df` the filesystem that holds the
/// path given.
/// v14: `Rm` replaces `Purge` (UTILITY_VERBS_LOCAL_PARITY slice 2, AC-3,
/// AC-11), by the same rule as v13 and for a sharper reason: the request
/// gained `recursive`, and a daemon that ignored the field would delete a
/// directory tree its asker never named for deletion. The reply changed
/// with the name — every entry that could not be removed, operand by
/// operand, where `Purge` answered with one count and stopped at the first
/// failure. `move`'s source removal asks through it, recursively and by
/// name.
/// v15: `FindPaths` replaces `Find` (UTILITY_VERBS_LOCAL_PARITY slice 3,
/// AC-4, AC-11), by the same rule. The request carries `find`'s tests —
/// name patterns by their bytes with their case flag, kinds, a depth — in
/// place of one glob against the relative path; the reply is the paths
/// found, in batches, and each entry that could not be read, where `Find`
/// sent a row of metadata for every entry and dropped what it could not
/// read in silence.
/// v16: the path in `Rm`, `Du`, `Df` and `FindPaths` is the operand AS
/// TYPED (cr-uv1-1) — its last separator, a final `.`, a space at either
/// end — where it was tidied by the asker first. No message changed; what
/// one means did, and the daemon acts on it: `work/.` is refused where
/// `work` was removed, `doc/` is `Not a directory` where the file `doc` was
/// unlinked. A daemon of contract 15 would tidy the path again and remove
/// what the asker never named, so the two are refused each other.
/// v17: `Rm` answers with a stream (cr-uv1-5) — each entry that could not
/// be removed, as it happens and in messages bounded by size, then
/// `RmDone` with the count. The one reply it replaces listed at most
/// 1,000 failures for an operand and flagged the rest, and held them all
/// until the end, in a message that could outgrow the transport's limit
/// after the removal had been done.
/// v18: the path in `Rm`, `Du`, `Df` and `FindPaths` has its exact bytes
/// beside it when it is not valid UTF-8 (cr-uv1-4: `raw_paths`,
/// `raw_start_path`, `raw_path`). These commands print such a name by its
/// bytes, and what they print has to be a path they take. A daemon of
/// contract 17 would read the text alone — a near-copy of the name, which
/// is another name or none.
/// v19: `SessionOpen.path` and a delegated `source_path` keep the `/` that
/// says a SOURCE was typed as a directory (cr-uv2-1), and the end that
/// holds the source refuses one that is none — or, for a move, a link to
/// one — before anything is copied. No message changed. A daemon of
/// contract 18 would drop the mark and copy the file, and the removal
/// that ends the move would then find no directory to remove.
/// v20: `FilterSpec.files_from_root` (cr-ecm11-1) — a retry's list names
/// the source ITSELF, a source that is one file, by a mark of its own. It
/// went by the file's name, which a directory put in the file's place
/// answers to with whatever it holds of that name. A peer of contract 19
/// would not read the mark and would send nothing for it.
/// v21: `SessionOpen.source_removed_after` (cr-uv3-6) — the initiator says
/// in so many words that it will remove the source when the session ends
/// well. The end holding the source read that off `require_complete_scan`
/// and refused a COPY of `link/` that asked for a complete scan. A peer
/// of contract 20 would not read the field, and would serve a move
/// through a link typed as a directory.
/// v22: `FilterSpec.files_from_exact` (cr-ecm12-1) — a retry's list says
/// that it holds exact paths. Read as a list of names, it let a source
/// that had become one file answer to the name of a child that failed,
/// and the file was written over the destination's root.
/// v23: `FilterSpec.files_from_left` (cr-ecm12-2) — the retry of an
/// `ignore_existing` session's own incomplete copies says what its list
/// is, and keeps the option on. It ran with the option off, and replaced
/// whatever stood at those paths by then. A peer of contract 22 would
/// skip every one of them as a file to keep and report it copied.
/// v24: `ManifestComplete.sent_ticket`, `RmRequest.sent_tickets`
/// (cr-uv3-1) — the removal that ends a move from a daemon presents the
/// tickets of the sessions that copied, and takes only what they sent. It
/// was a recursive removal of whatever stood at the source by then. A
/// peer of contract 23 would issue no ticket, or remove without one.
/// v25: `FilterSpec.files_from_left` means something else (cr-ecm13-1) —
/// at a listed path NOTHING that stands there is written over. A peer of
/// contract 24 would replace a file that carries the mark that contract
/// stamped on an incomplete copy; no mark is stamped or read any more.
/// v26: `TransferSummary.failed_paths_raw` (cr-ecm13-3) — the exact set of
/// failed paths gives a name that is not text by its bytes. A peer of
/// contract 25 would give its text alone, and a retry would ask for
/// another file.
/// v27: `FindPathsRequest.sizes`, `.mtimes` and `.delete`
/// (UTILITY_VERBS_LOCAL_PARITY slice 4) — `find` tests an entry's size and
/// age, and removes what it finds. A daemon of contract 26 would drop the
/// tests, and list where it was asked to delete.
/// v28: `Ls` replaces `List` (UTILITY_VERBS_LOCAL_PARITY slice 5) — the
/// listing says what its path is, gives a link as a link with where it
/// points, and is asked for names alone or for facts. A daemon of
/// contract 27 does not serve the name; one of 28 does not serve `List`.
/// v29: the account behind `ManifestComplete.sent_ticket` means more
/// (cr-uv4-1) — it holds each file as the file it was (to the nanosecond,
/// with its change time and which file it is), it is of the path its
/// session read, and it answers a removal only once the destination's
/// summary has reached the source and what did not land is struck from
/// it. No message changed. A daemon of contract 28 would let a removal
/// take a file rewritten within the second it was sent in.
/// v30: `FileFailure.left_in_place` (cr-ecm34-5) — a failure carries
/// whether it left this run's own incomplete copy, so a summary read back
/// keeps it. A daemon of contract 29 sends none, which reads as nothing
/// left.
/// v31: `FileFailure.path_shortened` (cr-ecm36-3) — a failure whose path the
/// report shortened says so, and its shortened path is never taken for a
/// file's name.
/// v32: `FileFailure.left_unknown` (cr-ecm37-3) — a failure whose
/// disposition the destination could not tell says so; a report that
/// cannot carry every such flag marks its leftover account inexact.
/// v33: `FileFailure.failed_path_at` (cr-ecm37-5) — each report entry linked
/// to its exact name in the summary's failed-path list, and read back as it.
/// v34: `Rm` and `FindPaths` follow links within the module as the local
/// `rm` and `find` do (rm-find-links-local, D-2026-11-27-5) — a link on the
/// way to a path, and a path that is a link typed with a separator after
/// it, are followed, never out of the module; a link to the module's root
/// is the root, refused — and a move's removal takes a directory only if
/// the move read it (local-move-loses-uncarried). No message changed. A
/// daemon of contract 33 would remove nothing through `link/`, refuse
/// `find alias/entry -delete`, and let a move remove every empty directory
/// of its source.
/// v35: what the default comparison means changed (TRANSFER_RULINGS T1,
/// D-2026-11-27-4) — a destination file is up to date only when its size
/// and its time, whole seconds compared exactly, are the source's; one of
/// the source's size and ANOTHER time, newer as well as older, is copied.
/// And `FileHeader.mtime_seconds` is the second the time falls in, before
/// 1970 as after (half a second before 1970 is −1, where it was 0), and
/// every second is stamped on what arrives, those at and before 1970 too.
/// No message changed. A peer of contract 34 compares by the old rule — it
/// keeps a newer destination and reports it up to date, and leaves a
/// pre-1970 file unstamped to be copied again — so the two are refused
/// each other before anything is written. The same raise marks two rules
/// that landed beside it and that a peer of contract 34 does not follow:
/// a move's removal takes a directory only where the destination has it,
/// and refuses a source put in place of the one it read (cr-r46-1,
/// cr-r46-7); and a scan reports every entry it could not read, not a
/// retry's alone, so a mirror over a source that was not read whole
/// deletes nothing (unreadable-dir-exit-0).
/// v36: what counts as delivered changed, and a failure has a kind of its
/// own (TRANSFER_RULINGS T2, D-2026-11-27-4 (2)) — one run never accounts one
/// destination file to two source names. Each file the destination vouches
/// for is claimed by its identity under the exact name it is vouched for;
/// a second name that meets a claimed file is not written and not counted:
/// it fails as a clash, `FileFailure.same_file` with both names exact
/// (`same_file_as`, `same_file_as_raw`), and every clash is carried in
/// `TransferSummary.clashes` past the 64 failures the report samples. A peer
/// of contract 35 writes the second name over the first and reports both
/// copied, and could not read the clash it was sent, so the two are refused
/// each other before anything is written. The same raise marks the rules
/// that landed after contract 35 was set, which a peer of contract 35 does
/// not follow: `rm` and `find -delete` open a module's root a name at a time
/// and hold it, count one path's links once, and `find` lists and removes a
/// link start named plainly as the link (cr-r47-1, cr-r47-2, cr-r47-3); a
/// move's removal shows its source is the one read before it looks below
/// it, and a move from a read-only module is refused when its session opens
/// (cr-r50-2, cr-r50-3); a mirror shields a failed entry by its bytes with
/// the directories above it and deletes nothing where a failure cannot be
/// named, and a time the comparison cannot read is that entry's failure
/// (cr-r50-1, cr-r50-4); a retry's targets are exact or unread and travel
/// as fields — `FileFailure.unread`, `TransferSummary.failed_paths_unread`,
/// `FilterSpec.files_from_unread` — and an entry the walk cannot look at is
/// that entry's failure (cr-r49-1, cr-r49-4, scan-entry-look-ends-run); and
/// why a daemon-to-daemon transfer could not start crosses as a field
/// (`DelegatedPullError.transport_failure`, cr-r49-5).
/// v37: the resume exchange changed (TRANSFER_RULINGS T3) — comparing is
/// bounded. The destination's hashes of what stands at a resumed file's name
/// come a window at a time (`BlockHashList.first_block`, `more`,
/// `withdrawn`): the first with the need, each later one only when the
/// source asks for it (`ResumeWindowRequest`, a new frame), and after each
/// window the source chooses to go on or to stop and send the rest as a
/// fresh copy would; the destination hashes nothing the source has not
/// asked for. A peer of contract 36 hashes the whole partial before the
/// source sends anything, sends no window it is not asked for and could not
/// read the request, so the two are refused each other before anything is
/// written. And the same raise marks what changed after 36 was set: a
/// session's end records what stood at each failed entry's place, and a
/// retry holds each entry to it — `TransferSummary.failed_paths_place`,
/// `DelegatedPullSummary.failed_paths_place`, `FilterSpec.retry_places`
/// (`FailedPlace`, `RetryPlace`, `PlaceKind`; tr-t2c) — with the places
/// list at 128 KiB and the clash list at 384 KiB, so that a summary with
/// every list full fits its frame (tr-t2e); a source's files are read
/// beneath the root it holds, and a link met on the way is that file's
/// failure (tf-2a, tf-2d); a destination's writer that meets a link come to
/// an entry's place since the comparison fails that entry alone, where it
/// ended the session (tf-2b); and a mirror removes each entry by its name
/// in the directory that holds it (tf-2c).
/// v38: an entry is known by its exact name (manifest-key-display-text,
/// D-2026-11-24-1: a display string is never an identity) — its text, and
/// its bytes where its name is not text — from the manifest to the summary.
/// Two names that are not text and show as one text (`x` + byte `80`, `x` +
/// byte `81`) are two entries: the destination's manifest intake refuses
/// only a name it has seen exactly, and every message that names an entry
/// names it exactly — `NeedEntry`, `BlockHashList`, `ResumeWindowRequest`,
/// `BlockTransfer` and `BlockTransferComplete` carry `raw_relative_path`
/// where the name is not text, and every data-plane record (FILE, SKIP, a
/// tar shard's members, BLOCK, BLOCK_COMPLETE) names its entry by its exact
/// bytes, where it named it by its text; the summaries carry the
/// removed-incomplete names that are not text by their bytes
/// (`removed_incomplete_raw`). A peer of contract 37 refuses the second of
/// two such names at intake, asks for an entry by its text alone, and reads
/// a record's name as text that must decode: the two are refused each other
/// before anything is written.
/// v39: directories are carried (TREE_FIDELITY slice 3, D1–D4, D9–D11) — an
/// entry says what it is (`FileHeader.kind`: a file, what an entry without
/// it means, or a directory), and the source's manifest names every
/// directory it carries — one something carried lies beneath, one
/// physically empty that no exclude took, one a retry asks for again as a
/// directory whose entry failed (`FilterSpec.files_from_directories`; a
/// `--files-from` line naming a folder carries none) — each after what is
/// beneath it, the source's own root last, by its exact name. A directory
/// has no payload: it is never asked for, never in a tar shard, never
/// resumed, never hashed. The destination makes each beneath the root it
/// holds, fails one where something else stands (`FileFailure.entry_kind`)
/// and replaces nothing, says which failed paths are a directory's
/// (`TransferSummary.failed_paths_kind`, for the retry), and counts
/// what it made (`TransferSummary.directories_made`; `source_empty` says
/// the manifest named nothing but the root). A mirror keeps every directory
/// the source carries; a destination directory the source has but does not
/// carry — the filter left nothing of it — is removed when nothing in it
/// is kept. A move removes a directory only one that was carried; the
/// rules move with the field. A peer of contract 38 would take a
/// directory's entry for a file of no bytes and, on a mirror, remove the
/// empty directories both sides have, so the two are refused each other
/// before anything is written.
/// v40: what is not carried is counted, said and protecting (TREE_FIDELITY
/// slice 4, D9, D10) — after its last manifest entry and before
/// `ManifestComplete`, on every session, the source sends every entry its
/// walk met below its root and did not carry that the run selects by name —
/// a link, a FIFO, a socket, a device — by its exact name and its kind
/// (`ManifestNotCarried`, a new frame, 24; `NotCarriedEntry`,
/// `NotCarriedKind`), in as many frames as it takes, each bounded; on a
/// mirror, every directory it has and did not carry besides
/// (`KeptDirectory`). The destination counts them by kind in its summary
/// (`TransferSummary.not_carried`, with a bounded sample of names,
/// `not_carried_named`; `DelegatedPullSummary` and the daemon's record
/// carry them too), and a mirror deletes nothing that stands at such a
/// name — under either delete scope, with everything in it and every
/// directory on the way to it — nor removes a directory the source has for
/// being empty. A peer of contract 39 would read none of the names and, as
/// a mirror's destination, delete what they protect, so the two are
/// refused each other before anything is written. Within it: a daemon's
/// `TransferComplete` says what its job did not carry (`not_carried`, 7),
/// and a directory the destination cannot make ends the session as
/// `DESTINATION_NOT_MADE` (11), said as which and why — it was INTERNAL.
/// v41: links are carried as links (TREE_FIDELITY slice 5, D1, D2, D5, D9,
/// D12; D-2026-11-27-4) — a Unix source's walk makes every link it meets
/// below its root an entry (`ManifestEntryKind::LINK`) that carries what it
/// holds as its bytes, the family of system that stored them and, where the
/// source knows it, whether it leads to a directory (`FileHeader.link`,
/// `LinkTarget`) — never followed, never entered, no payload: never asked
/// for, in no tar shard, never resumed, never hashed. The destination makes
/// each — after every payload has landed, so nothing of the run is written
/// through one — in the directory that holds it, held beneath its root
/// (`symlinkat`), never looking at where it leads; it fails one it cannot
/// make in a kind of its own (`FileFailure.link_failure`: not on this system
/// yet — Windows, macOS; not on this filesystem, asked once a run; a target
/// of the other family), and counts what it made
/// (`TransferSummary.links_made`; `DelegatedPullSummary`, the daemon's
/// record and `TransferComplete` carry it too). The failed paths' marks are
/// widened from whether each is a directory's to the kind of each
/// (`failed_paths_kind`, the same field and encoding: 2 is a link's). A
/// peer of contract 40 would take a link's entry for an entry of no kind it
/// carries and end the session, or, as a source, send a link as what is not
/// carried, so the two are refused each other before anything is written.
/// v42: no new field — what a source path typed without a `/` after it means
/// changed (TREE_FIDELITY D3, `tf-5e`): `SessionOpen.path` `link` names the
/// link itself — the source's one entry, a link's entry under the empty name,
/// read by its name in the directory that holds it and never followed, also
/// where it leads out of the module — and `link/` what it points to, as
/// before (cr-uv2-1's `/` is the one fact, read once by the end that holds the
/// source). The destination makes such an entry AS its root, by the root's
/// own name in the directory that holds it, and a mirror of it plans and
/// removes nothing. A source to be removed typed `link/` is refused whatever
/// the link points to. A peer of contract 41 would follow `link` and send
/// what it points to where the link was asked for (or, as a move's source,
/// refuse it), and, as a destination, take the root link's entry for a
/// directory to hold it and make the root a directory; so the two are
/// refused each other before anything is written.
pub const CONTRACT_VERSION: u32 = 42;

/// cr-g3fix6-2: ceiling on one `ManifestPruned` frame's encoded paths. The
/// pruned set scales with the excluded entries, so it rides as many frames
/// as it needs, each bounded far below tonic's 4 MiB frame decode limit
/// (the `MAX_WIRE_FAILED_PATHS_ENCODED_BYTES` discipline).
const MAX_PRUNED_FRAME_BYTES: usize = 1024 * 1024;

/// Payload chunk size on the in-stream carrier. Same unit the gRPC
/// control plane uses today; the data plane (otp-4) has its own.
const IN_STREAM_CHUNK: usize = CONTROL_PLANE_CHUNK_SIZE;

/// Manifest entries buffered per destination diff batch. Mirrors the
/// daemon push handler's `MANIFEST_CHECK_CHUNK` rationale (w4-4): the
/// per-entry check is 2+ blocking syscalls, so it runs chunked on the
/// blocking pool instead of inline per entry.
const DEST_DIFF_CHUNK: usize = 128;

/// Buffer of the in-memory pipe that feeds wire file-record bytes
/// into `FsTransferSink::write_file_stream`. Bounds destination-side
/// buffering per file record.
const FILE_RECORD_PIPE_BYTES: usize = 256 * 1024;

/// otp-7a resume bounds (review F1, D-2026-07-10-1; data-plane ceiling
/// otp-7b, D-2026-07-10-2). The in-stream carrier rides the gRPC
/// `Transfer` RPC when the daemon serves, and tonic's default 4 MiB
/// decode limit applies to every frame — so the DESTINATION's
/// block-size clamp (plan D5) must keep both resume frame shapes under
/// it. The TCP data plane carries blocks as binary records with no
/// protobuf envelope, so its ceiling is the wire record bound instead.
/// The ceiling is therefore PER CARRIER; both ends know the carrier
/// (grant present ⇒ data plane), so they agree without negotiation.
///
/// Floor: a `BlockHashList` costs 32 bytes per block, so absurdly small
/// blocks amplify — a block_size=1 list would be 32× the partial.
const MIN_RESUME_BLOCK_SIZE: usize = 64 * 1024;
/// Ceiling, in-stream carrier: one `BlockTransfer` frame carries one
/// whole block; 2 MiB of content plus the envelope stays well under the
/// 4 MiB frame limit.
const MAX_IN_STREAM_RESUME_BLOCK_SIZE: usize = 2 * 1024 * 1024;
/// Ceiling, in-stream carrier, for one `TarShardHeader` frame's encoded
/// member list (review otp-8 F2). The planner bounds a shard's CONTENT
/// bytes and file count (≤ 4096), but not the encoded size of its
/// header list — 4096 legally long relative paths can push the single
/// protobuf frame past tonic's 4 MiB decode limit. The in-stream send
/// path splits an offending shard into consecutive smaller shard
/// records under this bound (same grammar, same planner decisions —
/// only the record boundaries move). Same 2 MiB posture as the resume
/// block ceiling: content plus envelope stays well under the frame
/// limit. The data plane is unaffected (binary records, 64 MiB cap).
const MAX_IN_STREAM_TAR_HEADER_BYTES: usize = 2 * 1024 * 1024;
/// Ceiling, TCP data plane (otp-7b): binary `BLOCK` records have no
/// protobuf envelope; the bound is the receive pipeline's per-record
/// allocation cap (= the old resume path's `MAX_BLOCK_SIZE`, 64 MiB).
/// The hash list still rides the control lane as protobuf, but its
/// size is governed by the 65_536-hash cap, not by block size.
const MAX_DATA_PLANE_RESUME_BLOCK_SIZE: usize =
    crate::remote::transfer::pipeline::MAX_WIRE_BLOCK_BYTES;
/// One `BlockHashList` frame carries a partial's whole list; capped at
/// 65_536 × 32 B = 2 MiB of hashes. A partial with more blocks than
/// this degrades to the empty list — the contract's full-transfer
/// fallback (plan D1) — never an oversized frame.
const MAX_RESUME_BLOCK_HASHES: u64 = 65_536;

/// Does a partial of `dst_len` bytes get a real hash list, or the empty
/// full-transfer fallback (cap rationale above)? Pure, so the cap is
/// unit-testable without a multi-GiB fixture.
fn resume_hash_list_fits(dst_len: u64, block_size: usize) -> bool {
    dst_len.div_ceil(block_size.max(1) as u64) <= MAX_RESUME_BLOCK_HASHES
}

/// This build's session identity: `<crate version>+<git sha>[.dirty]`
/// (contract §Invariants 2). `BLIT_GIT_SHA` is emitted by build.rs;
/// "unknown" when git was unavailable at compile time. Informational
/// since D-2026-08-18-2 — it labels peers in faults and diagnostics,
/// and never decides whether a session opens (`CONTRACT_VERSION`
/// does).
pub fn session_build_id() -> &'static str {
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("BLIT_GIT_SHA"))
}

/// The identity this end presents in `SessionHello`. Defaults to the
/// real compile-time identity; tests inject mismatches.
#[derive(Debug, Clone)]
pub struct HelloConfig {
    pub build_id: String,
    pub contract_version: u32,
}

impl Default for HelloConfig {
    fn default() -> Self {
        Self {
            build_id: session_build_id().to_string(),
            contract_version: CONTRACT_VERSION,
        }
    }
}

/// Which handshake part this end plays. Orthogonal to role: all four
/// initiator/role combinations run the same state machine (contract
/// §Invariants 3).
pub enum SessionEndpoint {
    /// This end opened the transport; it sends `SessionOpen`.
    /// (Boxed: `SessionOpen` dwarfs the bare `Responder` variant.)
    Initiator { open: Box<SessionOpen> },
    /// This end answers `SessionOpen` with `SessionAccept`. Daemon
    /// module/path/read-only validation attaches here at otp-4.
    Responder,
}

impl SessionEndpoint {
    /// Convenience constructor so callers don't spell the `Box`.
    pub fn initiator(open: SessionOpen) -> Self {
        SessionEndpoint::Initiator {
            open: Box::new(open),
        }
    }
}

pub struct SourceSessionConfig {
    pub hello: HelloConfig,
    pub endpoint: SessionEndpoint,
    /// Engine planner knobs (tar/large/raw thresholds). Local to the
    /// source end — strategy selection is planner-owned and never
    /// crosses the wire (contract §Transport selection).
    pub plan_options: PlanOptions,
    /// Host to dial the granted TCP data plane on (otp-4b). The
    /// initiator connected the control plane to this host; the data
    /// plane rides the same host on the granted port (contract
    /// §Transport: the initiator always dials). `None` disables the
    /// data plane at this end — a grant then faults, since the responder
    /// is waiting to accept sockets that would never arrive.
    pub data_plane_host: Option<String>,
    /// Caller-side observability hooks (otp-10a). All default-off; the
    /// daemon SOURCE responder runs with the defaults.
    pub instruments: SourceInstruments,
}

/// Observability hooks a SOURCE-side caller can attach to its session
/// (otp-10a — the push-shaped verb's progress line and `blit move`'s
/// unreadable-scan gate ride these). Everything is inactive by default
/// unless an explicit process-level probe flag enables it; the session's
/// behavior on the wire is identical either way.
#[cfg(test)]
pub(crate) struct DialTestSample {
    delta_bytes: u64,
    blocked_ratio: f64,
    reply: tokio::sync::oneshot::Sender<DialTestObservation>,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct DialTestObservation {
    proposal: Option<crate::dial::ResizeProposal>,
    live_streams: usize,
    settled_epoch: u32,
}

#[cfg(test)]
pub(crate) type DialTestSamples = Arc<StdMutex<Option<mpsc::UnboundedReceiver<DialTestSample>>>>;

#[cfg(test)]
pub(crate) struct DialTerminalTestGate {
    entered: AtomicBool,
    changed: tokio::sync::Notify,
    release: tokio::sync::Semaphore,
}

#[cfg(test)]
impl DialTerminalTestGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        })
    }

    async fn hold(&self) {
        self.entered.store(true, Ordering::Release);
        self.changed.notify_waiters();
        self.release
            .acquire()
            .await
            .expect("terminal test gate remains open")
            .forget();
    }

    async fn wait_until_entered(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.entered.load(Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }

    fn release(&self) {
        self.release.add_permits(1);
    }
}

#[derive(Clone, Default)]
pub struct SourceInstruments {
    /// w6-1 progress events, reported exactly where the old push driver
    /// reported them: `ManifestBatch` per received need batch (the
    /// push-direction denominator — files the DESTINATION requested),
    /// `Payload`/`FileComplete` per payload sent on either carrier.
    pub progress: Option<RemoteTransferProgress>,
    /// ph-1c: fires the instant this SOURCE end receives the
    /// destination's scoring summary — the session's terminal state by
    /// contract (§Closing) — and before any teardown await. A serving
    /// daemon uses it to observe a completed session even when its
    /// dispatcher's hangup race drops the responder future
    /// mid-teardown: the initiator legitimately disconnects as soon as
    /// it has what it needs.
    pub on_terminal_summary: Option<Arc<dyn Fn(&TransferSummary) + Send + Sync>>,
    /// Shared accumulator for source paths the manifest scan could not
    /// read. The session still streams what it can and reports
    /// `ManifestComplete{scan_complete=false}`; callers that must not
    /// treat a partial transfer as success (the push verb, `blit move`)
    /// inspect this after the session returns. `None` = the session
    /// keeps its own private accumulator (unchanged behavior).
    pub unreadable: Option<Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>>,
    /// Emit `[data-plane-client]` connect traces on the data-plane
    /// sockets this SOURCE acquires (`--trace-data-plane`).
    pub trace_data_plane: bool,
    /// Low-frequency, structured session timing events used by pf-1.
    /// Disabled by default; production probes may also enable it with
    /// `BLIT_TRACE_SESSION_PHASES=1` on each endpoint.
    pub session_phase_trace: SessionPhaseTrace,
    /// End-to-end lifecycle boundaries owned by the initiating process.
    /// Responders and local sessions leave this disabled.
    pub lifecycle_trace: crate::remote::transfer::TransferLifecycleTrace,
    /// High-volume aggregate observer for otp-12 small-file attribution.
    /// Separate from the low-frequency phase trace and disabled by default.
    pub small_file_probe: SmallFileProbe,
    /// ph-5: stream count a previous run on this route settled at
    /// (`SeedRecord.workers`). Arms the sender-owned dial's accelerated
    /// ramp — ADD skips the sustain/cooldown gates while ticks stay
    /// healthy, one epoch per step on the unchanged wire. `None` = cold
    /// start (unchanged policy).
    pub stream_seed: Option<u32>,
    /// ph-5 writer: when set, every settled live stream count is
    /// mirrored here (epoch-0 negotiation and each accepted resize), so
    /// the caller can persist the final value as the route's `workers`
    /// seed after the session — the dial itself dies with the data
    /// plane.
    pub settled_streams_out: Option<Arc<std::sync::atomic::AtomicU32>>,
    /// Deterministic sample source used only by in-crate role guards. The
    /// production build has no such field and always samples live probes.
    #[cfg(test)]
    pub(crate) dial_test_samples: Option<DialTestSamples>,
    /// Pauses the SOURCE immediately after ManifestComplete is durably sent,
    /// allowing deterministic terminal resize races without production
    /// sleeps or scheduler assumptions.
    #[cfg(test)]
    pub(crate) dial_terminal_test_gate: Option<Arc<DialTerminalTestGate>>,
    /// Pauses an injected tuner after it claims a resize epoch but before it
    /// hands the proposal to the session driver. This makes the otherwise
    /// microscopic cancellation handoff deterministic in terminal tests.
    #[cfg(test)]
    pub(crate) dial_proposal_test_gate: Option<Arc<DialTerminalTestGate>>,
    /// Pauses an accepted membership change before the SOURCE publishes its
    /// dial settlement. Tests use this to prove manifest progress cannot
    /// cancel the second half of a resize acknowledgement.
    #[cfg(test)]
    pub(crate) dial_membership_test_gate: Option<Arc<DialTerminalTestGate>>,
}

pub struct DestinationSessionConfig {
    pub hello: HelloConfig,
    pub endpoint: SessionEndpoint,
    /// Host to dial the granted TCP data plane on when this end is the
    /// **initiator** (pull-equivalent, otp-5b): the DESTINATION initiator
    /// dials the SOURCE responder's granted sockets on the same host it
    /// reached the control plane on (contract §Transport: the initiator
    /// always dials). `None` — or a DESTINATION responder, which binds
    /// rather than dials — falls back to the in-stream carrier. Symmetric
    /// with [`SourceSessionConfig::data_plane_host`].
    pub data_plane_host: Option<String>,
    /// Capacity this byte receiver advertises and enforces. `None` snapshots
    /// [`crate::dial::local_receiver_capacity`] once at session start. Tests
    /// and constrained callers may supply a lower honest receiver limit; the
    /// same profile drives the wire advertisement, epoch-0 floor, and resize
    /// admission in either connection layout.
    pub receiver_capacity: Option<CapacityProfile>,
    /// Caller-side observability hooks (otp-10b-2). All default-off unless
    /// the caller or daemon responder attaches its own instruments. Symmetric
    /// with [`SourceSessionConfig::instruments`].
    pub instruments: DestinationInstruments,
    /// otp-11: the LOCAL byte-carrier. When set, this destination
    /// applies needed files in-process through the local sink instead
    /// of requesting them from the source — no payload byte rides any
    /// transport. Process-local config with no wire representation:
    /// only [`local::run_local_session`] (which holds BOTH roots in
    /// this process) can construct a [`local::LocalApply`], so no wire
    /// peer can ever select it. `None` (every remote caller and the
    /// daemon responder) keeps the wire carriers exactly as before.
    pub local_apply: Option<local::LocalApply>,
}

/// Observability hooks a DESTINATION-side caller can attach to its
/// session (otp-10b-2 — the pull-shaped verb's progress line rides
/// these; `byte_progress` predates them, otp-9a). Everything is inactive
/// by default unless an explicit process-level probe flag enables it; the
/// session's behavior on the wire is identical either way.
#[derive(Clone, Default)]
pub struct DestinationInstruments {
    /// w6-1 progress events from this end's receive side:
    /// `ManifestBatch` per NeedBatch emitted (the pull-direction
    /// denominator — files this DESTINATION requested, the same
    /// files-to-transfer semantic the push verb reports),
    /// `Payload`/`FileComplete` per record received on either carrier.
    pub progress: Option<RemoteTransferProgress>,
    /// Live byte counter for this DESTINATION's writes (otp-9a). The
    /// session sink reports applied payload bytes against it — the same
    /// `ByteProgressSink` contract the old drivers used, so a caller
    /// that owns a jobs row (the delegated dst daemon, otp-9) can watch
    /// bytes land while the session runs. `None` = no reporting.
    pub byte_progress: Option<crate::remote::transfer::ByteProgressSink>,
    /// Emit `[data-plane-client]` connect traces on the data-plane
    /// sockets this DESTINATION initiator dials (`--trace-data-plane`).
    /// A DESTINATION responder accepts rather than dials; the flag is
    /// inert there.
    pub trace_data_plane: bool,
    /// Low-frequency, structured session timing events used by pf-1.
    /// Kept separate from the per-file `trace_data_plane` output so the
    /// observer does not dominate a small-file timing run.
    pub session_phase_trace: SessionPhaseTrace,
    /// End-to-end lifecycle boundaries owned by the initiating process.
    /// Responders and local sessions leave this disabled.
    pub lifecycle_trace: crate::remote::transfer::TransferLifecycleTrace,
    /// High-volume aggregate observer for otp-12 small-file attribution.
    /// Separate from the low-frequency phase trace and disabled by default.
    pub small_file_probe: SmallFileProbe,
    /// ph-1c: fires the instant this DESTINATION end finalizes its own
    /// scoring summary (it IS the scorer — contract §Closing), before
    /// the summary frame send. See
    /// [`SourceInstruments::on_terminal_summary`] for why a serving
    /// daemon needs a terminal signal that survives the dispatcher's
    /// hangup race.
    pub on_terminal_summary: Option<Arc<dyn Fn(&TransferSummary) + Send + Sync>>,
    /// The data-plane receive stall limit, shortened by in-crate guards so
    /// they cross it without wall-clock waits (D-2026-11-27-1). The
    /// production build has no such field and always uses
    /// `TRANSFER_STALL_TIMEOUT`.
    #[cfg(test)]
    pub(crate) stall_limit: Option<std::time::Duration>,
}

/// Observability hooks for either role a serving responder may assume.
/// The initiator's declared role selects exactly one side; keeping both in
/// one value lets daemon dispatchers attach one jobs row before `SessionOpen`
/// reveals whether this process will send or receive the payload.
#[derive(Clone, Default)]
pub struct ResponderInstruments {
    pub source: SourceInstruments,
    pub destination: DestinationInstruments,
}

/// cancel-has-no-kind: the words a daemon tells a cancelled transfer in —
/// for people only; the kind is `SessionError{CANCELLED}`, the delegated
/// error's `cancelled`, a record's `cancelled`.
pub const CANCELLED_WORDS: &str = "cancelled on the daemon";

/// A session-terminating fault: either end refusing, aborting, or
/// catching the peer in a protocol violation. Carried as the error
/// payload of the drivers' `eyre::Report`s — downcast to inspect the
/// wire code.
#[derive(Debug, Clone)]
pub struct SessionFault {
    pub code: session_error::Code,
    pub message: String,
    /// Both build ids on BUILD_MISMATCH so the operator sees exactly
    /// which end is stale (contract §Errors).
    pub local_build_id: String,
    pub peer_build_id: String,
    /// True when the peer already knows about this fault — it sent
    /// the `SessionError` frame itself, or this end already emitted
    /// one. Drivers must not send another.
    pub peer_notified: bool,
    /// otp-7b-2 (D-2026-07-09-1 Q2 rider): the file this fault
    /// concerns, when one is known — a mid-record read/write failure
    /// names its file so the end-of-operation summary can, too.
    /// Carried on the wire (`SessionError.relative_path`), so BOTH
    /// ends can name it, wherever the fault originated. Structured
    /// identity, never scraped from the message.
    pub relative_path: Option<String>,
    /// review otp-10a F5: the `io::ErrorKind` of the underlying I/O
    /// failure, when this fault stringified a report that carried one.
    /// `SessionFault` replaces the original error chain as the
    /// drivers' error payload, which would otherwise strip the signal
    /// the retry classifier (`remote::retry::is_retryable`) keys on —
    /// a mid-transfer socket reset must stay retryable under
    /// `--retry`. Local evidence only: faults received from the peer
    /// (`from_wire`) carry `None`.
    pub io_kind: Option<std::io::ErrorKind>,
    /// cancelled-record-zero-counts: what the DESTINATION had done when it
    /// ended the session before its end (`SessionError.so_far`) — carried
    /// on the wire, so the initiator's record keeps it.
    pub so_far: Option<crate::generated::AccountSoFar>,
}

impl SessionFault {
    fn new(code: session_error::Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            local_build_id: String::new(),
            peer_build_id: String::new(),
            peer_notified: false,
            relative_path: None,
            io_kind: None,
            so_far: None,
        }
    }

    /// Capture the underlying `io::ErrorKind` from the report this
    /// fault is about to replace (review otp-10a F5). Call at every
    /// site that stringifies an eyre chain into a fault.
    fn with_io_kind_from(mut self, report: &eyre::Report) -> Self {
        // retry-not-on-refused: by the one reading of a chain's I/O kind,
        // which also reads the HTTP/2 client's own errors — a stream over
        // a broken connection hid its I/O error from a search for
        // `io::Error` alone.
        self.io_kind = report.chain().find_map(crate::remote::retry::io_kind_in);
        self
    }

    /// Attach the file identity this fault concerns (otp-7b-2).
    fn with_path(mut self, relative_path: impl Into<String>) -> Self {
        self.relative_path = Some(relative_path.into());
        self
    }

    /// otp-7b-2, the D-2026-07-09-1 Q2 rider's mechanism: the
    /// END-OF-OPERATION summary block a reporting CLI appends after a
    /// faulted transfer — naming the affected file and suggesting a
    /// re-run to converge — or `None` when the fault names no file
    /// (nothing to converge on; the plain fault line suffices). The
    /// otp-10 verb switch prints this; until then the session-client
    /// tests pin its content.
    ///
    /// resume-push-cut-leaves-no-partial (a pull): it says nothing of the
    /// file's incomplete copy, which this fault does not know the fate of;
    /// a front end that knows the run's `--resume` says it with
    /// [`Self::end_of_operation_summary_for`]. It said "partial data at the
    /// destination is preserved" of every fault, and a write without
    /// `--resume` — or, until that fix, any wire write — had removed it.
    pub fn end_of_operation_summary(&self) -> Option<String> {
        self.summary_with("re-run the same command to converge")
    }

    /// [`Self::end_of_operation_summary`] for a run whose `--resume` is
    /// `resume` — what it says of the file is true whatever became of its
    /// incomplete copy: with `--resume` the same command sends only what is
    /// still missing of it (all of it, if nothing was kept); without, the
    /// same command copies it again.
    pub fn end_of_operation_summary_for(&self, resume: bool) -> Option<String> {
        self.summary_with(if resume {
            "the same command with --resume sends only what is still missing of it"
        } else {
            "re-run the same command to copy it again"
        })
    }

    fn summary_with(&self, next: &str) -> Option<String> {
        let path = self.relative_path.as_deref()?;
        // "" is the single-file-root transfer's identity (the root IS
        // the file) — render it as such rather than a blank name
        // (review 7b-2 G1).
        // names-raw-on-terminal: said for people — the name and the
        // message as every message for people shows them.
        let shown = crate::transfers::failures::failed_name(path, None);
        Some(format!(
            "transfer aborted: {}\naffected file: {shown} — {next}",
            crate::shown::text(&self.message)
        ))
    }

    fn protocol_violation(message: impl Into<String>) -> Self {
        Self::new(session_error::Code::ProtocolViolation, message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(session_error::Code::Internal, message)
    }

    /// retry-not-on-refused: the peer's stream ended with no word from it —
    /// no `SessionError`, no summary. A daemon that means to refuse says
    /// so in a frame; one that went away mid-session is an early end of
    /// the connection, as a fact `--retry` reads.
    fn closed(message: impl Into<String>) -> Self {
        let mut fault = Self::internal(message);
        fault.io_kind = Some(std::io::ErrorKind::UnexpectedEof);
        fault
    }

    fn read_only(message: impl Into<String>) -> Self {
        Self::new(session_error::Code::ReadOnly, message)
    }

    /// Public constructor for a caller-side refusal (e.g. the daemon's
    /// [`OpenResolver`] mapping a `tonic::Status` to a `SessionError`
    /// code). blit-core stays free of `tonic::Status`, so the caller
    /// picks the wire code.
    pub fn refusal(code: session_error::Code, message: impl Into<String>) -> Self {
        Self::new(code, message)
    }

    fn from_wire(err: SessionError) -> Self {
        Self {
            code: session_error::Code::try_from(err.code)
                .unwrap_or(session_error::Code::SessionErrorUnspecified),
            message: err.message,
            // The peer reports its view: its "local" is our peer.
            local_build_id: err.peer_build_id,
            peer_build_id: err.local_build_id,
            peer_notified: true,
            // Explicit wire presence (review 7b-2 G1): "" is the valid
            // identity of a single-file-root transfer, not absence.
            relative_path: err.relative_path,
            // Peer-reported fault: no local I/O evidence (review
            // otp-10a F5 — io_kind is local-transport testimony only).
            io_kind: None,
            so_far: err.so_far,
        }
    }

    fn to_wire(&self) -> SessionError {
        SessionError {
            code: self.code as i32,
            message: self.message.clone(),
            local_build_id: self.local_build_id.clone(),
            peer_build_id: self.peer_build_id.clone(),
            relative_path: self.relative_path.clone(),
            so_far: self.so_far,
        }
    }
}

impl fmt::Display for SessionFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            // Mend 4: what happened at the destination, in its own words —
            // the code is for a program, and is no word for people.
            session_error::Code::DestinationNotMade => f.write_str(&self.message),
            code => write!(f, "session {}: {}", code.as_str_name(), self.message),
        }
    }
}

impl std::error::Error for SessionFault {}

/// mirror-list-deletes-unlisted (`docs/plan/LIST_JOBS.md` slice 1): a
/// mirror was asked to take a list of files. A list chooses what is
/// copied; a mirror deletes what its source does not hold, so a mirror
/// read through a list deleted every destination file the list did not
/// name — under `--delete-scope all` the whole destination when no line
/// matched — and exited as if it had done what it was asked. Refused
/// wherever a mirror can be started — the local session, the client's
/// push and pull, the delegated request, a daemon asked by any client —
/// before anything is read, copied or deleted.
///
/// A list of any kind is refused, the exact paths of a retry included: no
/// retry asks for a mirror (a mirror's retry, in the run or by `blit jobs
/// retry`, is a copy of the files that failed and deletes nothing), so a
/// mirror that comes with one was not asked for by blit, and a peer
/// cannot get past the refusal by calling its list a retry's.
///
/// Typed, so a caller tells the refusal by what it is: a front end, a
/// test, the delegated handler. A daemon that refuses a session for it
/// sends it as a `PROTOCOL_VIOLATION` at OPEN, in these words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorListRefusal;

impl fmt::Display for MirrorListRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "mirror does not take --files-from: a list chooses files, and a mirror would \
             delete what it does not name. Use copy --files-from to copy the listed files.",
        )
    }
}

impl std::error::Error for MirrorListRefusal {}

/// LIST_JOBS slice 2: a transfer was asked to read a list of names — a
/// `--files-from` list's lines — as its selection. A list is resolved now,
/// once, on the machine that holds the source, into the exact entries of a
/// saved job; the transfer is given those entries, and never reads a list's
/// lines again. Between two local paths that is built; with a daemon at
/// either end it is not yet (LIST_JOBS slice 3), and the old reading may not
/// remain as a second way in. Refused wherever a transfer can be started —
/// the local session, the client's push and pull, the delegated request, a
/// daemon asked by any client — before anything is read or copied.
///
/// A retry's list is not this: it is exact paths that failed
/// (`FilterSpec.files_from_exact`), as a retry has always been made.
///
/// Typed, so a caller tells the refusal by what it is. A daemon that
/// refuses a session for it sends it as a `PROTOCOL_VIOLATION` at OPEN, in
/// these words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListLinesRefusal;

impl fmt::Display for ListLinesRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "--files-from is taken between two local paths only, for now: a list is resolved on \
             the machine that holds the source into a saved job, and a daemon does not resolve \
             one yet. Nothing was read or copied. Copy with the list between two local paths, \
             or copy without a list.",
        )
    }
}

impl std::error::Error for ListLinesRefusal {}

/// Whether `open` asks the transfer to read a list of names — a list that
/// is not a retry's exact paths ([`ListLinesRefusal`]).
fn open_lists_names(open: &SessionOpen) -> bool {
    open.filter
        .as_ref()
        .is_some_and(crate::remote::transfer::operation_spec::spec_lists_names)
}

/// Whether `open` asks for a mirror together with a list of files — the
/// combination [`MirrorListRefusal`] refuses. A mirror deletes only when
/// `mirror_enabled` is set, whatever `mirror_kind` says.
fn open_mirrors_a_list(open: &SessionOpen) -> bool {
    open.mirror_enabled
        && open
            .filter
            .as_ref()
            .is_some_and(crate::remote::transfer::operation_spec::spec_holds_a_list)
}

/// [`open_mirrors_a_list`] as the refusal a responder sends at OPEN.
fn refuse_a_listed_mirror(open: &SessionOpen) -> std::result::Result<(), SessionFault> {
    if open_mirrors_a_list(open) {
        return Err(SessionFault::protocol_violation(
            MirrorListRefusal.to_string(),
        ));
    }
    // LIST_JOBS slice 2: nor a list of names, on any verb.
    if open_lists_names(open) {
        return Err(SessionFault::protocol_violation(
            ListLinesRefusal.to_string(),
        ));
    }
    Ok(())
}

/// Downcast a driver-internal error back to its fault, wrapping
/// non-fault failures (fs errors, planner errors, transport failures)
/// as INTERNAL — an end that aborts says why before closing. A
/// [`FaultedPath`] marker anywhere in the chain (otp-7b-2) becomes the
/// fault's structured file identity, so per-file read/write failures
/// keep naming their file across the eyre boundary.
fn fault_from_report(report: eyre::Report) -> SessionFault {
    match report.downcast::<SessionFault>() {
        Ok(fault) => fault,
        Err(other) => {
            // TREE_FIDELITY slice 4, mend 4: a directory the destination
            // could not make is said as what happened — which one, and why
            // — by its type, never as an internal error with the writer's
            // words around it ("writing payload: creating directory …").
            let fault = match other
                .downcast_ref::<crate::remote::transfer::faulted_path::DestinationNotMade>()
            {
                Some(not_made) => SessionFault::new(
                    session_error::Code::DestinationNotMade,
                    format!("{not_made}: {}", not_made.error),
                ),
                None => SessionFault::internal(format!("{other:#}")),
            };
            // review otp-10a F5: stringifying the chain would strip the
            // io::ErrorKind the retry classifier keys on — carry it.
            let fault = fault.with_io_kind_from(&other);
            match other.downcast_ref::<FaultedPath>() {
                Some(FaultedPath(path)) => fault.with_path(path.clone()),
                None => fault,
            }
        }
    }
}

fn frame(f: Frame) -> TransferFrame {
    TransferFrame { frame: Some(f) }
}

fn error_frame(fault: &SessionFault) -> TransferFrame {
    frame(Frame::Error(fault.to_wire()))
}

/// Short frame identifier for protocol-violation messages.
fn frame_name(f: &Option<Frame>) -> &'static str {
    match f {
        Some(Frame::Hello(_)) => "SessionHello",
        Some(Frame::Open(_)) => "SessionOpen",
        Some(Frame::Accept(_)) => "SessionAccept",
        Some(Frame::ManifestEntry(_)) => "ManifestEntry",
        Some(Frame::ManifestComplete(_)) => "ManifestComplete",
        Some(Frame::NeedBatch(_)) => "NeedBatch",
        Some(Frame::NeedComplete(_)) => "NeedComplete",
        Some(Frame::BlockHashes(_)) => "BlockHashList",
        Some(Frame::FileBegin(_)) => "FileBegin",
        Some(Frame::FileData(_)) => "FileData",
        Some(Frame::TarShardHeader(_)) => "TarShardHeader",
        Some(Frame::TarShardChunk(_)) => "TarShardChunk",
        Some(Frame::TarShardComplete(_)) => "TarShardComplete",
        Some(Frame::Block(_)) => "BlockTransfer",
        Some(Frame::BlockComplete(_)) => "BlockTransferComplete",
        Some(Frame::Resize(_)) => "DataPlaneResize",
        Some(Frame::ResizeAck(_)) => "DataPlaneResizeAck",
        Some(Frame::SourceDone(_)) => "SourceDone",
        Some(Frame::Summary(_)) => "TransferSummary",
        Some(Frame::Error(_)) => "SessionError",
        Some(Frame::FileSkipped(_)) => "FileSkipped",
        Some(Frame::FileEnd(_)) => "FileEnd",
        Some(Frame::ManifestPruned(_)) => "ManifestPruned",
        Some(Frame::ResumeWindow(_)) => "ResumeWindowRequest",
        Some(Frame::ManifestNotCarried(_)) => "ManifestNotCarried",
        None => "empty frame",
    }
}

fn complement(role: TransferRole) -> TransferRole {
    match role {
        TransferRole::Source => TransferRole::Destination,
        TransferRole::Destination => TransferRole::Source,
        TransferRole::Unspecified => TransferRole::Unspecified,
    }
}

/// Build a `SessionError` frame with the given code and message — the
/// wire form an end sends to tell its peer why it is aborting. Public
/// so the daemon dispatcher can emit `CANCELLED` when a `CancelJob`
/// fires mid-session (the session future is aborted by the select and
/// cannot send it itself — otp-4a review F1); blit-core stays the one
/// owner of the frame grammar. The build-id fields are left empty:
/// they are only meaningful for `BUILD_MISMATCH`.
pub fn session_error_frame(code: session_error::Code, message: impl Into<String>) -> TransferFrame {
    session_error_frame_so_far(code, message, None)
}

/// [`session_error_frame`] from a DESTINATION that ends the session before
/// its end, with what it had done so far (cancelled-record-zero-counts).
pub fn session_error_frame_so_far(
    code: session_error::Code,
    message: impl Into<String>,
    so_far: Option<crate::generated::AccountSoFar>,
) -> TransferFrame {
    frame(Frame::Error(SessionError {
        code: code as i32,
        message: message.into(),
        local_build_id: String::new(),
        peer_build_id: String::new(),
        relative_path: None,
        so_far,
    }))
}

/// Per-role capability check of the operation a `SessionOpen`
/// describes. otp-3 refuses what later slices implement rather than
/// silently ignoring it (fail-fast; contract §Errors).
type OpenValidator = dyn Fn(&SessionOpen) -> std::result::Result<(), SessionFault> + Send + Sync;

/// The local endpoint a Responder resolves a received `SessionOpen`
/// to. The daemon maps the wire module name + path here; a test can
/// hand a fixed root with no module semantics via
/// [`DestinationTarget::Fixed`] instead.
#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    /// Absolute local root this end targets.
    pub root: PathBuf,
    /// TREE_FIDELITY D12 (slice 2): that root as the resolver reached it, by
    /// descriptor and held, for this end to read beneath when it is the
    /// SOURCE — never by `root`'s path looked up again. `None`: held from
    /// `root` when the source is made.
    pub source_root: Option<std::sync::Arc<crate::rooted::SourceRoot>>,
    /// TREE_FIDELITY D12 (slice 2): that root as the resolver reached it, by
    /// descriptor and held, for this end to write beneath when it is the
    /// DESTINATION ([`crate::copy::Within::reach_within`]) — never beneath
    /// what `root`'s path names later. `None`: held from `root` when the
    /// destination is made.
    pub destination_root: Option<std::sync::Arc<crate::copy::Within>>,
    /// Whether the resolved module forbids writes. A DESTINATION
    /// responder refuses `READ_ONLY`; a SOURCE responder (otp-5,
    /// daemon-send) does not care — reading a read-only module is fine.
    pub read_only: bool,
}

/// Async callback a Responder uses to turn a received (and
/// capability-validated) `SessionOpen` into its local endpoint. It
/// lives caller-side — the daemon resolves modules and maps its own
/// `tonic::Status` errors to [`SessionFault`], so blit-core stays free
/// of module/Status types. A returned fault (unknown module,
/// containment failure) becomes a `SessionError` at OPEN, never a
/// silent close (contract §Phase state machine).
pub type OpenResolver = dyn Fn(
        &SessionOpen,
    )
        -> Pin<Box<dyn Future<Output = std::result::Result<ResolvedEndpoint, SessionFault>> + Send>>
    + Send
    + Sync;

/// Where a DESTINATION driver writes. `Fixed` is a root known up front
/// (an initiator's own local root, or a test's temp dir). `Resolve`
/// defers to a caller callback that maps the received `SessionOpen` to
/// a local root — the daemon path, where the root depends on the wire
/// module name and so can only be resolved mid-handshake (after HELLO,
/// before SessionAccept). A `Resolve` target is meaningful only on a
/// Responder; an Initiator always knows its own root.
///
/// TREE_FIDELITY D12 (slice 2): `Held` is a root known up front that its
/// caller judged and HELD where it judged it
/// ([`crate::copy::Within::reach_within`]) — a daemon pulling from another
/// daemon, whose destination its module holds: written beneath that hold,
/// never beneath what the path names by the time the session writes, as
/// [`ResolvedEndpoint::destination_root`] is for a served destination.
pub enum DestinationTarget {
    Fixed(PathBuf),
    Held(PathBuf, std::sync::Arc<crate::copy::Within>),
    Resolve(Box<OpenResolver>),
}

/// A root known up front, held by nothing: [`DestinationTarget::Fixed`].
impl From<PathBuf> for DestinationTarget {
    fn from(root: PathBuf) -> Self {
        Self::Fixed(root)
    }
}

/// Where a SOURCE responder reads from. Symmetric with
/// [`DestinationTarget`]: `Fixed` is a source known up front (an
/// initiator's own tree, or a test), `Resolve` defers to the same
/// [`OpenResolver`] the destination path uses to map a received
/// `SessionOpen`'s module name to a local root, from which a
/// [`FsTransferSource`] is built inside blit-core (so callers stay free
/// of the concrete source type, exactly as `run_destination` builds its
/// sink from `dst_root`). A `Resolve` target is meaningful only on a
/// Responder; an Initiator always knows its own source. Used by
/// [`run_responder`] for the daemon-as-SOURCE (pull-equivalent, otp-5).
pub enum SourceResponderTarget {
    Fixed(Arc<dyn TransferSource>),
    Resolve(Box<OpenResolver>),
}

/// What a served session produced, tagged by which role the responder
/// played. `run_responder` dispatches on the initiator's declared role,
/// so the caller (the daemon) learns after the fact which half ran.
pub enum ResponderOutcome {
    /// The initiator was SOURCE; this end received (push-equivalent).
    Destination(DestinationOutcome),
    /// The initiator was DESTINATION; this end sent (pull-equivalent).
    Source(TransferSummary),
}

/// otp-7a: whether this open negotiates the resume block phase. One
/// reading, both roles and both validators — the flag is in the open, so
/// resume runs identically whichever end initiated (plan D6).
fn resume_negotiated(open: &SessionOpen) -> bool {
    open.resume.as_ref().is_some_and(|r| r.enabled)
}

fn source_open_validator(open: &SessionOpen) -> std::result::Result<(), SessionFault> {
    // mirror-list-deletes-unlisted: the SOURCE refuses too. On a pull the
    // end that deletes is the asker, and an asker of an earlier build
    // would delete what the list does not name.
    refuse_a_listed_mirror(open)?;
    // otp-6a: filters are honored on the source scan (see
    // `source_send_half`). Validate the globs here so a malformed pattern
    // from a peer is refused at OPEN — peer-notified on the responder —
    // rather than faulting mid-scan once bytes are already moving.
    if let Some(filter) = open.filter.as_ref() {
        if *filter != FilterSpec::default() {
            crate::remote::transfer::operation_spec::filter_from_spec(filter.clone())
                .map_err(|e| SessionFault::protocol_violation(format!("invalid filter: {e:#}")))?;
        }
    }
    Ok(())
}

fn destination_open_validator(open: &SessionOpen) -> std::result::Result<(), SessionFault> {
    // otp-6b: mirror is executed on the DESTINATION (the end that owns the
    // dest tree). An enabled mirror needs a concrete scope; reject the
    // contradictory "enabled but OFF/unspecified kind" combination here.
    if open.mirror_enabled {
        let kind = MirrorMode::try_from(open.mirror_kind).unwrap_or(MirrorMode::Unspecified);
        if !matches!(kind, MirrorMode::FilteredSubset | MirrorMode::All) {
            return Err(SessionFault::protocol_violation(
                "mirror_enabled requires mirror_kind FILTERED_SUBSET or ALL",
            ));
        }
    }
    // mirror-list-deletes-unlisted: a mirror takes no list, whoever asks.
    refuse_a_listed_mirror(open)?;
    // The dest enumerates its tree through this filter when scoping a
    // FilteredSubset mirror, so its globs must be valid — validate at OPEN
    // (peer-notified refusal), symmetric with `source_open_validator`.
    if let Some(filter) = open.filter.as_ref() {
        if *filter != FilterSpec::default() {
            crate::remote::transfer::operation_spec::filter_from_spec(filter.clone())
                .map_err(|e| SessionFault::protocol_violation(format!("invalid filter: {e:#}")))?;
        }
    }
    Ok(())
}

/// Flips an abort flag when dropped, so a blocking-pool pass whose
/// awaiting future is dropped (client disconnect, CancelJob) stops at
/// its next flag check instead of running to completion behind a dead
/// session. Introduced for the mirror delete pass (review otp-9b F2);
/// the destination diff's hash chunks share it (review otp-10b-1 F3).
struct AbortFlagOnDrop(Arc<AtomicBool>);
impl Drop for AbortFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Operator policy a serving responder applies to every session it
/// accepts (otp-10a F3 / otp-10b-1). The daemon fills it per session from
/// its runtime config. Where the session arrived is its transport's
/// ([`transport::FrameTransport::local_addr`], cr-r47-5): every responder
/// reads it there, the daemon's and an embedder's alike.
#[derive(Clone, Copy, Default)]
pub struct ResponderPolicy {
    /// `--force-grpc-data`: never grant a TCP data plane — every
    /// served session rides the in-stream carrier regardless of what
    /// the initiator asked for.
    pub force_in_stream: bool,
    /// `--no-server-checksums`: refuse `COMPARISON_MODE_CHECKSUM`
    /// opens with `CHECKSUM_DISABLED` instead of hashing (or silently
    /// degrading the compare).
    pub refuse_checksum_compare: bool,
}

/// Outcome of the HELLO + OPEN phases.
struct Negotiated {
    open: SessionOpen,
    /// The responder's reply. The SOURCE initiator reads
    /// `accept.data_plane` to decide dial-vs-in-stream (otp-4b).
    accept: SessionAccept,
    /// The write root a Responder's [`OpenResolver`] produced from the
    /// received open, if one was supplied; `None` for an Initiator or a
    /// fixed-root Responder (the caller supplies the root then).
    resolved_root: Option<PathBuf>,
    /// TREE_FIDELITY D12: the resolver's own hold of that root, for a
    /// SOURCE Responder to read beneath ([`ResolvedEndpoint::source_root`]).
    resolved_source: Option<std::sync::Arc<crate::rooted::SourceRoot>>,
    /// TREE_FIDELITY D12: the resolver's own hold of that root, for a
    /// DESTINATION Responder to write beneath
    /// ([`ResolvedEndpoint::destination_root`]).
    resolved_destination: Option<std::sync::Arc<crate::copy::Within>>,
    /// The bound data-plane listener + credentials a DESTINATION
    /// Responder prepared before its `SessionAccept` (otp-4b). `None`
    /// on an Initiator, or when the responder granted no data plane
    /// (in-stream carrier). Consumed by the DESTINATION accept loop.
    responder_data_plane: Option<data_plane::ResponderDataPlane>,
}

fn bind_session_phase_trace(
    trace: SessionPhaseTrace,
    negotiated: &Negotiated,
    endpoint_role: SessionPhaseRole,
) -> Option<BoundSessionPhaseTrace> {
    let session_token = negotiated_session_token(negotiated)?;
    let initiator_role = match TransferRole::try_from(negotiated.open.initiator_role).ok()? {
        TransferRole::Source => SessionPhaseRole::Source,
        TransferRole::Destination => SessionPhaseRole::Destination,
        TransferRole::Unspecified => return None,
    };
    trace
        .or_from_env()
        .bind(session_token, endpoint_role, initiator_role)
}

fn negotiated_session_token(negotiated: &Negotiated) -> Option<&[u8]> {
    negotiated
        .responder_data_plane
        .as_ref()
        .map(data_plane::ResponderDataPlane::session_token)
        .or_else(|| {
            negotiated
                .accept
                .data_plane
                .as_ref()
                .map(|grant| grant.session_token.as_slice())
        })
}

fn establishment_outcome(err: &eyre::Report) -> crate::remote::transfer::TransferLifecycleOutcome {
    crate::remote::transfer::outcome_for_report(err)
}

fn bind_small_file_probe(
    probe: SmallFileProbe,
    negotiated: &Negotiated,
    endpoint_role: SessionPhaseRole,
) -> Option<BoundSmallFileProbe> {
    let session_token = negotiated_session_token(negotiated);
    let initiator_role = match TransferRole::try_from(negotiated.open.initiator_role).ok()? {
        TransferRole::Source => SessionPhaseRole::Source,
        TransferRole::Destination => SessionPhaseRole::Destination,
        TransferRole::Unspecified => return None,
    };
    let carrier = if session_token.is_some() {
        SmallFileCarrier::Tcp
    } else {
        SmallFileCarrier::InStream
    };
    probe
        .or_from_env()
        .bind(session_token, endpoint_role, initiator_role, carrier)
}

async fn finish_small_file_probe(probe: Option<&BoundSmallFileProbe>) {
    let Some(probe) = probe.cloned() else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || probe.finish()).await;
}

async fn flush_session_phase_trace(trace: Option<&BoundSessionPhaseTrace>) {
    let Some(trace) = trace.cloned() else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || trace.flush()).await;
}

/// HELLO both ways, exact match on `contract_version` and nothing else
/// (D-2026-08-18-2, superseding D-2026-07-05-2's same-build refusal):
/// peers speaking the same protocol version cooperate whatever builds
/// they were compiled from. First frame each direction; no ordering
/// between the two directions. Factored out so a serving end
/// (`run_responder`) can exchange HELLO, then read the OPEN and
/// dispatch on the declared role before running a role driver.
async fn exchange_hello(transport: &mut FrameTransport, hello: &HelloConfig) -> Result<()> {
    transport
        .send(frame(Frame::Hello(SessionHello {
            build_id: hello.build_id.clone(),
            contract_version: hello.contract_version,
        })))
        .await?;

    let peer_hello = match expect_frame(transport).await? {
        Frame::Hello(h) => h,
        other => {
            return Err(notify_and_wrap(
                transport,
                SessionFault::protocol_violation(format!(
                    "expected SessionHello, got {}",
                    frame_name(&Some(other))
                )),
            )
            .await)
        }
    };

    // Contract version is the whole gate; build ids are reported for
    // diagnosis only (D-2026-08-18-2). The fault KEEPS the
    // `BuildMismatch` wire tag: tag numbers are on the wire, enum
    // names are not, so renaming it would break peers that already
    // decode it.
    if peer_hello.contract_version != hello.contract_version {
        let fault = SessionFault {
            code: session_error::Code::BuildMismatch,
            message: format!(
                "contract version mismatch (D-2026-08-18-2): local v{} vs peer v{} \
                 (builds: local {}, peer {})",
                hello.contract_version,
                peer_hello.contract_version,
                hello.build_id,
                peer_hello.build_id,
            ),
            local_build_id: hello.build_id.clone(),
            peer_build_id: peer_hello.build_id.clone(),
            peer_notified: false,
            relative_path: None,
            io_kind: None,
            so_far: None,
        };
        return Err(notify_and_wrap(transport, fault).await);
    }
    Ok(())
}

/// The responder half of establish AFTER the `SessionOpen` is read:
/// complement check, `validate_open`, endpoint resolution, data-plane
/// prepare, and `SessionAccept`. Factored out so both `establish` (which
/// reads the open then calls this) and `run_responder` (which reads the
/// open, dispatches on the declared role, then calls this with the
/// resolved local role) share one implementation. Sends the refusal
/// `SessionError` itself; returned faults are `peer_notified`.
async fn responder_finish(
    transport: &mut FrameTransport,
    open: SessionOpen,
    local_role: TransferRole,
    validate_open: &OpenValidator,
    resolve_open: Option<&OpenResolver>,
    policy: &ResponderPolicy,
    local_receiver_capacity: Option<&CapacityProfile>,
) -> Result<Negotiated> {
    // The initiator declares ITS role; this responder end must
    // hold the complement.
    let declared = TransferRole::try_from(open.initiator_role).unwrap_or(TransferRole::Unspecified);
    if declared != complement(local_role) {
        return Err(notify_and_wrap(
            transport,
            SessionFault::protocol_violation(format!(
                "initiator declared role {} but this responder is {}",
                declared.as_str_name(),
                local_role.as_str_name()
            )),
        )
        .await);
    }
    // otp-10b-1: an operator who disabled server-side checksum hashing
    // refuses a content-compare session outright — the session never
    // silently degrades a `--checksum` request to a weaker compare.
    if policy.refuse_checksum_compare && open.compare_mode == ComparisonMode::Checksum as i32 {
        return Err(notify_and_wrap(
            transport,
            SessionFault::new(
                session_error::Code::ChecksumDisabled,
                "checksum comparison is disabled on this daemon \
                 (--no-server-checksums / server_checksums_enabled = false)",
            ),
        )
        .await);
    }
    if let Err(fault) = validate_open(&open) {
        // Refusal is a SessionError instead of SessionAccept,
        // never a silent close (contract §Phase state machine).
        return Err(notify_and_wrap(transport, fault).await);
    }
    // Responder endpoint resolution (otp-4): map the wire
    // module/path to a local root and enforce read-only, both
    // BEFORE SessionAccept so a refusal replaces the accept
    // (never follows it). The resolver is caller-supplied
    // (daemon module lookup); a fixed-root responder passes
    // None and resolves nothing here.
    let (resolved_root, resolved_source, resolved_destination) = match resolve_open {
        Some(resolve) => match resolve(&open).await {
            Ok(resolved) => {
                // A read-only module is fatal here only for a
                // DESTINATION (it would write); a SOURCE
                // responder (otp-5, daemon-send) reads happily —
                // save for a move's, whose source would be removed:
                // the daemon's resolver refuses that one itself
                // (cr-r50-3).
                if local_role == TransferRole::Destination && resolved.read_only {
                    return Err(notify_and_wrap(
                        transport,
                        SessionFault::read_only("destination module is read-only".to_string()),
                    )
                    .await);
                }
                (
                    Some(resolved.root),
                    resolved.source_root,
                    resolved.destination_root,
                )
            }
            Err(fault) => return Err(notify_and_wrap(transport, fault).await),
        },
        None => (None, None, None),
    };
    // Data plane (otp-4b/5b): a responder binds a TCP listener and grants
    // it, unless the initiator requested the in-stream carrier or the bind
    // fails (grant-less accept ⇒ in-stream fallback). This is role-agnostic
    // (otp-5b): the RESPONDER binds+accepts and the INITIATOR dials, while
    // byte direction is set by role — a DESTINATION responder accepts+
    // receives (push, otp-4b), a SOURCE responder accepts+sends (pull,
    // otp-5b). The bound listener travels in `Negotiated.responder_data_plane`
    // and is consumed by whichever role's driver runs.
    //
    // The listener binds the local address of the connection this
    // session's frames arrived on (`FrameTransport::local_addr`: the daemon
    // passes tonic's `Request::local_addr()`) on a port the system picks —
    // so a daemon bound to one address serves the data plane on that
    // address only, and one bound to every address serves it on the one
    // its client reached — never on every address. With no such address
    // (a transport that rides no connection, or one whose address is not
    // known) it grants none and the session rides the in-stream carrier
    // (cr-r47-5: the direct responder bound the loopback whatever its
    // peer was, and granted a port a remote peer could not reach).
    //
    // otp-7b: resume sessions ride the data plane too — block records
    // travel as binary BLOCK/BLOCK_COMPLETE records on the sockets (the
    // otp-7a in-stream frames remain the fallback carrier), so the grant
    // is no longer suppressed for a resume session.
    let receiver_capacity = if local_role == TransferRole::Destination {
        local_receiver_capacity
    } else {
        open.receiver_capacity.as_ref()
    };
    let responder_data_plane = if open.in_stream_bytes || policy.force_in_stream {
        None
    } else if let Some(control_local) = transport.local_addr() {
        data_plane::prepare_responder_data_plane(control_local, receiver_capacity).await
    } else {
        log::warn!(
            "session control connection has no local address to open a data plane on, \
             using in-stream carrier"
        );
        None
    };
    let accept = SessionAccept {
        // The byte RECEIVER advertises capacity at session
        // open (D-2026-06-20-1/-2); consumed by the dial when
        // the data plane lands (otp-4b).
        receiver_capacity: local_receiver_capacity.cloned(),
        // Grant present ⇒ TCP data plane; absent ⇒ in-stream.
        data_plane: responder_data_plane.as_ref().map(|dp| dp.grant()),
    };
    transport.send(frame(Frame::Accept(accept.clone()))).await?;
    Ok(Negotiated {
        open,
        accept,
        resolved_root,
        resolved_source,
        resolved_destination,
        responder_data_plane,
    })
}

/// HELLO + OPEN/ACCEPT, one implementation both roles call (otp-3
/// scoping requirement). Sends the refusal `SessionError` itself when
/// it detects the fault locally; returned faults are `peer_notified`.
async fn establish(
    transport: &mut FrameTransport,
    hello: &HelloConfig,
    endpoint: &SessionEndpoint,
    local_role: TransferRole,
    validate_open: &OpenValidator,
    // Consulted only on the Responder branch, after the received open
    // passes `validate_open` and before SessionAccept. `None` = the
    // caller supplies the root itself (Initiator, or fixed-root test).
    resolve_open: Option<&OpenResolver>,
    local_receiver_capacity: Option<&CapacityProfile>,
) -> Result<Negotiated> {
    exchange_hello(transport, hello).await?;

    match endpoint {
        SessionEndpoint::Initiator { open } => {
            let open = open.as_ref().clone();
            transport
                .send(frame(Frame::Open(Box::new(open.clone()))))
                .await?;
            let accept = match expect_frame(transport).await? {
                Frame::Accept(a) => a,
                other => {
                    return Err(notify_and_wrap(
                        transport,
                        SessionFault::protocol_violation(format!(
                            "expected SessionAccept, got {}",
                            frame_name(&Some(other))
                        )),
                    )
                    .await)
                }
            };
            Ok(Negotiated {
                open,
                accept,
                resolved_root: None,
                resolved_source: None,
                resolved_destination: None,
                responder_data_plane: None,
            })
        }
        SessionEndpoint::Responder => {
            let open = match expect_frame(transport).await? {
                Frame::Open(o) => *o,
                other => {
                    return Err(notify_and_wrap(
                        transport,
                        SessionFault::protocol_violation(format!(
                            "expected SessionOpen, got {}",
                            frame_name(&Some(other))
                        )),
                    )
                    .await)
                }
            };
            // Direct-responder establish (an embedder's served session,
            // the in-process role suite): no daemon config in scope —
            // permissive policy. The data plane opens where the
            // transport's connection arrived, as the daemon's does, and
            // not at all where the transport knows no address (cr-r47-5).
            // (A local session never reaches the bind: it asks for the
            // in-stream carrier, over a pair that has no address.)
            responder_finish(
                transport,
                open,
                local_role,
                validate_open,
                resolve_open,
                &ResponderPolicy::default(),
                local_receiver_capacity,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn establish_traced(
    transport: &mut FrameTransport,
    hello: &HelloConfig,
    endpoint: &SessionEndpoint,
    local_role: TransferRole,
    validate_open: &OpenValidator,
    resolve_open: Option<&OpenResolver>,
    local_receiver_capacity: Option<&CapacityProfile>,
    lifecycle_trace: &crate::remote::transfer::TransferLifecycleTrace,
) -> Result<Negotiated> {
    use crate::remote::transfer::TransferLifecycleOutcome;

    lifecycle_trace.record("session_establish_begin", None);
    match establish(
        transport,
        hello,
        endpoint,
        local_role,
        validate_open,
        resolve_open,
        local_receiver_capacity,
    )
    .await
    {
        Ok(negotiated) => {
            if let Some(token) = negotiated_session_token(&negotiated) {
                lifecycle_trace.attach_session_token(token);
            }
            lifecycle_trace.record(
                "session_establish_end",
                Some(TransferLifecycleOutcome::Success),
            );
            Ok(negotiated)
        }
        Err(err) => {
            lifecycle_trace.record("session_establish_end", Some(establishment_outcome(&err)));
            Err(err)
        }
    }
}

/// Receive one frame during establish; peer errors and closes become
/// terminal faults. grpc-carrier-no-stall-limit: the frame is owed — a
/// peer answers the opening at once — so a link silent past the stall
/// limit ends the session as stalled.
async fn expect_frame(transport: &mut FrameTransport) -> Result<Frame> {
    match transport.recv_owed().await? {
        Some(TransferFrame {
            frame: Some(Frame::Error(err)),
        }) => Err(eyre::Report::new(SessionFault::from_wire(err))),
        Some(TransferFrame { frame: Some(f) }) => Ok(f),
        Some(TransferFrame { frame: None }) => Err(eyre::Report::new(
            SessionFault::protocol_violation("frame with empty oneof"),
        )),
        None => Err(eyre::Report::new(SessionFault::closed(
            "peer closed during session establish",
        ))),
    }
}

/// Send the fault to the peer (best effort), mark it notified, and
/// wrap it for return.
async fn notify_and_wrap(transport: &mut FrameTransport, mut fault: SessionFault) -> eyre::Report {
    let _ = transport.send(error_frame(&fault)).await;
    fault.peer_notified = true;
    eyre::Report::new(fault)
}

// ---------------------------------------------------------------------------
// SOURCE driver
// ---------------------------------------------------------------------------

/// Events the source's receive half forwards to its send half. The
/// channel is unbounded but bounded by construction: every `Need`
/// consumes a distinct sent-manifest entry (unknown or repeated paths
/// fault the session), so the queue never exceeds the source's own
/// manifest size — the contract's bounded-buffering rule holds.
enum SourceEvent {
    Need(FileHeader),
    /// A resume-flagged need (otp-7a). The send half HOLDS it until the
    /// destination's `BlockHashList` for the same path arrives — the
    /// contract's RELIABLE ordering guarantee: no byte of a resume file
    /// moves before its hash list.
    ResumeNeed(FileHeader),
    /// The destination's block hashes for a held resume need (otp-7a).
    BlockHashes(BlockHashList),
    NeedComplete,
    /// The destination's acknowledgement of one ADD or REMOVE epoch. The
    /// send half applies the accepted membership change through the common
    /// SOURCE data plane and settles the live dial from the actual count.
    ResizeAck(DataPlaneResizeAck),
    /// The destination's summary, boxed as its frame carries it: it is the
    /// largest event by far (TREE_FIDELITY slice 4 grew it again), and
    /// comes once.
    Summary(Box<TransferSummary>),
    Fault(SessionFault),
}

/// The receive half's event sender, mirroring every `Fault` onto a
/// `watch` signal as it is queued. The in-stream send path races this
/// signal against its (potentially blocked) record sends — review otp-8
/// F1: a peer fault (CANCELLED above all) must interrupt a send half
/// stuck inside `reader.read()`/`tx.send()`, exactly as the data-plane
/// drain's `recv_peer_fault` arm does for socket sends. The mpsc queue
/// still carries the fault for the between-send paths; the watch is a
/// non-consuming side channel, so mid-send `Need`s stay queued.
struct SourceEventSender {
    tx: mpsc::UnboundedSender<SourceEvent>,
    fault_signal: watch::Sender<Option<SessionFault>>,
}

impl SourceEventSender {
    fn send(&self, event: SourceEvent) -> Result<(), mpsc::error::SendError<SourceEvent>> {
        if let SourceEvent::Fault(fault) = &event {
            let _ = self.fault_signal.send(Some(fault.clone()));
        }
        self.tx.send(event)
    }
}

/// Resolves to the peer/receive-half fault the moment one is signalled;
/// never resolves otherwise (the racing send future decides the
/// outcome, mirroring `recv_peer_fault`'s closed-channel posture).
async fn peer_fault_signalled(signal: &mut watch::Receiver<Option<SessionFault>>) -> SessionFault {
    loop {
        if let Some(fault) = signal.borrow_and_update().clone() {
            return fault;
        }
        if signal.changed().await.is_err() {
            // Sender dropped without ever signalling a fault: stay
            // pending so the send future's own result decides.
            std::future::pending::<()>().await;
        }
    }
}

/// ci-win-stack-budget: the future `make` builds, built in this function's
/// own frame and boxed there, so that the caller's poll frame holds a pointer
/// to it and not the future itself (tests/stack_budget.rs).
///
/// A debug build gives every temporary of a function a place of its own in
/// that function's frame. `Box::pin(callee(..)).await` written in a caller
/// lays the whole of `callee`'s future out in the CALLER's frame before it is
/// moved to the heap — and `callee(..).await`, twice over (the future, then
/// what `IntoFuture` makes of it) — and the caller's frame is on the stack
/// for as long as the caller is polled, under every frame below it. Built
/// here, the future's bytes are on the stack only while this call lasts.
pub(crate) fn boxed_apart<F: Future>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(make())
}

/// Run the SOURCE role of one transfer session over `transport`.
/// Returns the destination-computed `TransferSummary` (contract: the
/// end that wrote the bytes is the end that attests to them).
pub async fn run_source(
    cfg: SourceSessionConfig,
    transport: FrameTransport,
    source: Arc<dyn TransferSource>,
) -> Result<TransferSummary> {
    use crate::remote::transfer::TransferLifecycleOutcome;

    let mut transport = transport;
    let lifecycle_trace = cfg.instruments.lifecycle_trace.clone();
    if let SessionEndpoint::Initiator { open } = &cfg.endpoint {
        // Own-config coherence: a source initiator declares SOURCE.
        let declared = TransferRole::try_from(open.initiator_role);
        if declared != Ok(TransferRole::Source) {
            eyre::bail!("run_source initiator must declare TRANSFER_ROLE_SOURCE in SessionOpen");
        }
        // mirror-list-deletes-unlisted: refused as itself, before any frame.
        if open_mirrors_a_list(open) {
            return Err(eyre::Report::new(MirrorListRefusal));
        }
        // LIST_JOBS slice 2: nor a list of names.
        if open_lists_names(open) {
            return Err(eyre::Report::new(ListLinesRefusal));
        }
        if let Err(fault) = source_open_validator(open) {
            eyre::bail!("run_source initiator config unsupported: {fault}");
        }
    }

    let negotiated = establish_traced(
        &mut transport,
        &cfg.hello,
        &cfg.endpoint,
        TransferRole::Source,
        &source_open_validator,
        // run_source only ever resolves nothing: a SOURCE *initiator*
        // owns its own root, and a SOURCE *responder* driven directly
        // (the in-process role suite) is handed a Fixed source. The
        // daemon SOURCE responder resolves module→root inside
        // `run_responder`, not here (otp-5).
        None,
        None,
        &lifecycle_trace,
    )
    .await?;

    // win-1: the session body is boxed so a caller polling `run_source`
    // (a push, or one role of a local session) holds a pointer to it.
    // ci-win-stack-budget: and built apart, so that this frame does not hold
    // it either.
    let (plan_options, data_plane_host, instruments) =
        (cfg.plan_options, cfg.data_plane_host, cfg.instruments);
    let result = boxed_apart(|| {
        drive_source(
            plan_options,
            data_plane_host,
            instruments,
            negotiated,
            transport,
            source,
        )
    })
    .await;
    lifecycle_trace.record(
        "session_body_return",
        Some(if result.is_ok() {
            TransferLifecycleOutcome::Success
        } else {
            TransferLifecycleOutcome::Error
        }),
    );
    result
}

/// The SOURCE session body after establish: spawn the receive half,
/// run the send half, and map a fault to a peer-notified report. Shared
/// by [`run_source`] (initiator or direct-responder) and
/// [`run_responder`] (the daemon SOURCE responder), so the send/receive
/// choreography is single-sourced.
/// cr-ssc6-1: the requested paths of a `files_from`-scoped scan that the
/// walk did not put on the manifest, each as a `source:` failure. A path
/// the scan recorded as unreadable keeps that reason; one it never saw
/// is missing. Bounded by the same encoded budget as the summary's
/// failed-path list; the overflow is returned as a count.
///
/// cr-ecm7-1: and the lines of the list that name no entry at all
/// (`unnamed`), which no scan can find — reported the same way, by the
/// text they were written in.
///
/// cr-ecm9-3: a source that IS one file is sent under the empty path, and
/// listed by its own name (`sole_name`, the source's base name). The two
/// are the same file: listed and sent, it was reported missing all the
/// same — the copy wrote it and the run ended with exit 2.
/// The name a list of NAMES has for a source that is one file: the
/// source's own last name (cr-ecm9-3). A list of exact paths — a retry's —
/// has none (cr-ecm12-1): there the file sent under the empty path is the
/// source itself and accounts for no path below it.
/// A manifest entry's name by its own bytes (cr-ecm14-1): the exact ones
/// when it is not text, its text's otherwise. Two entries of one text are
/// two names here.
/// manifest-key-display-text: the exact name a need names its entry by.
fn entry_exact(entry: &NeedEntry) -> &[u8] {
    crate::entry_name::exact_of(&entry.relative_path, entry.raw_relative_path.as_deref())
}

/// The exact name a list of a resumed file's hashes names its entry by.
fn list_exact(list: &BlockHashList) -> &[u8] {
    crate::entry_name::exact_of(&list.relative_path, list.raw_relative_path.as_deref())
}

/// How a message names an entry, for a person: its text, and its bytes
/// where its name is not text (two such names can show as one text).
fn shown_wire_name(text: &str, raw: Option<&[u8]>) -> String {
    match raw {
        Some(raw) => format!("{text} [bytes {}]", crate::raw_name::escape_raw(raw)),
        None => text.to_string(),
    }
}

fn own_name(header: &FileHeader) -> &[u8] {
    match header.raw_relative_path.as_deref() {
        Some(raw) if !raw.is_empty() => raw,
        _ => header.relative_path.as_bytes(),
    }
}

fn sole_name_of(root: &Path, exact: bool) -> Option<String> {
    if exact {
        return None;
    }
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

///
/// cr-ecm14-1: `scanned` is every name the walk put on the manifest, EACH
/// BY ITS OWN BYTES ([`own_name`]). What was asked for is looked up there
/// by its own bytes too. It was looked up by its text in the manifest's
/// map of texts — where `dup` and the byte `FF` and `dup` and U+FFFD are
/// one key: with the first gone from the source, the second answered for
/// it, and the retry reported nothing missing.
/// cr-ssc6-1, cr-ecm37-2, cr-ecm38-1: a scoped (retry) scan's failures, each
/// recorded with the identity the scan gave it — a raw name by its bytes, a
/// text path, or a list entry that names no file, by its text — and known as
/// such: none is on the manifest, whose texts name the rest of the failures
/// afterwards (`named_raw`), so none is named from it. Named from it, a
/// requested `dup` + U+FFFD that had vanished took the bytes of `dup` + byte
/// `FF`, a file of that spelling the retry had sent. Recorded by its text's
/// bytes instead (cr-ecm37-2), a text was a raw name: a list entry `.` that
/// names no file of a single-file source was retried as the source itself,
/// and off Linux, where no raw name is taken, a text name was dropped.
fn record_scan_failures(
    contained: &mut crate::remote::transfer::sink::SinkOutcome,
    failures: &[crate::generated::FileFailure],
) {
    for failure in failures {
        let failure = crate::remote::transfer::sink::FileFailure::from_wire(failure);
        // cr-r49-1: and whether it is an entry the scan could not read, as
        // the scan said it.
        contained.record_scan_failure(
            failure.relative_path,
            failure.raw_relative_path,
            failure.reason,
            failure.unread,
        );
    }
}

/// unreadable-dir-exit-0: the failures a scan's walk found, for
/// `ManifestComplete.scan_failures` — every scan's, not a retry's alone.
///
/// Unscoped, each entry the scan could not read is a failure of its own,
/// named exactly: a directory it could not read (nothing below it was
/// sent), a file gone when opened, a file whose Windows metadata could not
/// be read. Before this the list was sent for a retry's scan only, and an
/// unreadable directory was a warning: `copy` exited 0 without what it
/// held. A walk error that names no entry is counted with the dropped, as
/// a failure no name is given for — the count stays exact.
///
/// Scoped (a retry, cr-ssc6-1), each requested path the walk did not put
/// on the manifest, as before — save an entry the retry reads again
/// (cr-r49-1: one the run's scan could not read, which the list's filter
/// reads by the run's own rules, `FileFilter::allows_entry`), accounted
/// for by what of it the manifest holds. And each entry the walk could not
/// read below such an entry is a failure of its own.
///
/// cr-r49-4: `read` is the walk's own account of the entries the retry
/// reads again ([`SourceScan::reread_seen`]): each one it came to — a
/// directory whose listing it read unless `unreadable` names it there, a
/// file it looked at. Such an entry is accounted for, whatever it holds —
/// nothing, an empty directory, only what the run's rules leave out — and
/// what below it could not be read is that entry's failure alone, not its
/// parent's too. It was judged by what the manifest held below it, and by
/// a second look at the disk for one that held nothing: a directory freed
/// during the wait that held only an empty directory was called missing,
/// and one whose one child still could not be read failed twice. `None`
/// (a source whose walk says nothing of it) falls back to what the
/// manifest holds. An error the walk could place nowhere
/// ([`UnreadableKind::Unplaced`]) is counted on every scan, a retry's too:
/// it was dropped there, and a retry whose walk met one ended with no
/// failure.
///
/// [`SourceScan::reread_seen`]: crate::remote::transfer::source::SourceScan::reread_seen
/// [`UnreadableKind::Unplaced`]: crate::remote::transfer::source::UnreadableKind::Unplaced
///
/// cr-r49-1: each failure says whether it is an entry the scan could not
/// read (`FileFailure.unread`) — a directory it could not list — so that
/// the retry reads it again by the run's own rules and asks for every
/// other as the exact path it is. Of a retry's list, only the entries it
/// reads again (`unread_targets`) are accounted for by what lies below
/// them, and only below them is what could not be read a failure: an
/// exact path admits nothing below it, and neither does a list of names
/// (`--files-from`), so what could not be read below one of its lines
/// hides nothing it selected, save a listed path, which is reported
/// itself.
/// unreadable-dir-exit-0: for people, how much of the source a scan could
/// not read, with the first entry named: `1 entry could not be read:
/// locked (source: cannot read this directory: …)`.
fn unread_entries(complete: &ManifestComplete) -> String {
    let count =
        (complete.scan_failures.len() as u64).saturating_add(complete.scan_failures_dropped);
    let first = complete
        .scan_failures
        .first()
        .map(|failure| format!(": {} ({})", failure.relative_path, failure.reason))
        .unwrap_or_default();
    match count {
        0 => "unreadable paths".to_string(),
        1 => format!("1 entry could not be read{first}"),
        n => format!("{n} entries could not be read, the first{first}"),
    }
}

/// TREE_FIDELITY D9 (slice 4, mend 1): `scope`, the names a list asked for,
/// without those the walk met there and did not carry — each by its exact
/// bytes, as [`requested_but_unscanned`] reads a requested name. Those are
/// accounted for: said as what is not carried, never as missing (LIST_JOBS
/// rule 5: skipped, said why, exit 2).
fn without_what_was_not_carried(
    mut scope: HashSet<PathBuf>,
    not_carried: &[crate::generated::NotCarriedEntry],
) -> HashSet<PathBuf> {
    if not_carried.is_empty() {
        return scope;
    }
    let passed_over: HashSet<&[u8]> = not_carried
        .iter()
        .map(|entry| {
            entry
                .raw_relative_path
                .as_deref()
                .unwrap_or(entry.relative_path.as_bytes())
        })
        .collect();
    scope.retain(|requested| {
        let own = crate::raw_name::raw_relative_bytes(requested)
            .unwrap_or_else(|| crate::path_posix::relative_path_to_posix(requested).into_bytes());
        !passed_over.contains(own.as_slice())
    });
    scope
}

#[allow(clippy::too_many_arguments)]
fn requested_but_unscanned(
    scope: Option<&HashSet<PathBuf>>,
    unread_targets: &HashSet<PathBuf>,
    unnamed: &[String],
    scanned: &HashSet<Vec<u8>>,
    sole_name: Option<&str>,
    unreadable: &[crate::remote::transfer::source::Unreadable],
    read: Option<&HashSet<Vec<u8>>>,
) -> (Vec<crate::generated::FileFailure>, u64) {
    let mut report = ScanFailureReport::default();
    let Some(scope) = scope else {
        // Every entry the walk could not read, in a deterministic order.
        let mut entries: Vec<&crate::remote::transfer::source::Unreadable> =
            unreadable.iter().collect();
        entries.sort_by(|a, b| (a.name(), &a.path).cmp(&(b.name(), &b.path)));
        for entry in entries {
            if entry.name().is_none() {
                report.dropped += 1;
                continue;
            }
            report.push(
                entry.path.clone(),
                entry.raw.clone().unwrap_or_default(),
                format!("source: {}", entry.reason),
                entry.kind.reads_again(),
            );
        }
        return (report.out, report.dropped);
    };
    // The one file a single-file source sent, by the name a list has for it.
    let sole_sent = sole_name.filter(|_| scanned.contains(&b""[..]));
    // Deterministic report order, whatever the set's iteration order.
    // cr-ecm13-3: each with the exact bytes of its name where that is not
    // text. A requested name that was not found was reported by its text
    // alone; the retry after that asked for the text — another name.
    let mut requested: Vec<(String, Vec<u8>, Option<&PathBuf>, bool)> = scope
        .iter()
        .map(|requested| {
            (
                crate::path_posix::relative_path_to_posix(requested),
                crate::raw_name::raw_relative_bytes(requested).unwrap_or_default(),
                Some(requested),
                unread_targets.contains(requested),
            )
        })
        .filter(|(rel, raw, _, _)| {
            let own: &[u8] = if raw.is_empty() { rel.as_bytes() } else { raw };
            !scanned.contains(own) && Some(rel.as_str()) != sole_sent
        })
        .chain(
            unnamed
                .iter()
                .map(|text| (text.clone(), Vec::new(), None, false)),
        )
        .collect();
    requested.sort();
    requested.dedup();
    // cr-r49-1: the entries the list reads again, each by its own bytes;
    // the empty path is the mark for the source itself and holds nothing
    // below it here.
    let reread: Vec<Vec<u8>> = scope
        .iter()
        .filter(|requested| unread_targets.contains(*requested))
        .map(|requested| {
            let rel = crate::path_posix::relative_path_to_posix(requested);
            crate::raw_name::raw_relative_bytes(requested).unwrap_or_else(|| rel.into_bytes())
        })
        .filter(|own| !own.is_empty())
        .collect();
    for (rel, raw_relative_path, _, unread) in requested {
        let own: Vec<u8> = if raw_relative_path.is_empty() {
            rel.as_bytes().to_vec()
        } else {
            raw_relative_path.clone()
        };
        // cr-ecm35-8: the scan's own entry for this path, by the path — a
        // prefix of a message found another file's (`a (backup)` for `a`).
        // cr-ecm36-4: and by its bytes — two names of one text are two
        // entries, and one's reason is not the other's.
        // unreadable-dir-exit-0: or for a directory above it, which hid it.
        let at = unreadable.iter().find(|entry| {
            entry.path == rel
                && entry.raw.as_deref().unwrap_or_default() == raw_relative_path.as_slice()
        });
        let above = || {
            unreadable.iter().find(|entry| {
                entry.kind.reads_again() && entry.name().is_some_and(|dir| lies_below(&own, dir))
            })
        };
        let reason = match at {
            Some(entry) => format!("source: unreadable at retry: {}", entry.reason),
            // cr-r49-4: read again, by the walk's own account of it.
            None if unread && !own.is_empty() && read.is_some_and(|read| read.contains(&own)) => {
                continue;
            }
            // A source whose walk says nothing of it: what of it the run's
            // rules take is on the manifest.
            None if unread
                && !own.is_empty()
                && read.is_none()
                && scanned.iter().any(|name| lies_below(name, &own)) =>
            {
                continue;
            }
            None => match above() {
                Some(dir) => format!("source: unreadable at retry: {}: {}", dir.path, dir.reason),
                None => "source: missing at retry (not found by the retry scan)".to_string(),
            },
        };
        report.push(rel, raw_relative_path, reason, unread);
    }
    // What the walk could not read below an entry read again: each a
    // failure of its own, which the next pass asks for by its name — and
    // reads again, when it is a directory.
    let mut below: Vec<&crate::remote::transfer::source::Unreadable> = unreadable
        .iter()
        .filter(|entry| {
            entry
                .name()
                .is_some_and(|name| reread.iter().any(|dir| lies_below(name, dir)))
        })
        .collect();
    below.sort_by(|a, b| (a.name(), &a.path).cmp(&(b.name(), &b.path)));
    for entry in below {
        report.push(
            entry.path.clone(),
            entry.raw.clone().unwrap_or_default(),
            format!("source: unreadable at retry: {}", entry.reason),
            entry.kind.reads_again(),
        );
    }
    // cr-r49-4: and what the walk could place nowhere, counted.
    report.dropped += unreadable
        .iter()
        .filter(|entry| entry.name().is_none())
        .count() as u64;
    (report.out, report.dropped)
}

/// `name` lies strictly below `dir` — by their bytes, `/` between names.
fn lies_below(name: &[u8], dir: &[u8]) -> bool {
    name.len() > dir.len() && name.starts_with(dir) && name[dir.len()] == b'/'
}

/// The scan failures one `ManifestComplete` carries, bounded by the same
/// encoded budget as the summary's failed-path list; the overflow is a
/// count.
#[derive(Default)]
struct ScanFailureReport {
    out: Vec<crate::generated::FileFailure>,
    dropped: u64,
    spent: usize,
}

impl ScanFailureReport {
    fn push(
        &mut self,
        relative_path: String,
        raw_relative_path: Vec<u8>,
        reason: String,
        unread: bool,
    ) {
        let cost = relative_path.len() + raw_relative_path.len() + reason.len() + 8;
        // cr-fix2-2: the diagnostics name cap forces the dropped-count
        // path in tests; production is bounded by the byte budget alone.
        let capped = crate::remote::instrumentation::scan_failure_name_cap()
            .is_some_and(|cap| self.out.len() >= cap);
        let budget = crate::remote::transfer::sink::MAX_WIRE_FAILED_PATHS_ENCODED_BYTES;
        if self.spent + cost > budget || capped {
            self.dropped += 1;
            return;
        }
        self.spent += cost;
        self.out.push(crate::generated::FileFailure {
            relative_path,
            reason,
            raw_relative_path,
            left_in_place: false,
            path_shortened: false,
            left_unknown: false,
            failed_path_at: 0,
            unread,
            same_file: false,
            same_file_as: String::new(),
            same_file_as_raw: Vec::new(),
            entry_kind: crate::generated::ManifestEntryKind::File as i32,
            link_failure: crate::generated::LinkFailure::None as i32,
        });
    }
}

/// cr-g3fix6-2: whether `open` mirrors a filtered subset — the one session
/// whose deletion scope is the filter, so the only one whose source records
/// what its walk prunes (`ManifestPruned`).
fn mirrors_filtered_subset(open: &SessionOpen) -> bool {
    open.mirror_enabled && open.mirror_kind == MirrorMode::FilteredSubset as i32
}

/// cr-g3fix6-2: `paths` split into `ManifestPruned` frames of at most
/// [`MAX_PRUNED_FRAME_BYTES`] encoded paths each (a path longer than that
/// rides alone), in order; none for no path.
fn pruned_frames(paths: Vec<String>) -> Vec<Vec<String>> {
    let mut frames = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut bytes = 0usize;
    for path in paths {
        // The field tag and a length prefix of at most three bytes.
        let cost = path.len() + 4;
        if !current.is_empty() && bytes + cost > MAX_PRUNED_FRAME_BYTES {
            frames.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += cost;
        current.push(path);
    }
    if !current.is_empty() {
        frames.push(current);
    }
    frames
}

async fn drive_source(
    plan_options: PlanOptions,
    data_plane_host: Option<String>,
    instruments: SourceInstruments,
    mut negotiated: Negotiated,
    transport: FrameTransport,
    source: Arc<dyn TransferSource>,
) -> Result<TransferSummary> {
    let phase_trace = bind_session_phase_trace(
        instruments.session_phase_trace.clone(),
        &negotiated,
        SessionPhaseRole::Source,
    );
    let small_file_probe = bind_small_file_probe(
        instruments.small_file_probe.clone(),
        &negotiated,
        SessionPhaseRole::Source,
    );
    // A SOURCE responder (pull, otp-5b) carries a bound listener to accept
    // its send sockets on; a SOURCE initiator (push) has none and dials the
    // grant it received instead. Take it here so the send half owns it.
    let responder_data_plane = negotiated.responder_data_plane.take();
    let (mut tx, rx) = transport.split();
    let sent: Arc<StdMutex<HashMap<EntryName, FileHeader>>> = Arc::default();
    // Set by the send half immediately before ManifestComplete is handed to
    // the ordered transport. FrameTx::send enqueues asynchronously, so the
    // peer can receive the frame and answer before the send future resumes;
    // setting this after `.await` would reject that legitimate fast reply.
    // A NeedComplete arriving while this is still false is provably premature
    // because the source has not yet reached its manifest queue boundary.
    let manifest_sent = Arc::new(AtomicBool::new(false));
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    // Fault side-channel (review otp-8 F1): the in-stream send path
    // races this signal against blocked record sends; see
    // `SourceEventSender`.
    let (fault_tx, fault_rx) = watch::channel(None::<SessionFault>);
    // AbortOnDrop: an early error return below must abort the receive
    // half instead of leaking it (same rationale as design-2 / w4-1).
    let recv_guard = AbortOnDrop::new(tokio::spawn(source_recv_half(
        rx,
        Arc::clone(&sent),
        Arc::clone(&manifest_sent),
        resume_negotiated(&negotiated.open),
        // otp-10a: the recv half owns need-batch arrival, which is the
        // push-direction progress denominator (contract on
        // `ProgressEvent::ManifestBatch`: "push: need-list batches").
        instruments.progress.clone(),
        phase_trace.clone(),
        small_file_probe.clone(),
        SourceEventSender {
            tx: event_tx,
            fault_signal: fault_tx,
        },
    )));

    // ci-win-stack-budget: the send half built apart and boxed, out of this
    // frame and out of this future (tests/stack_budget.rs).
    let traced = phase_trace.clone();
    let send_result = boxed_apart(|| {
        source_send_half(
            plan_options,
            data_plane_host.as_deref(),
            instruments,
            &negotiated,
            responder_data_plane,
            &mut tx,
            source,
            sent,
            &manifest_sent,
            event_rx,
            fault_rx,
            traced,
            small_file_probe,
        )
    })
    .await;
    let mut result = match send_result {
        Ok(summary) => Ok(summary),
        Err(report) => {
            let mut fault = fault_from_report(report);
            if !fault.peer_notified {
                let _ = tx.send(error_frame(&fault)).await;
                fault.peer_notified = true;
            }
            Err(eyre::Report::new(fault))
        }
    };
    let recv_cleanup = recv_guard.abort_and_join().await;
    if result.is_ok() {
        if let Err(err) = recv_cleanup {
            if !err.is_cancelled() {
                result = Err(eyre::Report::new(SessionFault::internal(format!(
                    "source receive task panicked: {err}"
                ))));
            }
        }
    }
    flush_session_phase_trace(phase_trace.as_ref()).await;
    result
}

/// Receive half of the source driver: drains the transport for the
/// whole session so destination sends can never deadlock against a
/// blocked source send, and routes the destination lane to the send
/// half. Terminates on summary, error, close, or violation.
async fn source_recv_half(
    mut rx: Box<dyn FrameRx>,
    sent: Arc<StdMutex<HashMap<EntryName, FileHeader>>>,
    manifest_sent: Arc<AtomicBool>,
    resume_session: bool,
    progress: Option<RemoteTransferProgress>,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
    events: SourceEventSender,
) {
    let mut need_batch_seq = 0u64;
    loop {
        let received = match rx.recv().await {
            Ok(Some(f)) => f,
            Ok(None) => {
                let _ = events.send(SourceEvent::Fault(SessionFault::closed(
                    "peer closed before TransferSummary",
                )));
                return;
            }
            Err(err) => {
                let _ = events.send(SourceEvent::Fault(
                    SessionFault::internal(format!("transport receive failed: {err:#}"))
                        .with_io_kind_from(&err),
                ));
                return;
            }
        };
        match received.frame {
            Some(Frame::NeedBatch(batch)) => {
                if let Some(trace) = &phase_trace {
                    trace.event(
                        "need_batch_received",
                        SessionPhaseFields {
                            batch: Some(need_batch_seq),
                            count: Some(batch.entries.len() as u64),
                            ..Default::default()
                        },
                    );
                    need_batch_seq += 1;
                }
                for entry in batch.entries {
                    if entry.resume && !resume_session {
                        let _ = events.send(SourceEvent::Fault(SessionFault::protocol_violation(
                            format!(
                                "resume-flagged need for '{}' in a session opened without resume",
                                entry.relative_path
                            ),
                        )));
                        return;
                    }
                    let header = if let Some(probe) = &small_file_probe {
                        let wait_started = probe.start();
                        let mut sent = sent.lock().expect("sent-manifest lock poisoned");
                        let wait = wait_started.elapsed();
                        let map_op_started = probe.start();
                        let header = sent.remove(entry_exact(&entry));
                        let map_op = map_op_started.elapsed();
                        drop(sent);
                        probe.note_need_resolve(wait, map_op, header.is_some());
                        header
                    } else {
                        sent.lock()
                            .expect("sent-manifest lock poisoned")
                            .remove(entry_exact(&entry))
                    };
                    match header {
                        Some(h) => {
                            // Review cr-jl1a-1, manifest-key-display-text: a
                            // job log names a raw-named file by its exact
                            // bytes — those each of its events carries.
                            // The need list is the transfer denominator. Report
                            // only after resolving the path to its retained
                            // manifest header, so both file and byte totals are
                            // exact and an invalid need contributes neither.
                            if let Some(p) = &progress {
                                p.report_manifest_batch(
                                    1,
                                    h.size
                                        .saturating_add(crate::windows_metadata::payload_bytes(&h)),
                                );
                                // json-progress-not-json: and its size.
                                p.report_file_size(&h);
                            }
                            let path = h.relative_path.clone();
                            let event = if entry.resume {
                                SourceEvent::ResumeNeed(h)
                            } else {
                                SourceEvent::Need(h)
                            };
                            if let Some(probe) = &small_file_probe {
                                probe.note_need_event_enqueue(&path);
                                let started = probe.start();
                                let _ = events.send(event);
                                probe.note_need_event_send(started.elapsed());
                            } else {
                                let _ = events.send(event);
                            }
                        }
                        None => {
                            let _ = events.send(SourceEvent::Fault(
                                SessionFault::protocol_violation(format!(
                                    "need for unknown or already-needed path '{}'",
                                    shown_wire_name(
                                        &entry.relative_path,
                                        entry.raw_relative_path.as_deref()
                                    )
                                )),
                            ));
                            return;
                        }
                    }
                }
            }
            Some(Frame::BlockHashes(list)) => {
                // otp-7a: the destination's hashes for a resume-flagged
                // need. The send half correlates it with the held need;
                // in a non-resume session the frame is off-contract.
                if !resume_session {
                    let _ = events.send(SourceEvent::Fault(SessionFault::protocol_violation(
                        format!(
                            "BlockHashList for '{}' in a session opened without resume",
                            list.relative_path
                        ),
                    )));
                    return;
                }
                let _ = events.send(SourceEvent::BlockHashes(list));
            }
            Some(Frame::NeedComplete(_)) => {
                if !manifest_sent.load(Ordering::Acquire) {
                    // Fail fast at arrival time (otp-3 review F2): the
                    // event queue would otherwise let an early
                    // NeedComplete be processed late and pass as
                    // legitimate.
                    let _ = events.send(SourceEvent::Fault(SessionFault::protocol_violation(
                        "NeedComplete before the source's ManifestComplete",
                    )));
                    return;
                }
                if let Some(trace) = &phase_trace {
                    trace.event("need_complete_received", SessionPhaseFields::default());
                }
                let _ = events.send(SourceEvent::NeedComplete);
            }
            Some(Frame::ResizeAck(ack)) => {
                // Forward the destination's resize response to the SOURCE
                // send half, which owns dial and membership settlement.
                if let Some(trace) = &phase_trace {
                    trace.event(
                        "resize_ack_received",
                        SessionPhaseFields {
                            epoch: Some(ack.epoch),
                            live_streams: Some(ack.effective_stream_count),
                            accepted: Some(ack.accepted),
                            ..Default::default()
                        },
                    );
                }
                let _ = events.send(SourceEvent::ResizeAck(ack));
            }
            Some(Frame::Summary(summary)) => {
                let _ = events.send(SourceEvent::Summary(summary));
                return;
            }
            Some(Frame::Error(err)) => {
                let _ = events.send(SourceEvent::Fault(SessionFault::from_wire(err)));
                return;
            }
            other => {
                let _ = events.send(SourceEvent::Fault(SessionFault::protocol_violation(
                    format!("{} on the source's receive lane", frame_name(&other)),
                )));
                return;
            }
        }
    }
}

/// The paths a destination's summary says did not land, as a move's
/// account is told of them (cr-uv4-1): ONE identity for each failed path
/// (cr-uv5-4) — the exact bytes the summary gives at that path's place
/// when its name is not text, or is a name refused for sharing its text
/// with another; its text otherwise. Each was struck by its text AND its
/// bytes: with `dup` and the byte `FF` failed and `dup` and U+FFFD
/// landed, the landed file — whose name IS that text — was struck too,
/// and stayed at the source.
///
/// `None` when the summary cannot say what landed: its list is cut short,
/// or it names fewer paths than it counts failures — two names of one
/// text that both failed are one entry in it, with one of their
/// identities, and the other would be taken for landed.
fn not_landed(summary: &TransferSummary) -> Option<Vec<Vec<u8>>> {
    if summary.failed_paths_truncated || summary.files_failed != summary.failed_paths.len() as u64 {
        return None;
    }
    Some(
        summary
            .failed_paths
            .iter()
            .enumerate()
            .map(|(at, text)| match summary.failed_paths_raw.get(at) {
                Some(raw) if !raw.is_empty() => raw.clone(),
                _ => text.clone().into_bytes(),
            })
            .collect(),
    )
}

/// otp-7a: the send half's resume bookkeeping. A resume-flagged need is
/// HELD until its `BlockHashList` arrives (the contract's strict
/// ordering — the source must not send a byte of that file first).
/// TRANSFER_RULINGS T3: each list that arrives is ACTED on by the send half
/// — compared — and the file is then either COMPARING (a further window
/// asked for and awaited) or READY for its block phase with what the
/// comparing came to.
#[derive(Default)]
struct ResumeSendState {
    held: HashMap<EntryName, FileHeader>,
    /// Lists arrived and not yet compared: the header with a file's first.
    arrived: Vec<(Option<FileHeader>, BlockHashList)>,
    comparing: HashMap<EntryName, ResumeComparing>,
    ready: Vec<(FileHeader, crate::remote::transfer::resume_diff::ResumePlan)>,
}

impl ResumeSendState {
    /// Nothing of the resume exchange is left to wait for or to act on.
    fn settled(&self) -> bool {
        self.arrived.is_empty() && self.comparing.is_empty()
    }
}

/// TRANSFER_RULINGS T3: the most resumed files the source has opened and not
/// yet handed to their records — compared, or waiting for a window — so a
/// run resuming thousands of files holds a bounded number of descriptors
/// and buffers. A file's first window waits, as it came, until one of them
/// is handed on.
const MAX_RESUMES_IN_HAND: usize = 32;

/// The most resumed files a source of this test process has had in hand.
#[cfg(test)]
static MOST_RESUMES_IN_HAND: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// TRANSFER_RULINGS T3: one resumed file the source is comparing, between
/// the window it asked for and that window's arrival.
struct ResumeComparing {
    header: FileHeader,
    block_size: u32,
    diff: crate::remote::transfer::resume_diff::ResumeBlockDiff,
    /// The blocks the last request asked for.
    asked: u64,
    /// The asked window has not arrived yet: a second list is the peer's
    /// violation.
    awaiting: bool,
    /// Hashes the destination has sent for the file.
    hashes_received: u64,
    /// The blocks of what stands there the destination can hash in all.
    blocks_held: u64,
    /// A source failure met while hashing ahead: the file is skipped with
    /// it once the asked window arrives.
    failed: Option<String>,
}

struct SourceResizeState {
    proposals: Option<mpsc::UnboundedReceiver<crate::dial::ResizeProposal>>,
    pending: Option<data_plane::PendingResize>,
    last_ack: Option<DataPlaneResizeAck>,
    #[cfg(test)]
    membership_test_gate: Option<Arc<DialTerminalTestGate>>,
}

impl SourceResizeState {
    fn take_pending_for_ack(
        &mut self,
        ack: &DataPlaneResizeAck,
    ) -> Result<Option<data_plane::PendingResize>> {
        if self.last_ack.as_ref().is_some_and(|settled| settled == ack) {
            return Ok(None);
        }
        match self.pending.take() {
            Some(pending) if pending.epoch == ack.epoch => Ok(Some(pending)),
            Some(pending) => {
                let expected = pending.epoch;
                self.pending = Some(pending);
                Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!(
                        "DataPlaneResizeAck epoch {} while epoch {expected} is pending",
                        ack.epoch
                    ),
                )))
            }
            None => Err(eyre::Report::new(SessionFault::protocol_violation(
                format!("unsolicited DataPlaneResizeAck epoch {}", ack.epoch),
            ))),
        }
    }
}

fn validate_source_resize_ack(
    pending: &data_plane::PendingResize,
    current_streams: usize,
    ack: &DataPlaneResizeAck,
) -> Result<()> {
    let effective = ack.effective_stream_count as usize;
    let expected = if ack.accepted {
        pending.target_streams as usize
    } else {
        current_streams
    };
    if effective != expected {
        let disposition = if ack.accepted { "accepted" } else { "refused" };
        return Err(eyre::Report::new(SessionFault::protocol_violation(
            format!(
                "{disposition} resize epoch {} reported effective {effective}, expected {expected}",
                pending.epoch
            ),
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn source_send_half(
    plan_options: PlanOptions,
    data_plane_host: Option<&str>,
    instruments: SourceInstruments,
    negotiated: &Negotiated,
    responder_data_plane: Option<data_plane::ResponderDataPlane>,
    tx: &mut Box<dyn FrameTx>,
    source: Arc<dyn TransferSource>,
    sent: Arc<StdMutex<HashMap<EntryName, FileHeader>>>,
    manifest_sent: &AtomicBool,
    mut events: mpsc::UnboundedReceiver<SourceEvent>,
    mut fault_signal: watch::Receiver<Option<SessionFault>>,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
) -> Result<TransferSummary> {
    let mut pending: Vec<FileHeader> = Vec::new();
    let mut resume: ResumeSendState = ResumeSendState::default();
    let mut need_complete = false;

    // Data plane (otp-4b/5b): set up the send sockets up front — BEFORE
    // streaming the manifest — so the peer sees the connections promptly
    // rather than waiting out a bounded-accept/connect timeout while a long
    // manifest streams. Which end connects depends on connection role
    // (otp-5b): a SOURCE **responder** (pull) accepts sockets off its bound
    // listener; a SOURCE **initiator** (push) dials the grant it received.
    // Byte direction is the same either way (SOURCE sends), so both yield a
    // `SourceDataPlane` driven identically below. `None` on both ⇒ the
    // in-stream carrier (fallback), which needs no early setup.
    let mut data_plane = match responder_data_plane {
        // SOURCE responder: accept + send. The DESTINATION initiator
        // advertised its capacity in the open (the byte RECEIVER advertises,
        // wherever it initiates); epoch 0 uses the same receiver-bounded
        // floor as the dial layout and later epochs use the same controller.
        Some(bound) => Some(
            data_plane::accept_source_data_plane(
                bound,
                negotiated.open.receiver_capacity.as_ref(),
                Arc::clone(&source),
                &instruments,
                phase_trace.clone(),
                small_file_probe.clone(),
            )
            .await?,
        ),
        // SOURCE initiator (push, otp-4b): dial the grant if the responder
        // granted a data plane; else in-stream.
        None => match &negotiated.accept.data_plane {
            Some(grant) => {
                let host = data_plane_host.ok_or_else(|| {
                    eyre::Report::new(SessionFault::internal(
                        "responder granted a TCP data plane but this initiator has no host to dial",
                    ))
                })?;
                Some(
                    data_plane::dial_source_data_plane(
                        host,
                        grant,
                        negotiated.accept.receiver_capacity.as_ref(),
                        Arc::clone(&source),
                        &instruments,
                        phase_trace.clone(),
                        small_file_probe.clone(),
                    )
                    .await?,
                )
            }
            None => None,
        },
    };

    let proposals = match data_plane.as_mut() {
        Some(dp) => Some(dp.take_resize_proposals()?),
        None => None,
    };
    let mut resize = SourceResizeState {
        proposals,
        pending: None,
        last_ack: None,
        #[cfg(test)]
        membership_test_gate: instruments.dial_membership_test_gate.clone(),
    };

    // cr-r49-3 (cr-r46-3, the source's side): a send worker that fails —
    // its socket given up at the write-stall limit, a payload it could not
    // prepare — ends the session wherever the send half is waiting: in the
    // walk, for the destination's next need, in a control send the
    // destination is not reading (a manifest entry, a resize, the
    // manifest's end), in the settlement of a resize after the payload
    // queue is sealed. The whole send half runs inside the one
    // construction, so a wait added to it later is cut short too.
    let worker_failed = data_plane
        .as_ref()
        .map(data_plane::SourceDataPlane::worker_failed);
    let raced: Option<Result<TransferSummary>> = tokio::select! {
    biased;
    () = worker_failure(worker_failed.as_ref()) => None,
    result = async {
        // Streaming manifest: entries go out as enumeration produces them
        // (immediate start in every direction — plan §Design 2). The open
        // carries no source path (the source end owns its local endpoint) but
        // does carry the include/exclude/size/age filter (otp-6a): only
        // matching files are manifested and transferred. The filter MUST ride
        // the wire (not be pre-wrapped by a local caller) because for pull the
        // SOURCE is the remote daemon responder — it, not the client, owns the
        // scan. Apply it through the universal `FilteredSource` decorator, the
        // single filter chokepoint every source impl routes through, rather
        // than the per-impl `scan(filter)` arg — a source impl is free to
        // ignore that arg (the since-deleted relay source did; review otp-6a
        // F1), and the chokepoint makes filtering independent of it. A
        // default/absent filter scans everything (unchanged from otp-3). Globs
        // were validated at OPEN (`source_open_validator`), so the conversion
        // cannot fail on a validated open; map any error to a fault regardless.
        let scan_source: Arc<dyn TransferSource> = match negotiated.open.filter.as_ref() {
            Some(spec) if *spec != FilterSpec::default() => {
                let filter =
                    crate::remote::transfer::operation_spec::filter_from_spec(spec.clone())
                        .map_err(|e| {
                            eyre::Report::new(SessionFault::internal(format!(
                                "invalid filter: {e:#}"
                            )))
                        })?;
                // cr-g3fix6-2: a mirror that deletes only within the filter's
                // scope records what the walk prunes, for its destination.
                Arc::new(
                    crate::remote::transfer::source::FilteredSource::new(
                        Arc::clone(&source),
                        filter,
                    )
                    .recording_pruned(mirrors_filtered_subset(&negotiated.open)),
                )
            }
            _ => Arc::clone(&source),
        };
        // otp-10b-1: a Checksum session fills each manifest header's
        // checksum so the DESTINATION can skip content-equal files
        // regardless of mtime. Wrapped OUTSIDE the filter so only
        // in-scope files pay the hash; a serving end that refuses to hash
        // never gets here (CHECKSUM_DISABLED at OPEN).
        let scan_source: Arc<dyn TransferSource> =
            if negotiated.open.compare_mode == ComparisonMode::Checksum as i32 {
                Arc::new(crate::remote::transfer::source::ChecksummingSource::new(
                    scan_source,
                ))
            } else {
                scan_source
            };
        // Contract v5: strict preservation is the default. The only lossy
        // path is an explicit OPEN policy, applied at the SOURCE before a
        // header enters the manifest. This also prevents named-stream payload
        // hydration, so discarded metadata consumes no data-plane bytes.
        let scan_source: Arc<dyn TransferSource> = if negotiated.open.drop_windows_metadata {
            Arc::new(
                crate::remote::transfer::source::WindowsMetadataDroppingSource::new(scan_source),
            )
        } else {
            scan_source
        };
        // otp-10a: callers that must not treat a partial transfer as success
        // (the push verb, `blit move`'s source-delete gate) supply their own
        // accumulator via `SourceInstruments` and inspect it after the
        // session returns; the wire behavior is identical either way.
        let unreadable: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>> =
            instruments.unreadable.clone().unwrap_or_default();
        // cr-uv5-2: a move's account is written from what the walk SEES of
        // each file — cr-uv6-4: THIS scan's walk, whose record comes back
        // with it and is nobody else's.
        //
        // local-move-loses-uncarried: for every move, whichever end began
        // it. It was kept only when the OTHER end began the session (a
        // move from a daemon); a move whose source is the initiator's own
        // — to this machine, or to a daemon — kept none, and its removal
        // took the whole source.
        let moving = negotiated.open.source_removed_after;
        // Who asks for the removal: the other end, which is handed the
        // ticket on the wire — or this end's own caller, handed it with
        // the summary this returns.
        let removed_by_peer = negotiated.open.initiator_role() == TransferRole::Destination;
        let (mut header_rx, mut scan) = if moving {
            scan_source.scan_seeing(None, Arc::clone(&unreadable), true)
        } else {
            scan_source.scan(None, Arc::clone(&unreadable))
        };
        let sightings = scan.sightings();
        // cr-ecm14-1: the names a LISTED scan found, each by its own
        // bytes — what the account of what was not found is taken from.
        let listed = scan_source.files_from_scope().is_some();
        let mut names_found: HashSet<Vec<u8>> = HashSet::new();
        // The entries a MOVE's account is written from: every one put on
        // the manifest, kept as it goes — by its name, no more (cr-uv5-2:
        // what the file WAS is the walk's to say). The map of the
        // manifest (`sent`) is no record of them: a need takes its entry
        // out of it, and needs arrive while the manifest is still being
        // sent. Read at the manifest's end, it held what had not been
        // asked for yet — past the first 128 files, a move left at its
        // source what it had already delivered.
        let mut listed_for_account: Vec<u128> = Vec::new();
        // The TCP carrier owns a separate authenticated lane, so an ordinary
        // copy can restore the old push driver's scan/transfer overlap as soon
        // as DESTINATION has authorized a batch through NeedBatch. Mirror and
        // complete-scan operations intentionally retain their pre-write gate:
        // their refusal/deletion semantics depend on ManifestComplete.
        let early_tcp_payloads = data_plane.is_some()
            && !negotiated.open.mirror_enabled
            && !negotiated.open.require_complete_scan;
        let mut planner_batch_seq = 0u64;
        // ci-win-stack-budget: the walk's loop, the manifest's end, the
        // payload phase and the close each run in a future of their own,
        // boxed, so that this send half's poll frame holds none of their
        // temporaries: a debug build lays every temporary of a function out
        // side by side, and this frame is on the stack under every read and
        // send the session makes (tests/stack_budget.rs).
        let scan_result: Result<u64> = Box::pin(async {
            loop {
                // NeedBatch can arrive while enumeration is blocked between
                // entries. Service the SOURCE controller independently of
                // scan progress; otherwise the data plane remains idle until
                // ManifestComplete and small-file TCP loses all overlap.
                drain_ready_source_events(
                    &mut events,
                    &mut pending,
                    &mut resume,
                    &mut need_complete,
                    data_plane.as_ref(),
                    tx,
                    &mut resize,
                    small_file_probe.as_ref(),
                )
                .await?;
                if early_tcp_payloads && !pending.is_empty() {
                    queue_tcp_payload_batch(
                        std::mem::take(&mut pending),
                        &source,
                        plan_options,
                        data_plane
                            .as_ref()
                            .expect("early TCP payloads require a data plane"),
                        &mut events,
                        &mut pending,
                        &mut resume,
                        &mut need_complete,
                        tx,
                        &mut resize,
                        phase_trace.as_ref(),
                        small_file_probe.as_ref(),
                        &mut planner_batch_seq,
                    )
                    .await?;
                    continue;
                }

                // Select only the next raw input. Processing a resize ACK can
                // await socket acquisition and elastic-member admission; if
                // that work lives inside a select arm's future, a concurrently
                // ready manifest header can cancel it after membership changed
                // but before the dial settles. Branch bodies run only after
                // the losing futures are dropped, so an accepted ACK now
                // completes as one cancellation-safe state transition.
                let next_header = tokio::select! {
                    biased;
                    event = events.recv() => {
                        let event = event.ok_or_else(|| {
                            eyre::Report::new(SessionFault::internal(
                                "source receive half ended during manifest scan",
                            ))
                        })?;
                        process_source_event(
                            event,
                            &mut pending,
                            &mut resume,
                            &mut need_complete,
                            data_plane.as_ref(),
                            &mut resize,
                            small_file_probe.as_ref(),
                        )
                        .await?;
                        continue;
                    }
                    proposal = async {
                        match resize.proposals.as_mut() {
                            Some(proposals) => proposals.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match proposal {
                            Some(proposal) => {
                                let dp = data_plane.as_ref().ok_or_else(|| {
                                    eyre::Report::new(SessionFault::internal(
                                        "live dial proposed a resize without a TCP data plane",
                                    ))
                                })?;
                                send_resize_proposal(dp, tx, proposal, &mut resize).await?;
                            }
                            None => resize.proposals = None,
                        }
                        continue;
                    }
                    header = header_rx.recv() => header,
                };
                let Some(header) = next_header else { break };
                // cr-ecm14-1: under a list, each name the walk gives is
                // kept by its own bytes — the map below keeps one entry
                // per TEXT, and two names can share one.
                if listed {
                    names_found.insert(own_name(&header).to_vec());
                }
                if moving {
                    listed_for_account.push(crate::moved::name_key(own_name(&header)));
                }
                // TREE_FIDELITY D1 (slice 3): a directory has no payload, and
                // a need for one is a need for no entry this end sent (a
                // protocol violation, where needs are resolved). Slice 5: nor
                // has a link.
                let no_payload = !crate::entry_kind::has_payload(&header);
                if no_payload {
                    // Kept out of the map of what may be asked for.
                } else if let Some(probe) = &small_file_probe {
                    let wait_started = probe.start();
                    let mut sent = sent.lock().expect("sent-manifest lock poisoned");
                    let wait = wait_started.elapsed();
                    let map_op_started = probe.start();
                    // cr-ssc5-1: first wins, as at the destination — a second
                    // header of the same exact name is reported there and
                    // never granted, so this end must keep resolving the name
                    // to the header that was granted. manifest-key-display-text:
                    // by the exact name, so two names that show as one text
                    // are two entries here as there.
                    sent.entry(EntryName::of_header(&header))
                        .or_insert_with(|| header.clone());
                    let map_op = map_op_started.elapsed();
                    drop(sent);
                    probe.note_manifest_insert(wait, map_op);
                } else {
                    sent.lock()
                        .expect("sent-manifest lock poisoned")
                        .entry(EntryName::of_header(&header))
                        .or_insert_with(|| header.clone());
                }
                // Review cr-jl1a-1: a job log names a raw-named file by its
                // exact bytes — announced where the destination asks for it,
                // from the header granted (`source_recv_half`), not here
                // (cr-ecm40-4, cr-ecm41-3).
                tx.send(frame(Frame::ManifestEntry(header))).await?;
            }
            scan.finish().await
        })
        .await;
        let move_ticket: Result<Vec<u8>> = Box::pin(async {
        let scanned = match scan_result {
            Ok(scanned) => scanned,
            Err(error) => {
                // A filesystem scan runs in `spawn_blocking`, so aborting its
                // JoinHandle cannot stop it once it has started. Close the
                // consumer first: that releases a producer blocked in
                // `blocking_send` before we reap the complete scan chain.
                header_rx.close();
                scan.abort_and_join().await;
                return Err(error);
            }
        };
        // TRANSFER_RULINGS T1: an entry whose time could not be read is
        // that entry's own failure, reported below — the scan accounted
        // for it, and is complete without it.
        let scan_complete = unreadable
            .lock()
            .expect("unreadable list lock poisoned")
            .iter()
            .all(|entry| entry.kind == crate::remote::transfer::source::UnreadableKind::TimeUnread);
        log::debug!(
            "session source manifest complete: {scanned} entries, complete={scan_complete}"
        );
        if let Some(trace) = &phase_trace {
            trace.event(
                "manifest_complete_send_begin",
                SessionPhaseFields::default(),
            );
        }
        // cr-ssc6-1: a `files_from`-scoped scan (a retry pass, D-I) must
        // account for every requested path. Whatever the walk did not
        // enumerate — gone from the source, or unreadable at scan time —
        // is reported to the DESTINATION as that file's failure, so the
        // retry pass can never quietly drop a file it was asked to
        // re-land. Unscoped scans report nothing here.
        let sole_name = sole_name_of(scan_source.root(), scan_source.files_from_exact());
        // cr-r49-4: what the walk said of the entries a retry reads again.
        let reread_seen = scan.reread_seen();
        // TREE_FIDELITY D9 (slice 4, mend 1): what the walk did not carry,
        // taken before what a list asked for is accounted: a name the list
        // asked for that the walk met and did not carry is said once — as
        // not carried, with its kind — never as missing, and so never a
        // failed path a retry waits for and asks for again. A retry's own
        // list is read the same way.
        let (not_carried, mut kept_directories) = scan.take_passed_over();
        let files_from_scope = scan_source
            .files_from_scope()
            .map(|scope| without_what_was_not_carried(scope, &not_carried));
        let (scan_failures, scan_failures_dropped) = requested_but_unscanned(
            files_from_scope.as_ref(),
            &scan_source.files_from_unread(),
            &scan_source.files_from_unnamed(),
            &names_found,
            sole_name.as_deref(),
            &unreadable.lock().expect("unreadable list lock poisoned"),
            reread_seen.as_ref(),
        );
        // cr-g3fix6-2: what the walk pruned, complete now that it finished,
        // reaches the destination before the manifest's end — only a
        // mirror of a filtered subset records any.
        for paths in pruned_frames(scan.take_pruned()) {
            tx.send(frame(Frame::ManifestPruned(ManifestPruned { paths })))
                .await?;
        }
        // TREE_FIDELITY D9, D10 (slice 4): and what the walk did not carry,
        // every name exact, in frames bounded each — on every session, for
        // the destination to count, to say, and on a mirror to keep what
        // stands at each name. The directories the source has and does not
        // carry go to a mirror only.
        if !negotiated.open.mirror_enabled {
            kept_directories.clear();
        }
        for names in crate::not_carried::frames(not_carried, kept_directories) {
            tx.send(frame(Frame::ManifestNotCarried(names))).await?;
        }
        manifest_sent.store(true, Ordering::Release);
        // cr-uv3-1: the initiator will ask this end to remove the source.
        // What it may then remove is what this manifest holds, and this
        // end keeps the account of it — the removal used to take whatever
        // stood at the source by then.
        //
        // cr-uv5-2: each file goes into the account AS THE WALK SAW IT —
        // the look its size and time on this manifest came from, before
        // its bytes or its checksum were read. It went in as a second
        // look found it here, at the manifest's end (cr-uv4-1), and that
        // look took a file rewritten in between — as many bytes, the same
        // second — for the file that was sent. A source whose walk keeps
        // no such record gives no account: the move then removes
        // nothing, and says it was given none.
        // The account answers nothing until this session has ended well
        // (below, where the destination's summary arrives).
        let sent_ticket = match sightings {
            Some(sightings) => {
                let root = scan_source.root().to_path_buf();
                let listed = std::mem::take(&mut listed_for_account);
                // One lookup for each file: off the runtime's own threads.
                let account =
                    tokio::task::spawn_blocking(move || sightings.account(&root, &listed))
                        .await
                        .map_err(|join| eyre::eyre!("writing the move's account: {join}"))?;
                crate::moved::keep(account)
            }
            None => Vec::new(),
        };
        let move_ticket = sent_ticket.clone();
        tx.send(frame(Frame::ManifestComplete(ManifestComplete {
            scan_complete,
            scan_failures,
            scan_failures_dropped,
            // A ticket answers in this process only: it goes to the other
            // end when that end will ask this one to remove, and nowhere
            // when this end's own caller will.
            sent_ticket: if removed_by_peer {
                sent_ticket
            } else {
                Vec::new()
            },
        })))
        .await?;
        if let Some(trace) = &phase_trace {
            trace.event(
                "manifest_complete_sent",
                SessionPhaseFields {
                    count: Some(scanned as u64),
                    ..Default::default()
                },
            );
        }
        #[cfg(test)]
        if let Some(gate) = &instruments.dial_terminal_test_gate {
            gate.hold().await;
        }
        Ok(move_ticket)
        })
        .await;
        let move_ticket = move_ticket?;

        let paid: Result<()> = Box::pin(async {
        // Payload phase. The byte carrier is either the TCP data plane
        // (dialed above) or the in-stream record grammar (fallback). Any TCP
        // needs not already queued during the scan, plus every in-stream need,
        // are handled here after ManifestComplete.
        // The in-stream carrier reuses one read buffer across records; the
        // data plane owns its own pooled buffers, so skip that allocation.
        let mut read_buf = if data_plane.is_none() {
            vec![0u8; IN_STREAM_CHUNK]
        } else {
            Vec::new()
        };
        loop {
            drain_ready_source_events(
                &mut events,
                &mut pending,
                &mut resume,
                &mut need_complete,
                data_plane.as_ref(),
                tx,
                &mut resize,
                small_file_probe.as_ref(),
            )
            .await?;
            if !pending.is_empty() {
                let batch = std::mem::take(&mut pending);
                match &mut data_plane {
                    Some(dp) => {
                        queue_tcp_payload_batch(
                            batch,
                            &source,
                            plan_options,
                            dp,
                            &mut events,
                            &mut pending,
                            &mut resume,
                            &mut need_complete,
                            tx,
                            &mut resize,
                            phase_trace.as_ref(),
                            small_file_probe.as_ref(),
                            &mut planner_batch_seq,
                        )
                        .await?;
                        // A cancel while earlier batches are actively moving
                        // closes the send pipeline under backpressure, so this
                        // queue fails with a data-plane error — prefer the
                        // peer's framed reason (CANCELLED) the same way the
                        // finish() drain does (otp-4b-3 review F1). Not raced
                        // against events like finish(): live `Need`s still
                        // arrive here, and `recv_peer_fault` would consume them.
                    }
                    None => {
                        // review otp-8 F1: race the record sends against the
                        // receive half's fault signal — the in-stream twin of
                        // the data-plane drain's `recv_peer_fault` arm. A peer
                        // cancel (framed CANCELLED, then RPC teardown) must
                        // interrupt a send blocked in `reader.read()` or in
                        // flow-controlled `tx.send()` and surface the framed
                        // reason, not hang or decay to INTERNAL. Biased:
                        // when both are ready, the framed fault wins.
                        tokio::select! {
                            biased;
                            fault = peer_fault_signalled(&mut fault_signal) => {
                                return Err(eyre::Report::new(fault));
                            }
                            res = send_payload_records(
                                tx,
                                &source,
                                plan_options,
                                batch,
                                &mut read_buf,
                                instruments.progress.as_ref(),
                                small_file_probe.as_ref(),
                            ) => {
                                res?;
                            }
                        }
                    }
                }
                continue;
            }
            if !resume.arrived.is_empty() {
                // TRANSFER_RULINGS T3: compare each window that has come,
                // and go on or stop. Raced against the peer's framed fault
                // as the record sends are (review otp-8 F1).
                let arrived = std::mem::take(&mut resume.arrived);
                let mut waiting = Vec::new();
                let mut acted = false;
                for (header, list) in arrived {
                    // A later window always; a first only while fewer than
                    // the most are in hand.
                    if header.is_some()
                        && resume.comparing.len() + resume.ready.len() >= MAX_RESUMES_IN_HAND
                    {
                        waiting.push((header, list));
                        continue;
                    }
                    acted = true;
                    tokio::select! {
                        biased;
                        fault = peer_fault_signalled(&mut fault_signal) => {
                            return Err(eyre::Report::new(fault));
                        }
                        res = advance_resume_comparison(tx, &source, &mut resume, header, list) => {
                            res?;
                        }
                    }
                    #[cfg(test)]
                    MOST_RESUMES_IN_HAND.fetch_max(
                        resume.comparing.len() + resume.ready.len(),
                        Ordering::SeqCst,
                    );
                }
                resume.arrived = waiting;
                if acted {
                    continue;
                }
            }
            if !resume.ready.is_empty() {
                // The block phase for compared resume needs.
                // Data plane (otp-7b): each pair becomes ONE composite
                // ResumeFile work item, so one pipeline worker runs the
                // whole record on one socket — strict per-file serialization
                // without cross-socket reorder hazards. In-stream (otp-7a):
                // control-lane BlockTransfer/Complete frames, as before.
                let ready = std::mem::take(&mut resume.ready);
                match &mut data_plane {
                    Some(dp) => {
                        let payloads = ready
                            .into_iter()
                            .map(|(header, plan)| TransferPayload::ResumeFile { header, plan })
                            .collect();
                        queue_payloads_while_servicing_events(
                            payloads,
                            &mut events,
                            &mut pending,
                            &mut resume,
                            &mut need_complete,
                            dp,
                            tx,
                            &mut resize,
                            small_file_probe.as_ref(),
                        )
                        .await?;
                        // Same cancel posture as the plain-batch queue above:
                        // prefer the peer's framed reason over the transport
                        // break a cancel also causes (otp-4b-3 review F1).
                    }
                    None => {
                        for (header, plan) in ready {
                            let prepared = tokio::select! {
                                biased;
                                fault = peer_fault_signalled(&mut fault_signal) => {
                                    return Err(eyre::Report::new(fault));
                                }
                                prepared = prepare_in_stream_resume(&source, header, plan) => prepared?,
                            };
                            let (header, plan) = match prepared {
                                InStreamResumePrepared::Ready(h, p) => (h, p),
                                // ssc-4 (D-E): hydration failed — skip the
                                // resume grant before any block goes out.
                                InStreamResumePrepared::Skipped(failure) => {
                                    tx.send(frame(Frame::FileSkipped(
                                        crate::generated::FileFailure {
                                            relative_path: failure.relative_path,
                                            reason: failure.reason,
                                            raw_relative_path: failure.raw_relative_path.unwrap_or_default(),
                                            left_in_place: false,
                                            path_shortened: false,
                                            left_unknown: false,
                                            failed_path_at: 0,
                                            unread: false,
                                            same_file: false,
                                            same_file_as: String::new(),
                                            same_file_as_raw: Vec::new(),
                                            entry_kind: crate::generated::ManifestEntryKind::File as i32,
                                            link_failure: crate::generated::LinkFailure::None as i32,
                                        },
                                    )))
                                    .await?;
                                    continue;
                                }
                            };
                            // review 7b-2 G2: the whole in-stream record names
                            // its file on failure, matching the data-plane
                            // carrier's outer wrap. Same fault race as the
                            // plain-batch send above (review otp-8 F1).
                            tokio::select! {
                                biased;
                                fault = peer_fault_signalled(&mut fault_signal) => {
                                    return Err(eyre::Report::new(fault));
                                }
                                res = send_resume_block_records(
                                    tx,
                                    &header,
                                    plan,
                                    instruments.progress.as_ref(),
                                ) => {
                                    res.map_err(|e| tag_path(e, &header.relative_path))?;
                                }
                            }
                        }
                    }
                }
                continue;
            }
            // TRANSFER_RULINGS T3: demand is complete only once every
            // resumed file's comparing has ended — a window asked for is
            // still to come.
            if need_complete && resume.settled() {
                break;
            }
            wait_for_source_input(
                &mut events,
                &mut pending,
                &mut resume,
                &mut need_complete,
                data_plane.as_ref(),
                tx,
                &mut resize,
                small_file_probe.as_ref(),
            )
            .await?;
        }
        Ok(())
        })
        .await;
        paid?;

        Box::pin(async {
        // Demand is complete. Stop sampling and decline a proposal that was
        // claimed locally but never sent; then seal payload admission. A request
        // already on the wire still settles through ldt-1's terminal membership
        // outcomes, but no tail convergence opens idle sockets.
        if let Some(dp) = &mut data_plane {
            dp.stop_tuner().await?;
            stop_resize_intake(dp, &mut resize);
            dp.close_payloads_preserving_pipeline_error().await?;
            settle_inflight_resize(
                &mut events,
                &mut pending,
                &mut resume,
                &mut need_complete,
                dp,
                tx,
                &mut resize,
                small_file_probe.as_ref(),
            )
            .await?;
            refuse_orphaned_terminal_resize(dp, &resize)?;
        }

        // Close the data plane BEFORE SourceDone so the destination's receive
        // pipeline sees each socket's END record and completes; SourceDone on
        // the control lane then lets the destination score and summarize.
        //
        // The drain is the byte-transfer phase's wall-time sink, so a
        // mid-transfer cancel almost always lands here. Race it against a
        // peer-framed fault on the control lane (otp-4b-3): a `CancelJob` on
        // the served session frames `SessionError{CANCELLED}`, and the source
        // must surface THAT — not the data-plane transport break it also
        // causes. Two orderings, both covered:
        //   * fault arrives while the drain is still pending (e.g. a worker
        //     blocked reading a slow file, so the socket break never unblocks
        //     it) → the `recv_peer_fault` arm wins; the data-plane owner is
        //     retained and the error epilogue cooperatively aborts and joins
        //     every in-flight worker before returning.
        //   * the socket break makes `finish()` return `Err` first → prefer
        //     the framed reason if the control lane delivers one within the
        //     stall window (`prefer_peer_fault`).
        if let Some(dp) = data_plane.as_mut() {
            tokio::select! {
                biased;
                fault = recv_peer_fault(&mut events) => {
                    return Err(eyre::Report::new(fault));
                }
                res = dp.finish() => {
                    if let Err(dp_err) = res {
                        return Err(prefer_peer_fault(&mut events, dp_err).await);
                    }
                }
            }
        }
        data_plane = None;

        tx.send(frame(Frame::SourceDone(SourceDone {}))).await?;

        // CLOSING: the destination is the scorer; the next event must be
        // its summary (the receive half ends after forwarding it).
        match events.recv().await {
            Some(SourceEvent::Summary(summary)) => {
                // ph-1c: terminal by contract — signal BEFORE any
                // further await, so a responder dropped by its
                // dispatcher's hangup race still observed completion.
                if let Some(hook) = instruments.on_terminal_summary.as_ref() {
                    hook(&summary);
                }
                if let Some(trace) = &phase_trace {
                    trace.event("summary_received", SessionPhaseFields::default());
                }
                // cr-uv4-1: the session has ended well, and the end that
                // received has said what it does not hold. Those paths
                // are struck from the move's account, which answers a
                // removal from now on — and never, if the list of them is
                // not whole.
                if !move_ticket.is_empty() {
                    match not_landed(&summary) {
                        Some(not_landed) => crate::moved::confirm(&move_ticket, &not_landed),
                        None => crate::moved::forget(&move_ticket),
                    }
                }
                // cr-pfc2-2: this end completed every file it SENT and
                // reported that file's PLANNED size —
                // `send_payload_records` and `send_resume_block_records`
                // emit a completion plus manifest-sized bytes per record,
                // and the data-plane sink's outcome reports transmission,
                // not landing. The destination's summary is the first and
                // only destination confirmation this end ever gets, so
                // reconcile BOTH lanes here: retract exactly the failures
                // it reports (the exact total, not the capped detail
                // list) and adopt its byte total, which is the only
                // landed-byte figure that exists — the wire carries no
                // per-failure byte attribution to subtract. Only a SOURCE
                // end that actually sent payload records has anything to
                // reconcile: the LOCAL carrier's source sends none and, by
                // construction in `local::run_local_session`, carries no
                // progress sink at all.
                //
                // Gated on a non-zero failure count: with nothing
                // contained the two lanes agree by construction, and
                // adopting the summary unconditionally would erase a dry
                // run's planned-byte progress (a preview's summary counts
                // files but zero bytes — `write_file_stream`'s dry-run
                // arm).
                if summary.files_failed != 0 {
                    if let Some(p) = instruments.progress.as_ref() {
                        p.report_summary_reconciled(
                            summary.files_failed,
                            summary.files_transferred,
                            summary.bytes_transferred,
                        );
                    }
                }
                finish_small_file_probe(small_file_probe.as_ref()).await;
                // local-move-loses-uncarried: the end that began the
                // session holds the source, and its caller removes it:
                // the ticket for this end's account goes back with the
                // summary — this end's own, never what a peer said.
                let mut summary = *summary;
                if !removed_by_peer {
                    summary.source_ticket = move_ticket;
                }
                Ok(summary)
            }
            Some(SourceEvent::Fault(fault)) => Err(eyre::Report::new(fault)),
            Some(SourceEvent::Need(h) | SourceEvent::ResumeNeed(h)) => {
                Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!("need for '{}' after NeedComplete", h.relative_path),
                )))
            }
            Some(SourceEvent::BlockHashes(l)) => {
                Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!("BlockHashList for '{}' after SourceDone", l.relative_path),
                )))
            }
            Some(SourceEvent::NeedComplete) => Err(eyre::Report::new(
                SessionFault::protocol_violation("duplicate NeedComplete"),
            )),
            Some(SourceEvent::ResizeAck(_)) => Err(eyre::Report::new(
                SessionFault::protocol_violation("DataPlaneResizeAck after SourceDone"),
            )),
            None => Err(eyre::Report::new(SessionFault::internal(
                "source receive half ended before TransferSummary",
            ))),
        }
        })
        .await
    } => Some(result),
    };
    // cr-r49-3: the send half stopped where it waited because a send worker
    // failed; the pipeline gives the failure, and a reason the destination
    // frames is preferred as `prefer_peer_fault` rules.
    let result = match raced {
        Some(result) => result,
        None => Err(match data_plane.as_ref() {
            Some(dp) => send_plane_stopped_error(dp, &mut events).await,
            None => eyre::Report::new(SessionFault::internal(
                "a data-plane send worker failed after its plane had finished",
            )),
        }),
    };

    if result.is_err() {
        if let Some(dp) = data_plane.as_mut() {
            dp.abort_and_join().await;
        }
    }
    result
}

/// Drain ready peer events and live-dial proposals without blocking. Peer
/// events go first so an ACK always clears its epoch before the next sample
/// can be forwarded.
#[allow(clippy::too_many_arguments)]
async fn drain_ready_source_events(
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    data_plane: Option<&data_plane::SourceDataPlane>,
    tx: &mut Box<dyn FrameTx>,
    resize: &mut SourceResizeState,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    loop {
        // Once the ordered terminal need marker is known and no payload work
        // remains to queue, do not consume a newly claimed tuner proposal.
        // Shutdown closes/drains the proposal channel and settles it
        // unchanged. Sending it here would cross a resize after demand was
        // already terminal merely because both events became ready together.
        if *need_complete && pending.is_empty() && resume.ready.is_empty() && resume.settled() {
            break;
        }
        if let Ok(event) = events.try_recv() {
            process_source_event(
                event,
                pending,
                resume,
                need_complete,
                data_plane,
                resize,
                small_file_probe,
            )
            .await?;
            continue;
        }
        let proposal = match resize.proposals.as_mut() {
            Some(proposals) => match proposals.try_recv() {
                Ok(proposal) => Some(proposal),
                Err(mpsc::error::TryRecvError::Empty) => None,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    resize.proposals = None;
                    None
                }
            },
            None => None,
        };
        let Some(proposal) = proposal else { break };
        let dp = data_plane.ok_or_else(|| {
            eyre::Report::new(SessionFault::internal(
                "live dial proposed a resize without a TCP data plane",
            ))
        })?;
        send_resize_proposal(dp, tx, proposal, resize).await?;
    }
    Ok(())
}

/// The error a failed send pipeline ended with, the destination's framed
/// reason preferred as [`prefer_peer_fault`] prefers it. Joining the
/// pipeline for its error is raced against a fault the destination frames,
/// so a send worker the break left waiting cannot hold this end either.
async fn send_plane_stopped_error(
    dp: &data_plane::SourceDataPlane,
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
) -> eyre::Report {
    let framed = async {
        loop {
            match events.recv().await {
                Some(SourceEvent::Fault(fault)) => break fault,
                Some(_) => continue,
                None => std::future::pending::<()>().await,
            }
        }
    };
    let dp_err = tokio::select! {
        biased;
        fault = framed => return eyre::Report::new(fault),
        dp_err = dp.stopped_error() => dp_err,
    };
    prefer_peer_fault(events, dp_err).await
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_source_input(
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    data_plane: Option<&data_plane::SourceDataPlane>,
    tx: &mut Box<dyn FrameTx>,
    resize: &mut SourceResizeState,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    loop {
        let proposal = async {
            match resize.proposals.as_mut() {
                Some(proposals) => proposals.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            event = events.recv() => {
                let event = event.ok_or_else(|| {
                    eyre::Report::new(SessionFault::internal(
                        "source receive half ended before NeedComplete",
                    ))
                })?;
                return process_source_event(
                    event,
                    pending,
                    resume,
                    need_complete,
                    data_plane,
                    resize,
                    small_file_probe,
                ).await;
            }
            proposal = proposal => {
                match proposal {
                    Some(proposal) => {
                        let dp = data_plane.ok_or_else(|| {
                            eyre::Report::new(SessionFault::internal(
                                "live dial proposed a resize without a TCP data plane",
                            ))
                        })?;
                        return send_resize_proposal(dp, tx, proposal, resize).await;
                    }
                    None => resize.proposals = None,
                }
            }
        }
    }
}

/// Handle one SOURCE control event. Need shape affects planning only; worker
/// count changes exclusively through the live dial proposal stream.
async fn process_source_event(
    event: SourceEvent,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    data_plane: Option<&data_plane::SourceDataPlane>,
    resize: &mut SourceResizeState,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    match event {
        SourceEvent::Need(header) => {
            if let Some(probe) = small_file_probe {
                let handler_started = probe.start();
                probe.note_need_event_hop(&header.relative_path, handler_started);
            }
            let process_started = small_file_probe.map(BoundSmallFileProbe::start);
            if *need_complete {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!("need for '{}' after NeedComplete", header.relative_path),
                )));
            }
            pending.push(header);
            if let (Some(probe), Some(started)) = (small_file_probe, process_started) {
                probe.note_need_handler_work(started.elapsed());
            }
            Ok(())
        }
        SourceEvent::ResumeNeed(header) => {
            if let Some(probe) = small_file_probe {
                let handler_started = probe.start();
                probe.note_need_event_hop(&header.relative_path, handler_started);
            }
            let process_started = small_file_probe.map(BoundSmallFileProbe::start);
            if *need_complete {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!(
                        "resume need for '{}' after NeedComplete",
                        header.relative_path
                    ),
                )));
            }
            // HELD until its BlockHashList arrives; no duplicate is
            // possible (the receive half's sent-map removal already
            // faults a second need for the same path).
            resume.held.insert(EntryName::of_header(&header), header);
            if let (Some(probe), Some(started)) = (small_file_probe, process_started) {
                probe.note_need_handler_work(started.elapsed());
            }
            Ok(())
        }
        SourceEvent::BlockHashes(list) => {
            // Validate the wire block size at ARRIVAL (review F5), not
            // when the record is eventually sent — pending plain files
            // go out first, and an already-invalid frame must fail fast.
            // A conforming destination clamps into this range (D5 /
            // D-2026-07-10-1); a matched contract version makes a
            // mismatch a violation, never a negotiation. The ceiling is the
            // CARRIER's (otp-7b, D-2026-07-10-2): binary data-plane
            // records take up to the wire block cap; in-stream frames
            // must stay under the gRPC frame limit.
            let ceiling = if data_plane.is_some() {
                MAX_DATA_PLANE_RESUME_BLOCK_SIZE
            } else {
                MAX_IN_STREAM_RESUME_BLOCK_SIZE
            };
            let bs = list.block_size as usize;
            if !(MIN_RESUME_BLOCK_SIZE..=ceiling).contains(&bs) {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!(
                        "BlockHashList for '{}' block_size {bs} outside \
                         [{MIN_RESUME_BLOCK_SIZE}, {ceiling}]",
                        list.relative_path
                    ),
                )));
            }
            if let Some(header) = resume.held.remove(list_exact(&list)) {
                resume.arrived.push((Some(header), list));
                return Ok(());
            }
            // TRANSFER_RULINGS T3: a later window, only in answer to the
            // request this end made for it, and only once.
            match resume.comparing.get_mut(list_exact(&list)) {
                Some(comparing) if comparing.awaiting => {
                    if list.block_size != comparing.block_size {
                        return Err(eyre::Report::new(SessionFault::protocol_violation(
                            format!(
                                "BlockHashList for '{}' changed its block_size from {} to {}",
                                list.relative_path, comparing.block_size, list.block_size
                            ),
                        )));
                    }
                    comparing.awaiting = false;
                    resume.arrived.push((None, list));
                    Ok(())
                }
                _ => Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!(
                        "BlockHashList for '{}' without a held resume need",
                        list.relative_path
                    ),
                ))),
            }
        }
        SourceEvent::NeedComplete => {
            if *need_complete {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    "duplicate NeedComplete",
                )));
            }
            // Ordered lane: the destination sends every BlockHashList
            // before its NeedComplete, so a still-held resume need here
            // means the peer broke the choreography — fail fast rather
            // than hang waiting for a list that can no longer arrive.
            if !resume.held.is_empty() {
                return Err(eyre::Report::new(SessionFault::protocol_violation(
                    format!(
                        "NeedComplete with {} resume need(s) missing their BlockHashList",
                        resume.held.len()
                    ),
                )));
            }
            *need_complete = true;
            Ok(())
        }
        SourceEvent::ResizeAck(ack) => {
            let dp = data_plane.ok_or_else(|| {
                eyre::Report::new(SessionFault::protocol_violation(
                    "DataPlaneResizeAck on a session with no data plane",
                ))
            })?;
            let Some(pending_r) = resize.take_pending_for_ack(&ack)? else {
                return Ok(());
            };
            let current = dp.dial().live_streams();
            validate_source_resize_ack(&pending_r, current, &ack)?;
            if ack.accepted {
                let membership = match pending_r.op {
                    DataPlaneResizeOp::Add => {
                        let token = pending_r.sub_token.as_deref().ok_or_else(|| {
                            eyre::Report::new(SessionFault::internal(
                                "pending ADD has no sub-token",
                            ))
                        })?;
                        dp.add_stream(pending_r.epoch, token).await?
                    }
                    DataPlaneResizeOp::Remove => {
                        if pending_r.sub_token.is_some() {
                            return Err(eyre::Report::new(SessionFault::internal(
                                "pending REMOVE carries a sub-token",
                            )));
                        }
                        dp.retire_stream().await?
                    }
                    DataPlaneResizeOp::Unspecified => {
                        return Err(eyre::Report::new(SessionFault::internal(
                            "pending resize has unspecified operation",
                        )))
                    }
                };
                let logical_count = match (pending_r.op, membership) {
                    (
                        DataPlaneResizeOp::Add,
                        MembershipOutcome::Joined { logical_count, .. }
                        | MembershipOutcome::JoinedThenEnded { logical_count, .. },
                    ) => logical_count,
                    (
                        DataPlaneResizeOp::Remove,
                        MembershipOutcome::RetireMarked { logical_count, .. }
                        | MembershipOutcome::AlreadyEnded { logical_count, .. },
                    ) => logical_count,
                    (_, other) => {
                        return Err(eyre::Report::new(SessionFault::internal(format!(
                            "accepted {} produced unexpected membership outcome {other:?}",
                            pending_r.op.as_str_name()
                        ))))
                    }
                };
                if logical_count != pending_r.target_streams as usize {
                    return Err(eyre::Report::new(SessionFault::internal(format!(
                        "accepted {} settled {logical_count} members, expected {}",
                        pending_r.op.as_str_name(),
                        pending_r.target_streams
                    ))));
                }
                #[cfg(test)]
                if let Some(gate) = &resize.membership_test_gate {
                    gate.hold().await;
                }
                dp.dial()
                    .resize_settled(pending_r.epoch, pending_r.target_streams as usize, true);
            } else {
                dp.dial().resize_settled(pending_r.epoch, current, false);
            }
            if let Some(trace) = dp.phase_trace() {
                trace.event(
                    "source_settled",
                    SessionPhaseFields {
                        action: Some(pending_r.op.as_str_name()),
                        epoch: Some(pending_r.epoch),
                        target_streams: Some(pending_r.target_streams),
                        live_streams: Some(dp.dial().live_streams() as u32),
                        accepted: Some(ack.accepted),
                        ..Default::default()
                    },
                );
            }
            resize.last_ack = Some(ack);
            Ok(())
        }
        SourceEvent::Summary(_) => Err(eyre::Report::new(SessionFault::protocol_violation(
            "TransferSummary before SourceDone",
        ))),
        SourceEvent::Fault(fault) => Err(eyre::Report::new(fault)),
    }
}

async fn send_resize_proposal(
    dp: &data_plane::SourceDataPlane,
    tx: &mut Box<dyn FrameTx>,
    proposal: crate::dial::ResizeProposal,
    resize: &mut SourceResizeState,
) -> Result<()> {
    if resize.pending.is_some() {
        dp.refuse_unsent_resize(proposal);
        return Err(eyre::Report::new(SessionFault::internal(
            "live dial emitted a second proposal while one is in flight",
        )));
    }
    if let Some(pending) = dp.prepare_resize(proposal)? {
        if let Some(trace) = dp.phase_trace() {
            trace.event(
                "resize_proposed",
                SessionPhaseFields {
                    action: Some(pending.op.as_str_name()),
                    epoch: Some(pending.epoch),
                    target_streams: Some(pending.target_streams),
                    live_streams: Some(dp.dial().live_streams() as u32),
                    ..Default::default()
                },
            );
        }
        if let Some(trace) = dp.phase_trace() {
            trace.event(
                "resize_send_begin",
                SessionPhaseFields {
                    action: Some(pending.op.as_str_name()),
                    epoch: Some(pending.epoch),
                    target_streams: Some(pending.target_streams),
                    live_streams: Some(dp.dial().live_streams() as u32),
                    ..Default::default()
                },
            );
        }
        let wire = DataPlaneResize {
            op: pending.op as i32,
            epoch: pending.epoch,
            target_stream_count: pending.target_streams,
            sub_token: pending.sub_token.clone().unwrap_or_default(),
        };
        if let Err(err) = tx.send(frame(Frame::Resize(wire))).await {
            dp.dial()
                .resize_settled(pending.epoch, dp.dial().live_streams(), false);
            return Err(err);
        }
        if let Some(trace) = dp.phase_trace() {
            trace.event(
                "resize_sent",
                SessionPhaseFields {
                    action: Some(pending.op.as_str_name()),
                    epoch: Some(pending.epoch),
                    target_streams: Some(pending.target_streams),
                    live_streams: Some(dp.dial().live_streams() as u32),
                    ..Default::default()
                },
            );
        }
        resize.pending = Some(pending);
    }
    Ok(())
}

/// Plan and admit one need-authorized batch to the TCP data plane. Shared by
/// the scan-overlap path and the post-manifest tail so batching, probes, phase
/// traces, and control-lane servicing cannot diverge between them.
#[allow(clippy::too_many_arguments)]
async fn queue_tcp_payload_batch(
    batch: Vec<FileHeader>,
    source: &Arc<dyn TransferSource>,
    plan_options: PlanOptions,
    data_plane: &data_plane::SourceDataPlane,
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    tx: &mut Box<dyn FrameTx>,
    resize: &mut SourceResizeState,
    phase_trace: Option<&BoundSessionPhaseTrace>,
    small_file_probe: Option<&BoundSmallFileProbe>,
    planner_batch_seq: &mut u64,
) -> Result<()> {
    let batch_count = batch.len() as u64;
    if let Some(trace) = phase_trace {
        trace.event(
            "planner_begin",
            SessionPhaseFields {
                batch: Some(*planner_batch_seq),
                count: Some(batch_count),
                ..Default::default()
            },
        );
    }
    let planner_input = batch.len();
    let planner_started = small_file_probe.map(BoundSmallFileProbe::start);
    let payloads = diff_planner::plan_push_payloads(batch, source.root(), plan_options)?;
    if let (Some(probe), Some(started)) = (small_file_probe, planner_started) {
        let (tar_shards, tar_members) = tar_payload_shape(&payloads);
        probe.note_planner(
            started.elapsed(),
            planner_input,
            payloads.len(),
            tar_shards,
            tar_members,
        );
    }
    if let Some(trace) = phase_trace {
        trace.event(
            "planner_end",
            SessionPhaseFields {
                batch: Some(*planner_batch_seq),
                count: Some(payloads.len() as u64),
                ..Default::default()
            },
        );
    }
    *planner_batch_seq += 1;
    queue_payloads_while_servicing_events(
        payloads,
        events,
        pending,
        resume,
        need_complete,
        data_plane,
        tx,
        resize,
        small_file_probe,
    )
    .await
}

/// Feed one planned batch into the shared bounded data-plane queue while
/// continuing to service the SOURCE control lane. Queue readiness is biased
/// first so epoch-0 work starts immediately; once backpressure applies,
/// resize ACKs apply ADD or REMOVE to that same queue and newly arriving needs
/// are retained for the next planner batch.
#[allow(clippy::too_many_arguments)]
async fn queue_payloads_while_servicing_events(
    payloads: Vec<TransferPayload>,
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    data_plane: &data_plane::SourceDataPlane,
    tx: &mut Box<dyn FrameTx>,
    resize: &mut SourceResizeState,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    for payload in payloads {
        let queued = data_plane.queue(payload);
        tokio::pin!(queued);
        loop {
            tokio::select! {
                biased;
                result = &mut queued => {
                    if let Err(dp_err) = result {
                        return Err(prefer_peer_fault(events, dp_err).await);
                    }
                    break;
                }
                event = events.recv() => {
                    let event = event.ok_or_else(|| {
                        eyre::Report::new(SessionFault::internal(
                            "source receive half ended while queueing data-plane payloads",
                        ))
                    })?;
                    process_source_event(
                        event,
                        pending,
                        resume,
                        need_complete,
                        Some(data_plane),
                        resize,
                        small_file_probe,
                    )
                    .await?;
                }
                proposal = async {
                    match resize.proposals.as_mut() {
                        Some(proposals) => proposals.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match proposal {
                        Some(proposal) => {
                            send_resize_proposal(data_plane, tx, proposal, resize).await?;
                        }
                        None => resize.proposals = None,
                    }
                }
            }
        }
    }
    Ok(())
}

fn stop_resize_intake(data_plane: &data_plane::SourceDataPlane, resize: &mut SourceResizeState) {
    if let Some(mut proposals) = resize.proposals.take() {
        proposals.close();
        while let Ok(proposal) = proposals.try_recv() {
            data_plane.refuse_unsent_resize(proposal);
        }
    }
}

/// Reconcile the one cancellation gap between the tuner claiming an epoch
/// and handing its proposal to the session driver. At this terminal point the
/// tuner is stopped, its proposal queue is drained, and every wire-owned
/// request has settled, so a dial-only pending epoch has no peer-visible
/// effect and must be refused at the unchanged membership.
fn refuse_orphaned_terminal_resize(
    data_plane: &data_plane::SourceDataPlane,
    resize: &SourceResizeState,
) -> Result<()> {
    if resize.pending.is_some() {
        return Err(eyre::Report::new(SessionFault::internal(
            "terminal resize reconciliation ran with a wire request still pending",
        )));
    }
    if !data_plane.dial().resize_pending() {
        return Ok(());
    }
    let epoch = data_plane
        .dial()
        .resize_epoch()
        .checked_add(1)
        .ok_or_else(|| {
            eyre::Report::new(SessionFault::internal(
                "orphaned data-plane resize epoch space exhausted",
            ))
        })?;
    let live = data_plane.dial().live_streams();
    data_plane.dial().resize_settled(epoch, live, false);
    if data_plane.dial().resize_pending() {
        return Err(eyre::Report::new(SessionFault::internal(
            "orphaned data-plane resize did not settle",
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn settle_inflight_resize(
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    pending: &mut Vec<FileHeader>,
    resume: &mut ResumeSendState,
    need_complete: &mut bool,
    data_plane: &data_plane::SourceDataPlane,
    tx: &mut Box<dyn FrameTx>,
    resize: &mut SourceResizeState,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    let _ = tx;
    while resize.pending.is_some() {
        let event = events.recv().await.ok_or_else(|| {
            eyre::Report::new(SessionFault::internal(
                "source receive half ended during data-plane resize",
            ))
        })?;
        process_source_event(
            event,
            pending,
            resume,
            need_complete,
            Some(data_plane),
            resize,
            small_file_probe,
        )
        .await?;
    }
    Ok(())
}

/// Await the next terminal signal the receive half forwards while the
/// data-plane drain is in progress (otp-4b-3). Used to race the drain: a
/// mid-transfer `SessionError` (e.g. a `CancelJob` → `CANCELLED`) must
/// abort the send and surface as the fault.
///
/// The drain runs after proposal intake stops and before `SourceDone` goes
/// out, so the event channel is drained and the peer sends nothing
/// but (possibly) an abort frame — no `Need`, `NeedComplete`, `ResizeAck`,
/// or `Summary` is legitimate here. So a `Fault` is returned as-is and any
/// OTHER event is surfaced as a protocol violation rather than silently
/// dropped (review otp-4b-3 F3): dropping it would defer or lose a
/// fail-fast error and, if the drain is itself stuck, hang. Parks forever
/// once the channel closes with no event so the data-plane future it
/// races decides the outcome instead.
async fn recv_peer_fault(events: &mut mpsc::UnboundedReceiver<SourceEvent>) -> SessionFault {
    match events.recv().await {
        Some(SourceEvent::Fault(fault)) => fault,
        Some(SourceEvent::Need(h) | SourceEvent::ResumeNeed(h)) => {
            SessionFault::protocol_violation(format!(
                "need for '{}' during the data-plane drain (after NeedComplete)",
                h.relative_path
            ))
        }
        Some(SourceEvent::BlockHashes(l)) => SessionFault::protocol_violation(format!(
            "BlockHashList for '{}' during the data-plane drain",
            l.relative_path
        )),
        Some(SourceEvent::NeedComplete) => {
            SessionFault::protocol_violation("duplicate NeedComplete during the data-plane drain")
        }
        Some(SourceEvent::ResizeAck(_)) => SessionFault::protocol_violation(
            "DataPlaneResizeAck during the data-plane drain (no resize is in flight)",
        ),
        Some(SourceEvent::Summary(_)) => {
            SessionFault::protocol_violation("TransferSummary before SourceDone")
        }
        None => std::future::pending().await,
    }
}

/// A data-plane operation (`queue`/`finish`) failed mid-transfer. The
/// break is usually the *symptom* of a peer abort — within
/// `TRANSFER_STALL_TIMEOUT` the peer (which runs the same stall guard on
/// its receive workers) always frames the real reason on the control
/// lane. Prefer that framed fault; fall back to the raw data-plane error
/// if the channel closes first or none arrives in that window.
///
/// Unlike `recv_peer_fault` (the finish()-drain select arm, which fails
/// fast on any stray event), this is called from BOTH error sites,
/// including the `queue()` error inside the payload loop — where a
/// legitimate `Need`/`NeedComplete`/`ResizeAck` may already be queued
/// ahead of the peer's `SessionError` (review otp-4b-3 pass-2 F1). So it
/// SKIPS non-fault events rather than treating them as violations: we are
/// already unwinding on a data-plane error, and the framed fault (or the
/// dp error) is the correct outcome, never a spurious protocol violation.
///
/// cr-r46-3: it waits only for a break that says the destination closed
/// the connection ([`peer_reason_window`]). A break of this end's own — a
/// payload it could not prepare, a write that stalled — takes a fault the
/// destination has already framed and is otherwise reported at once: the
/// destination now notices the socket this end gave up while its control
/// stream is open, and waits for THIS end's reason.
async fn prefer_peer_fault(
    events: &mut mpsc::UnboundedReceiver<SourceEvent>,
    dp_err: eyre::Report,
) -> eyre::Report {
    let window = peer_reason_window(&dp_err, TRANSFER_STALL_TIMEOUT);
    let framed = async {
        loop {
            match events.recv().await {
                Some(SourceEvent::Fault(fault)) => break Some(fault),
                // Skip a still-in-flight need/ack/complete: on this error
                // path the transfer is aborting, so the framed reason (or
                // the dp error) wins, not a stray-event violation.
                Some(_) => continue,
                // Receive half ended without framing a fault → the raw
                // data-plane error is the best available cause.
                None => break None,
            }
        }
    };
    match tokio::time::timeout(window, framed).await {
        Ok(Some(fault)) => eyre::Report::new(fault),
        Ok(None) | Err(_) => dp_err,
    }
}

/// cr-r46-3: whether a data-plane break says the PEER closed the
/// connection under this end — the symptom of the peer's own abort, whose
/// framed reason follows on the control lane — rather than a failure of
/// this end's own (a stall it judged, a payload it could not prepare or
/// write, a record it refused). Read from the structured `io::ErrorKind`
/// alone, never from a message.
fn peer_closed_the_connection(report: &eyre::Report) -> bool {
    use std::io::ErrorKind;
    let kind = report
        .downcast_ref::<SessionFault>()
        .and_then(|fault| fault.io_kind)
        .or_else(|| {
            report
                .chain()
                .find_map(|cause| cause.downcast_ref::<std::io::Error>())
                .map(std::io::Error::kind)
        });
    matches!(
        kind,
        Some(
            ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::NotConnected
                | ErrorKind::UnexpectedEof
        )
    )
}

/// cr-r46-3: how long a data-plane break waits for the peer's framed
/// reason — `window` when the peer closed the connection, nothing when the
/// break is this end's own (a reason the peer has already framed is still
/// taken). Both ends now notice a data connection given up while the
/// control stream is open; were both to wait on every break, the end that
/// gave the connection up would wait for the other, and each would end
/// with the other's symptom instead of the cause.
fn peer_reason_window(report: &eyre::Report, window: std::time::Duration) -> std::time::Duration {
    if peer_closed_the_connection(report) {
        window
    } else {
        std::time::Duration::ZERO
    }
}

/// cr-r49-3: the failure arm of the one construction every wait of a
/// session end goes through while its data plane runs. Each end's whole
/// driver — every wait for a control frame, every control send the peer
/// may not be reading, every resize it settles, every long step of its own
/// — is one arm of a biased `select!` whose other arm, polled first so a
/// driver that is always ready cannot starve it, is this: it resolves once
/// a worker of the plane has failed, and the driver is dropped where it
/// waits (what it may be waiting in is safe to drop for an end about to
/// fail: a blocking step aborts through its drop guard, the send pipeline
/// and a receive worker's failure are kept in their planes) and the plane
/// is asked for the failure. A wait added to the driver later is cut short
/// too, without naming the failure. No plane, no failure: it never
/// resolves. (A `select!` in place, not a function the driver is handed
/// to: a debug build copies a future that large onto the stack at every
/// move, and the sessions must fit a small stack — `tests/stack_budget.rs`.)
async fn worker_failure(failed: Option<&data_plane::WorkerFailed>) {
    match failed {
        Some(failed) => failed.wait().await,
        None => std::future::pending().await,
    }
}

/// cr-r46-3: the DESTINATION's twin of [`prefer_peer_fault`]. A receive
/// worker failed while the control stream was open. When the break says
/// the source closed the connection — the symptom of its own abort, which
/// closes its sockets and then frames its reason on the control lane —
/// prefer that framed fault when it arrives within `window` (the receive
/// stall limit); whatever else the source sends meanwhile is passed over,
/// as the session is already unwinding. A break of this end's own (the
/// stall limit, a record refused) takes only a fault already framed
/// ([`peer_reason_window`]). The worker's own error is the outcome once
/// the source has said `SourceDone` (it did not abort), has closed the
/// stream, or has framed nothing in time.
async fn prefer_peer_error(
    transport: &mut FrameTransport,
    receive_err: eyre::Report,
    window: std::time::Duration,
) -> eyre::Report {
    let window = peer_reason_window(&receive_err, window);
    let framed = async {
        loop {
            match transport.recv().await {
                Ok(Some(TransferFrame {
                    frame: Some(Frame::Error(err)),
                })) => break Some(err),
                Ok(Some(TransferFrame {
                    frame: Some(Frame::SourceDone(_)),
                }))
                | Ok(None)
                | Err(_) => break None,
                Ok(Some(_)) => continue,
            }
        }
    };
    match tokio::time::timeout(window, framed).await {
        Ok(Some(err)) => eyre::Report::new(SessionFault::from_wire(err)),
        Ok(None) | Err(_) => receive_err,
    }
}

/// Conservative encoded cost of one hydrated `TarShardHeader` member.
/// Manifest headers declare named-stream sizes but omit their content; the
/// source hydrates that content only after planning. Account for those future
/// bytes and their nested protobuf delimiters before choosing a shard shape.
fn in_stream_tar_header_cost(header: &FileHeader) -> usize {
    use prost::Message;

    let stream_count = header
        .windows_metadata
        .as_ref()
        .map_or(0, |metadata| metadata.named_streams.len());
    let content_bytes =
        usize::try_from(crate::windows_metadata::payload_bytes(header)).unwrap_or(usize::MAX);
    header
        .encoded_len()
        .saturating_add(5)
        .saturating_add(content_bytes)
        // Content-field and nested-message delimiters can grow when payload
        // bytes are hydrated. Twelve bytes per stream plus outer slack is
        // deliberately conservative for the 2 MiB per-file contract cap.
        .saturating_add(stream_count.saturating_mul(12))
        .saturating_add(16)
}

/// Split any planned tar shard whose hydrated `TarShardHeader` member
/// list would exceed `max_encoded` into consecutive smaller shards
/// (review otp-8 F2 — the in-stream carrier's frame-limit bound; cap
/// rationale at [`MAX_IN_STREAM_TAR_HEADER_BYTES`]). Order and file
/// set are preserved; non-shard payloads pass through untouched. Pure,
/// so the bound is unit-testable without a 4 MiB fixture.
fn bound_in_stream_tar_headers(
    payloads: Vec<TransferPayload>,
    max_encoded: usize,
) -> Vec<TransferPayload> {
    let mut out = Vec::with_capacity(payloads.len());
    for payload in payloads {
        match payload {
            TransferPayload::TarShard { headers } => {
                let mut cur: Vec<FileHeader> = Vec::new();
                let mut cur_bytes = 0usize;
                for header in headers {
                    let cost = in_stream_tar_header_cost(&header);
                    if !cur.is_empty() && cur_bytes + cost > max_encoded {
                        out.push(TransferPayload::TarShard {
                            headers: std::mem::take(&mut cur),
                        });
                        cur_bytes = 0;
                    }
                    if cost > max_encoded {
                        // One member cannot be split further. The individual
                        // file carrier has its own bounded record and avoids
                        // creating an oversized tar-header frame.
                        out.push(TransferPayload::File(header));
                    } else {
                        cur_bytes += cost;
                        cur.push(header);
                    }
                }
                if !cur.is_empty() {
                    out.push(TransferPayload::TarShard { headers: cur });
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Plan one batch of needed headers with the engine planner and emit
/// the resulting payload records per the in-stream grammar.
async fn send_payload_records(
    tx: &mut Box<dyn FrameTx>,
    source: &Arc<dyn TransferSource>,
    plan_options: PlanOptions,
    batch: Vec<FileHeader>,
    read_buf: &mut [u8],
    progress: Option<&RemoteTransferProgress>,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<()> {
    let planner_input = batch.len();
    let planner_started = small_file_probe.map(BoundSmallFileProbe::start);
    let payloads = diff_planner::plan_push_payloads(batch, source.root(), plan_options)?;
    if let (Some(probe), Some(started)) = (small_file_probe, planner_started) {
        let (tar_shards, tar_members) = tar_payload_shape(&payloads);
        probe.note_planner(
            started.elapsed(),
            planner_input,
            payloads.len(),
            tar_shards,
            tar_members,
        );
    }
    // In-stream only: every shard's header frame must clear the tonic
    // frame limit (review otp-8 F2). The data-plane branch keeps the
    // planner's shards whole — its records are not protobuf frames.
    let payloads = bound_in_stream_tar_headers(payloads, MAX_IN_STREAM_TAR_HEADER_BYTES);
    // Progress convention (otp-10a): identical to the data-plane sink
    // pipeline — per-file lane, planned manifest sizes, one
    // `Payload{0, size}` + `FileComplete` pair per file after its
    // record completes. Both carriers therefore report the same shape.
    //
    // Both halves are optimistic by construction: this end knows only
    // that the record was SENT, so it cannot filter out a file the
    // destination could not write. `source_send_half` reconciles the two
    // lanes against the destination's summary at close (pfc-4,
    // cr-pfc2-2) — do not add per-file filtering here, there is nothing
    // to filter against.
    async fn report_files(progress: Option<&RemoteTransferProgress>, files: &[(EntryName, u64)]) {
        if let Some(p) = progress {
            for (name, size) in files {
                p.report_payload(0, *size);
                p.report_file_complete(name.clone()).await;
            }
        }
    }
    for payload in payloads {
        match source.prepare_payload(payload).await? {
            // ssc-4 (D-E): the source could not prepare this file (its
            // metadata hydration failed) — skip it before announcement,
            // exactly as an open failure.
            PreparedPayload::Skipped(failure) => {
                tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                    relative_path: failure.relative_path,
                    reason: failure.reason,
                    raw_relative_path: failure.raw_relative_path.unwrap_or_default(),
                    left_in_place: false,
                    path_shortened: false,
                    left_unknown: false,
                    failed_path_at: 0,
                    unread: false,
                    same_file: false,
                    same_file_as: String::new(),
                    same_file_as_raw: Vec::new(),
                    entry_kind: crate::generated::ManifestEntryKind::File as i32,
                    link_failure: crate::generated::LinkFailure::None as i32,
                })))
                .await?;
            }
            PreparedPayload::File(header) => {
                // Contract v7 (SOURCE_SIDE_CONTAINMENT D-A/D-C): open and
                // stat BEFORE announcing the record, so a file that
                // cannot be opened or whose size no longer matches the
                // manifest is SKIPPED — nothing of it goes on the wire —
                // instead of killing the session. Every reason starts
                // with `source:`; the destination reports it through the
                // same chokepoint as its own contained failures.
                let mut reader = match source.open_file(&header).await {
                    Ok(reader) => reader,
                    Err(err) => {
                        tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                            relative_path: header.relative_path.clone(),
                            reason: format!("source: cannot open: {err:#}"),
                            raw_relative_path: header.raw_relative_path.clone().unwrap_or_default(),
                            left_in_place: false,
                            path_shortened: false,
                            left_unknown: false,
                            failed_path_at: 0,
                            unread: false,
                            same_file: false,
                            same_file_as: String::new(),
                            same_file_as_raw: Vec::new(),
                            entry_kind: crate::generated::ManifestEntryKind::File as i32,
                            link_failure: crate::generated::LinkFailure::None as i32,
                        })))
                        .await?;
                        continue;
                    }
                };
                // cr-ssc1-5: a metadata failure on the opened handle is
                // that file's failure, exactly like an open failure.
                let now = match reader.len().await {
                    Ok(now) => now,
                    Err(err) => {
                        tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                            relative_path: header.relative_path.clone(),
                            reason: format!("source: cannot read metadata: {err}"),
                            raw_relative_path: header.raw_relative_path.clone().unwrap_or_default(),
                            left_in_place: false,
                            path_shortened: false,
                            left_unknown: false,
                            failed_path_at: 0,
                            unread: false,
                            same_file: false,
                            same_file_as: String::new(),
                            same_file_as_raw: Vec::new(),
                            entry_kind: crate::generated::ManifestEntryKind::File as i32,
                            link_failure: crate::generated::LinkFailure::None as i32,
                        })))
                        .await?;
                        continue;
                    }
                };
                if now != header.size {
                    tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                        relative_path: header.relative_path.clone(),
                        reason: format!(
                            "source: changed size during transfer (manifest {} bytes, now {now})",
                            header.size
                        ),
                        raw_relative_path: header.raw_relative_path.clone().unwrap_or_default(),
                        left_in_place: false,
                        path_shortened: false,
                        left_unknown: false,
                        failed_path_at: 0,
                        unread: false,
                        same_file: false,
                        same_file_as: String::new(),
                        same_file_as_raw: Vec::new(),
                        entry_kind: crate::generated::ManifestEntryKind::File as i32,
                        link_failure: crate::generated::LinkFailure::None as i32,
                    })))
                    .await?;
                    continue;
                }
                tx.send(frame(Frame::FileBegin(header.clone()))).await?;
                // ssc-3 (D-C/D-D, D-2026-09-28-2): the body is bounded by
                // the manifest size; a read error or a short read closes
                // the record FAILED — the destination discards the
                // partial and reports the file — and the same handle is
                // re-stat'ed after the body so a file that changed while
                // being read is retracted instead of delivered as a stale
                // prefix under a stale mtime. Only transport errors (`?`)
                // end the session.
                let mut remaining = header.size;
                let mut failed: Option<String> = None;
                while remaining > 0 {
                    let want = read_buf.len().min(remaining as usize);
                    let got = match reader.read(&mut read_buf[..want]).await {
                        Ok(got) => got,
                        Err(e) => {
                            failed = Some(format!("source: read error: {e}"));
                            break;
                        }
                    };
                    if got == 0 {
                        // Shorter on disk than the manifest promised —
                        // the record can no longer complete at
                        // header.size; retract rather than pad.
                        let read_so_far = header.size - remaining;
                        let now = reader.len().await.unwrap_or(read_so_far);
                        failed = Some(changed_size_reason(header.size, now));
                        break;
                    }
                    tx.send(frame(Frame::FileData(FileData {
                        content: read_buf[..got].to_vec(),
                    })))
                    .await?;
                    remaining -= got as u64;
                }
                if failed.is_none() {
                    match reader.len().await {
                        Ok(now) if now != header.size => {
                            failed = Some(changed_size_reason(header.size, now));
                        }
                        Ok(_) => {}
                        Err(e) => failed = Some(format!("source: cannot stat after read: {e}")),
                    }
                }
                if let Some(reason) = failed {
                    tx.send(frame(Frame::FileEnd(crate::generated::RecordEnd {
                        ok: false,
                        reason,
                    })))
                    .await?;
                    continue;
                }
                tx.send(frame(Frame::FileEnd(crate::generated::RecordEnd {
                    ok: true,
                    reason: String::new(),
                })))
                .await?;
                report_files(
                    progress,
                    &[(
                        EntryName::of_header(&header),
                        header
                            .size
                            .saturating_add(crate::windows_metadata::payload_bytes(&header)),
                    )],
                )
                .await;
            }
            PreparedPayload::TarShard {
                headers,
                data,
                skipped,
            } => {
                // ssc-2: members the packer could not deliver as promised
                // are closed at the destination by a skip record BEFORE
                // the shard header, so the header's member list is a
                // strict subset of what was granted and the ledger sees
                // every planned member settle exactly once.
                for failure in skipped {
                    tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                        relative_path: failure.relative_path,
                        reason: failure.reason,
                        raw_relative_path: failure.raw_relative_path.unwrap_or_default(),
                        left_in_place: false,
                        path_shortened: false,
                        left_unknown: false,
                        failed_path_at: 0,
                        unread: false,
                        same_file: false,
                        same_file_as: String::new(),
                        same_file_as_raw: Vec::new(),
                        entry_kind: crate::generated::ManifestEntryKind::File as i32,
                        link_failure: crate::generated::LinkFailure::None as i32,
                    })))
                    .await?;
                }
                if headers.is_empty() {
                    // Every member was skipped: no shard record at all.
                    continue;
                }
                let shard_files: Vec<(EntryName, u64)> = headers
                    .iter()
                    .map(|h| {
                        (
                            EntryName::of_header(h),
                            h.size
                                .saturating_add(crate::windows_metadata::payload_bytes(h)),
                        )
                    })
                    .collect();
                tx.send(frame(Frame::TarShardHeader(TarShardHeader {
                    files: headers,
                    archive_size: data.len() as u64,
                })))
                .await?;
                for chunk in data.chunks(IN_STREAM_CHUNK) {
                    tx.send(frame(Frame::TarShardChunk(
                        crate::generated::TarShardChunk {
                            content: chunk.to_vec(),
                        },
                    )))
                    .await?;
                }
                tx.send(frame(Frame::TarShardComplete(TarShardComplete {})))
                    .await?;
                report_files(progress, &shard_files).await;
            }
            PreparedPayload::FileBlock { .. }
            | PreparedPayload::FileBlockComplete { .. }
            | PreparedPayload::ResumeFile { .. } => {
                // The outbound planner never emits these: resume block
                // records are choreography-originated (otp-7a in-stream,
                // otp-7b data plane), never planned.
                eyre::bail!("resume payload planned by the outbound planner");
            }
        }
    }
    Ok(())
}

fn tar_payload_shape(payloads: &[TransferPayload]) -> (usize, usize) {
    payloads.iter().fold((0, 0), |(shards, members), payload| {
        if let TransferPayload::TarShard { headers } = payload {
            (shards + 1, members + headers.len())
        } else {
            (shards, members)
        }
    })
}

/// Hydrate an in-stream resume header through the shared payload-preparation
/// hook, carrying what its comparing came to (TRANSFER_RULINGS T3) through
/// untouched — the data-plane path consumes the same composite payload
/// directly.
async fn prepare_in_stream_resume(
    source: &Arc<dyn TransferSource>,
    header: FileHeader,
    plan: crate::remote::transfer::resume_diff::ResumePlan,
) -> Result<InStreamResumePrepared> {
    let prepared = source
        .prepare_payload(TransferPayload::ResumeFile { header, plan })
        .await?;
    match prepared {
        PreparedPayload::ResumeFile { header, plan } => {
            Ok(InStreamResumePrepared::Ready(header, plan))
        }
        // ssc-4 (D-E): hydration failed for this resume-flagged file —
        // the caller skips it (Granted(resume) → Failed at the
        // destination) instead of faulting the session.
        PreparedPayload::Skipped(failure) => Ok(InStreamResumePrepared::Skipped(failure)),
        _ => Err(eyre::eyre!(
            "resume metadata preparation returned a non-resume payload"
        )),
    }
}

/// [`prepare_in_stream_resume`]'s per-file outcome (ssc-4).
enum InStreamResumePrepared {
    Ready(FileHeader, crate::remote::transfer::resume_diff::ResumePlan),
    Skipped(crate::remote::transfer::sink::FileFailure),
}

/// TRANSFER_RULINGS T3: act on one window of a resumed file's hashes that
/// has come — the file's first, with its `header`, or the one this end
/// asked for. The window is compared with the source's own blocks, and the
/// comparing goes on — the next window asked for, and the source's own
/// blocks of it hashed while the destination hashes its — only while the
/// window shows that what stands there is this file's
/// ([`crate::copy::file_copy::resume::resume_window_goes_on`]). Otherwise,
/// or at the end of what the destination has, it stops: the destination is
/// told (where it has more), and the file goes to its block phase with
/// what was compared. A source that cannot open or read the file stops it
/// as well, and the file is skipped with its reason — nothing of it was
/// sent.
async fn advance_resume_comparison(
    tx: &mut Box<dyn FrameTx>,
    source: &Arc<dyn TransferSource>,
    resume: &mut ResumeSendState,
    header: Option<FileHeader>,
    list: BlockHashList,
) -> Result<()> {
    use crate::copy::{
        resume_first_window_blocks, resume_next_window_blocks, resume_window_goes_on,
    };
    use crate::remote::transfer::resume_diff::{ResumeBlockDiff, ResumePlan};
    let name = EntryName::of(&list.relative_path, list.raw_relative_path.as_deref());
    let path = name.text.clone();
    let block_size = list.block_size as usize;
    let first = header.is_some();
    let mut comparing = match header {
        Some(header) => match ResumeBlockDiff::open(source, &header, block_size).await {
            Ok(diff) => ResumeComparing {
                header,
                block_size: list.block_size,
                diff,
                asked: resume_first_window_blocks(block_size).max(list.hashes.len() as u64),
                awaiting: false,
                hashes_received: 0,
                blocks_held: list.blocks_held,
                failed: None,
            },
            Err(err) => {
                if list.more {
                    send_window_request(tx, &name, 0).await?;
                }
                resume.ready.push((
                    header,
                    ResumePlan::skipped(ResumeBlockDiff::skip_reason(&err)),
                ));
                return Ok(());
            }
        },
        None => resume.comparing.remove(name.exact()).ok_or_else(|| {
            eyre::Report::new(SessionFault::internal(format!(
                "no comparing for the window of '{path}'"
            )))
        })?,
    };
    let violation = |message: String| eyre::Report::new(SessionFault::protocol_violation(message));
    if list.hashes.len() as u64 > comparing.asked && !first {
        return Err(violation(format!(
            "BlockHashList for '{path}' carries {} hashes; {} were asked for",
            list.hashes.len(),
            comparing.asked
        )));
    }
    if list.first_block != comparing.diff.compared_blocks() {
        return Err(violation(format!(
            "BlockHashList for '{path}' begins at block {}; the comparing stands at {}",
            list.first_block,
            comparing.diff.compared_blocks()
        )));
    }
    if list.withdrawn && (first || list.more || !list.hashes.is_empty()) {
        return Err(violation(format!(
            "BlockHashList for '{path}' withdraws what it cannot: a first window, \
             or one with hashes or more to come"
        )));
    }
    comparing.hashes_received += list.hashes.len() as u64;
    let verdict = match comparing.failed.take() {
        Some(reason) => Err(reason),
        None if list.withdrawn => {
            comparing.diff.withdraw();
            Ok(None)
        }
        None => comparing
            .diff
            .compare_window(&list.hashes)
            .await
            .map(Some)
            .map_err(|err| err.to_string()),
    };
    let goes_on = match &verdict {
        Ok(Some(window)) => {
            list.more
                && !comparing.diff.at_end()
                && resume_window_goes_on(window.matched, window.compared)
        }
        Ok(None) | Err(_) => false,
    };
    if goes_on {
        // Never more than the destination has left to hash.
        let left = comparing
            .blocks_held
            .saturating_sub(comparing.diff.compared_blocks());
        let next = resume_next_window_blocks(comparing.asked, block_size).min(left.max(1));
        send_window_request(tx, &name, next).await?;
        comparing.asked = next;
        comparing.awaiting = true;
        // The source's own next blocks are hashed while the destination
        // hashes its: they are compared once its window comes.
        if let Err(err) = comparing.diff.read_ahead(next).await {
            comparing.failed = Some(err.to_string());
        }
        resume.comparing.insert(name, comparing);
        return Ok(());
    }
    if list.more {
        send_window_request(tx, &name, 0).await?;
    }
    let tally = comparing.diff.tally();
    crate::remote::instrumentation::record_resume_source(
        tally.windows,
        comparing.hashes_received,
        tally.hashed,
        tally.compared,
        tally.reused,
    );
    let plan = match verdict {
        Ok(_) => ResumePlan::compared(comparing.diff),
        Err(reason) => ResumePlan::skipped(reason),
    };
    resume.ready.push((comparing.header, plan));
    Ok(())
}

/// TRANSFER_RULINGS T3: ask the destination for the next `blocks` hashes of
/// the entry `name`, or — 0 — say this end has stopped comparing it.
async fn send_window_request(
    tx: &mut Box<dyn FrameTx>,
    name: &EntryName,
    blocks: u64,
) -> Result<()> {
    tx.send(frame(Frame::ResumeWindow(ResumeWindowRequest {
        relative_path: name.text.clone(),
        blocks: u32::try_from(blocks).unwrap_or(u32::MAX),
        raw_relative_path: name.raw.clone(),
    })))
    .await
}

/// otp-7a: the SOURCE-side block phase for one resume-flagged need over
/// the IN-STREAM carrier — a session free helper, deliberately not a
/// `TransferSource` method (plan D3: it needs only `open_file` + blake3,
/// and keeping it off the trait spares every future source impl from
/// re-implementing it, the same reasoning that made `FilteredSource`
/// the one filter chokepoint).
///
/// The diff itself — read sequentially at the block size the
/// DESTINATION chose (plan D5; range-validated at frame arrival),
/// blake3 each block, treat an index beyond the list, a differing hash,
/// or a MALFORMED hash as stale (plan D1, the graceful stale-partial
/// fallback) — is [`ResumeBlockDiff`], shared verbatim with the data
/// plane's `DataPlaneSink` (otp-7b) so both carriers keep one staleness
/// semantic. Ends with `BlockTransferComplete{total_bytes =
/// header.size}`; the manifest promised `header.size`, so EOF-short
/// aborts exactly as a whole-file record does.
async fn send_resume_block_records(
    tx: &mut Box<dyn FrameTx>,
    header: &FileHeader,
    plan: crate::remote::transfer::resume_diff::ResumePlan,
    progress: Option<&RemoteTransferProgress>,
) -> Result<()> {
    use crate::remote::transfer::resume_diff::{ResumeDiffEvent, ResumeSend};
    // TRANSFER_RULINGS T3: the comparing ended before this record; what it
    // found is sent. Contract v7: a source that could not open or read the
    // file skips it before any block goes out (the same rule as a
    // whole-file record).
    let mut diff = match plan.take() {
        Some(ResumeSend::Compared(diff)) => diff,
        Some(ResumeSend::Skipped(reason)) => {
            tx.send(frame(Frame::FileSkipped(crate::generated::FileFailure {
                relative_path: header.relative_path.clone(),
                reason,
                raw_relative_path: header.raw_relative_path.clone().unwrap_or_default(),
                left_in_place: false,
                path_shortened: false,
                left_unknown: false,
                failed_path_at: 0,
                unread: false,
                same_file: false,
                same_file_as: String::new(),
                same_file_as_raw: Vec::new(),
                entry_kind: crate::generated::ManifestEntryKind::File as i32,
                link_failure: crate::generated::LinkFailure::None as i32,
            })))
            .await?;
            return Ok(());
        }
        None => eyre::bail!(
            "the resume plan for '{}' was taken twice",
            header.relative_path
        ),
    };
    // TRANSFER_RULINGS T3: the rest goes in pieces as large as one frame
    // of this carrier takes (D-2026-07-10-1).
    diff.send_rest_in(MAX_IN_STREAM_RESUME_BLOCK_SIZE);
    let mut stale_bytes: u64 = 0;
    // ssc-3 (A10): a source read error or short read mid-diff closes the
    // record FAILED — the destination leaves the partial unstamped and
    // reports the file — instead of ending the session. The diff's
    // errors are `source:`-prefixed by construction (it reads nothing
    // but the source).
    let mut failed: Option<String> = None;
    loop {
        match diff.next_event().await {
            Ok(Some(ResumeDiffEvent::Stale { offset, bytes })) => {
                stale_bytes += bytes.len() as u64;
                tx.send(frame(Frame::Block(BlockTransfer {
                    relative_path: header.relative_path.clone(),
                    offset,
                    content: bytes.to_vec(),
                    raw_relative_path: header.raw_relative_path.clone(),
                })))
                .await?;
            }
            Ok(None) => break,
            Err(err) => {
                failed = Some(err.to_string());
                break;
            }
        }
    }
    let ok = failed.is_none();
    tx.send(frame(Frame::BlockComplete(BlockTransferComplete {
        relative_path: header.relative_path.clone(),
        total_bytes: header.size,
        windows_metadata: header.windows_metadata.clone(),
        ok,
        reason: failed.unwrap_or_default(),
        raw_relative_path: header.raw_relative_path.clone(),
    })))
    .await?;
    if !ok {
        return Ok(());
    }
    // review otp-10a F6: a resumed file finishes like any other (w6-1:
    // per-file lane, counted once); its bytes are the stale blocks
    // actually sent — the same convention as the data-plane carrier.
    if let Some(p) = progress {
        p.report_payload(
            0,
            stale_bytes.saturating_add(crate::windows_metadata::payload_bytes(header)),
        );
        p.report_file_complete(EntryName::of_header(header)).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DESTINATION driver
// ---------------------------------------------------------------------------

/// What the destination end can report after a completed session.
#[derive(Debug, Clone)]
pub struct DestinationOutcome {
    /// The summary this end computed and sent (contract: DESTINATION
    /// is the scorer).
    pub summary: TransferSummary,
    /// Paths this end put on the need list, in emission order. The
    /// role suite pins these identical across role assignments — the
    /// executable form of the owner's invariance requirement.
    pub needed_paths: Vec<String>,
    /// Final settled logical data-plane membership (epoch 0 plus accepted
    /// ADD/REMOVE epochs), or `None` for the in-stream carrier. This is not
    /// the cumulative number of sockets ever opened.
    pub data_plane_streams: Option<usize>,
    /// Files whose attributes this end repaired in place at diff time
    /// instead of re-requesting their bytes (pfc-6). Destination-local by
    /// design: the wire `TransferSummary` is not extended for it, so a
    /// remote destination repairs without the initiator seeing the count.
    pub files_repaired: u64,
    /// TRANSFER_RULINGS T2 (a dry run): two names a dry run would make where
    /// nothing stands that differ only in case — destination-local, as a dry
    /// run is: see [`UnseenClash`].
    pub unseen_clash: Option<UnseenClash>,
}

/// TRANSFER_RULINGS T2 (a dry run): a dry run claims by looking, so where
/// something stands at a name it finds the clash as a run would. Where
/// nothing stands it cannot know that two names will be one file there: two
/// names in one folder that differ only in case (the Unicode simple case
/// fold) are one file at a destination that folds case, and only a run can
/// find that. The first such pair it would make, and how many more names it
/// would make that differ only in case from another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnseenClash {
    pub first: crate::claims::EntryName,
    pub second: crate::claims::EntryName,
    pub more: u64,
}

/// The names a dry run would make where nothing stands, by folder and by
/// their letters folded to one case ([`UnseenClash`]).
///
/// manifest-key-display-text: by the folder's exact bytes, and a leaf that is
/// text by its letters folded; a leaf that is not text is folded by nothing
/// (no filesystem folds bytes that are no text) and is not noted. By the
/// text shown for them, `x` + byte `80` and `x` + byte `81` — one text,
/// `x` + U+FFFD — were said to differ only in case.
#[derive(Debug, Default)]
struct UnseenFolds {
    by_fold: HashMap<(Vec<u8>, String), Vec<crate::claims::EntryName>>,
}

impl UnseenFolds {
    /// Note an entry the run would make where nothing stands.
    fn note(&mut self, name: crate::claims::EntryName) {
        let exact = name.exact();
        let (folder, leaf) = match exact.iter().rposition(|byte| *byte == b'/') {
            Some(at) => (&exact[..at], &exact[at + 1..]),
            None => (&exact[..0], exact),
        };
        let Ok(leaf) = std::str::from_utf8(leaf) else {
            return;
        };
        let key = (folder.to_vec(), fold_case(leaf));
        let names = self.by_fold.entry(key).or_default();
        if !names.contains(&name) {
            names.push(name);
        }
    }

    /// What is said of them: the pair that comes first by name, the lesser
    /// of the two first, and how many more names differ only in case from
    /// another. By name, never by the order the names were met in: the
    /// checkers run side by side, and what a run says of one tree is the
    /// same every time (tr-t2d: the pair was said in either order, run by
    /// run).
    fn clash(&self) -> Option<UnseenClash> {
        fn by_name(name: &crate::claims::EntryName) -> (&str, Option<&[u8]>) {
            (name.text.as_str(), name.raw.as_deref())
        }
        let mut differing = 0u64;
        let mut least: Option<(&crate::claims::EntryName, &crate::claims::EntryName)> = None;
        for names in self.by_fold.values().filter(|names| names.len() > 1) {
            let mut sorted: Vec<&crate::claims::EntryName> = names.iter().collect();
            sorted.sort_by(|a, b| by_name(a).cmp(&by_name(b)));
            differing = differing.saturating_add(sorted.len() as u64 - 1);
            if least.is_none_or(|(first, _)| by_name(sorted[0]) < by_name(first)) {
                least = Some((sorted[0], sorted[1]));
            }
        }
        let (first, second) = least?;
        Some(UnseenClash {
            first: first.clone(),
            second: second.clone(),
            more: differing - 1,
        })
    }
}

/// `name` with each letter folded to one case — the letter of the lowest
/// code point among those sharing its Unicode simple case fold
/// (`crate::case_fold::case_variants`), so `k`, `K` and the Kelvin sign are
/// one.
fn fold_case(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii() {
                c.to_ascii_uppercase()
            } else {
                crate::case_fold::case_variants(c)
                    .first()
                    .copied()
                    .unwrap_or(c)
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
enum DestinationResizeDecision {
    Apply(DataPlaneResizeOp),
    Refuse,
    Replay(DataPlaneResizeAck),
}

/// Receiver-side logical membership authority shared by both connection
/// layouts. Socket acquisition remains role-specific, but epoch validation,
/// bounds, duplicate replay, terminal refusal, and the exposed final count do
/// not know which end opened the control connection.
#[derive(Debug)]
struct DestinationResizeState {
    settled_epoch: u32,
    live_streams: usize,
    peak_streams: usize,
    ceiling: usize,
    refused: bool,
    last_request: Option<DataPlaneResize>,
    last_ack: Option<DataPlaneResizeAck>,
}

impl DestinationResizeState {
    fn new(live_streams: usize, ceiling: usize) -> Self {
        debug_assert!((1..=ceiling).contains(&live_streams));
        Self {
            settled_epoch: 0,
            live_streams,
            peak_streams: live_streams,
            ceiling,
            refused: false,
            last_request: None,
            last_ack: None,
        }
    }

    fn classify(&self, request: &DataPlaneResize) -> Result<DestinationResizeDecision> {
        if request.epoch == self.settled_epoch {
            return match (&self.last_request, &self.last_ack) {
                (Some(last_request), Some(last_ack)) if last_request == request => {
                    Ok(DestinationResizeDecision::Replay(*last_ack))
                }
                _ => Err(violation(format!(
                    "changed or unsolicited duplicate DataPlaneResize epoch {}",
                    request.epoch
                ))),
            };
        }

        if request.epoch < self.settled_epoch {
            return Err(violation(format!(
                "stale DataPlaneResize epoch {} after settled epoch {}",
                request.epoch, self.settled_epoch
            )));
        }
        let expected_epoch = self
            .settled_epoch
            .checked_add(1)
            .ok_or_else(|| violation("data-plane resize epoch space exhausted".to_string()))?;
        if request.epoch != expected_epoch {
            return Err(violation(format!(
                "DataPlaneResize epoch {} while next epoch is {expected_epoch}",
                request.epoch
            )));
        }
        if self.refused {
            return Err(violation(format!(
                "DataPlaneResize epoch {} after terminal refusal",
                request.epoch
            )));
        }

        let op = DataPlaneResizeOp::try_from(request.op).map_err(|_| {
            violation(format!(
                "unsupported data-plane resize op value {}",
                request.op
            ))
        })?;
        match op {
            DataPlaneResizeOp::Add => {
                if request.sub_token.len() != crate::remote::transfer::SUB_TOKEN_LEN {
                    return Err(violation(
                        "DataPlaneResize ADD sub_token must be 16 bytes".to_string(),
                    ));
                }
                let expected_target = self
                    .live_streams
                    .checked_add(1)
                    .ok_or_else(|| violation("data-plane stream count overflow".to_string()))?;
                if request.target_stream_count as usize != expected_target {
                    return Err(violation(format!(
                        "DataPlaneResize ADD target {} from live {} must be {expected_target}",
                        request.target_stream_count, self.live_streams
                    )));
                }
                if expected_target > self.ceiling {
                    Ok(DestinationResizeDecision::Refuse)
                } else {
                    Ok(DestinationResizeDecision::Apply(op))
                }
            }
            DataPlaneResizeOp::Remove => {
                if !request.sub_token.is_empty() {
                    return Err(violation(
                        "DataPlaneResize REMOVE sub_token must be empty".to_string(),
                    ));
                }
                let expected_target = self.live_streams.saturating_sub(1);
                if request.target_stream_count as usize != expected_target {
                    return Err(violation(format!(
                        "DataPlaneResize REMOVE target {} from live {} must be {expected_target}",
                        request.target_stream_count, self.live_streams
                    )));
                }
                if expected_target < 1 {
                    Ok(DestinationResizeDecision::Refuse)
                } else {
                    Ok(DestinationResizeDecision::Apply(op))
                }
            }
            DataPlaneResizeOp::Unspecified => Err(violation(
                "unsupported data-plane resize op DATA_PLANE_RESIZE_OP_UNSPECIFIED".to_string(),
            )),
        }
    }

    fn settle(&mut self, request: DataPlaneResize, accepted: bool) -> DataPlaneResizeAck {
        if accepted {
            self.live_streams = request.target_stream_count as usize;
            self.peak_streams = self.peak_streams.max(self.live_streams);
        } else {
            self.refused = true;
        }
        self.settled_epoch = request.epoch;
        let ack = DataPlaneResizeAck {
            epoch: request.epoch,
            effective_stream_count: self.live_streams as u32,
            accepted,
        };
        self.last_request = Some(request);
        self.last_ack = Some(ack);
        ack
    }
}

/// Run the DESTINATION role of one transfer session over `transport`,
/// writing under the root named by `target`. Diffs the streamed
/// manifest against its own filesystem (the destination is the one
/// diff owner — plan §Design 3), returns the summary it computed and
/// sent.
///
/// `target` is [`DestinationTarget::Fixed`] when the root is known up
/// front (an Initiator's own local root, or a test), or
/// [`DestinationTarget::Resolve`] when the root must be resolved from
/// the received `SessionOpen` mid-handshake (the daemon Responder,
/// where the wire module name selects the root).
pub async fn run_destination(
    cfg: DestinationSessionConfig,
    transport: FrameTransport,
    target: DestinationTarget,
) -> Result<DestinationOutcome> {
    use crate::remote::transfer::TransferLifecycleOutcome;

    let mut transport = transport;
    let lifecycle_trace = cfg.instruments.lifecycle_trace.clone();
    let mut receiver_capacity = cfg
        .receiver_capacity
        .unwrap_or_else(crate::dial::local_receiver_capacity);
    let endpoint = match cfg.endpoint {
        SessionEndpoint::Initiator { mut open } => {
            let declared = TransferRole::try_from(open.initiator_role);
            if declared != Ok(TransferRole::Destination) {
                eyre::bail!(
                    "run_destination initiator must declare TRANSFER_ROLE_DESTINATION in SessionOpen"
                );
            }
            // mirror-list-deletes-unlisted: refused as itself, before any frame.
            if open_mirrors_a_list(&open) {
                return Err(eyre::Report::new(MirrorListRefusal));
            }
            // LIST_JOBS slice 2: nor a list of names.
            if open_lists_names(&open) {
                return Err(eyre::Report::new(ListLinesRefusal));
            }
            if let Err(fault) = destination_open_validator(&open) {
                eyre::bail!("run_destination initiator config unsupported: {fault}");
            }
            // Dial contract: the byte receiver advertises capacity in
            // its open when it is the initiator (contract §Invariants 5).
            if let Some(advertised) = &open.receiver_capacity {
                receiver_capacity = *advertised;
            } else {
                open.receiver_capacity = Some(receiver_capacity);
            }
            SessionEndpoint::Initiator { open }
        }
        SessionEndpoint::Responder => SessionEndpoint::Responder,
    };

    let resolve_open: Option<&OpenResolver> = match &target {
        DestinationTarget::Resolve(resolver) => Some(resolver.as_ref()),
        DestinationTarget::Fixed(_) | DestinationTarget::Held(..) => None,
    };

    let mut negotiated = establish_traced(
        &mut transport,
        &cfg.hello,
        &endpoint,
        TransferRole::Destination,
        &destination_open_validator,
        resolve_open,
        Some(&receiver_capacity),
        &lifecycle_trace,
    )
    .await?;

    // The resolver's root (Responder + Resolve) wins; otherwise the
    // caller-supplied Fixed root.
    let dst_root = match negotiated.resolved_root.clone() {
        Some(root) => root,
        None => match &target {
            DestinationTarget::Fixed(root) => root.clone(),
            // TREE_FIDELITY D12: and its hold, written beneath as a
            // resolver's is.
            DestinationTarget::Held(root, held) => {
                negotiated.resolved_destination = Some(Arc::clone(held));
                root.clone()
            }
            // Unreachable: a Resolve target always yields a root on the
            // Responder branch, and establish only skips resolution on
            // the Initiator branch (which pairs with a Fixed root).
            DestinationTarget::Resolve(_) => {
                return Err(eyre::Report::new(SessionFault::internal(
                    "resolver target produced no destination root",
                )));
            }
        },
    };

    // win-1: the session body is boxed so a caller polling
    // `run_destination` (a pull, or one role of a local session) holds a
    // pointer to it — the destination routes are the ones that overflowed
    // Windows' 1 MiB main thread in debug builds. ci-win-stack-budget: and
    // built apart, so that this frame does not hold it either.
    let data_plane_host = cfg.data_plane_host.as_deref();
    let (instruments, local_apply) = (cfg.instruments, cfg.local_apply);
    let result = boxed_apart(|| {
        drive_destination(
            &mut transport,
            negotiated,
            &dst_root,
            data_plane_host,
            instruments,
            local_apply,
        )
    })
    .await;
    // ph-1c: graceful close for a DESTINATION initiator (the pull
    // client, incl. the delegated dst daemon). Its terminal summary is
    // queued into the request-stream channel, not yet on the wire;
    // returning here would drop the whole call and CANCEL the RPC,
    // discarding the queued summary — the served source then scores
    // "peer closed before TransferSummary" for a transfer that
    // completed. Draining the response stream until the responder
    // closes it keeps the call alive while the summary flushes and
    // ends the RPC cleanly instead of by cancel. Bounded so a wedged
    // peer cannot hold the client; no wire change — no frame is
    // expected and none is sent (contract §Closing unchanged). The
    // responder closes right after its dispatcher settles, so this
    // typically costs one round trip.
    if result.is_ok() && matches!(endpoint, SessionEndpoint::Initiator { .. }) {
        let _ = tokio::time::timeout(SUMMARY_DELIVERY_CLOSE_GRACE, async {
            while let Ok(Some(_)) = transport.recv().await {}
        })
        .await;
    }
    lifecycle_trace.record(
        "session_body_return",
        Some(if result.is_ok() {
            TransferLifecycleOutcome::Success
        } else {
            TransferLifecycleOutcome::Error
        }),
    );
    result
}

/// How long a DESTINATION initiator holds its call open after sending
/// the terminal summary, waiting for the responder's clean close (see
/// `run_destination`). LAN-typical cost is a single round trip; the cap
/// only bites when the peer wedges mid-teardown.
const SUMMARY_DELIVERY_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The DESTINATION session body: run the diff/receive loop and map a
/// fault to a peer-notified report. Shared by [`run_destination`] and
/// [`run_responder`] (the daemon DESTINATION responder), so the receive
/// choreography is single-sourced.
async fn drive_destination(
    transport: &mut FrameTransport,
    negotiated: Negotiated,
    dst_root: &Path,
    data_plane_host: Option<&str>,
    instruments: DestinationInstruments,
    local_apply: Option<local::LocalApply>,
) -> Result<DestinationOutcome> {
    // ci-win-stack-budget: the session built apart and boxed, out of this
    // frame and out of this future (tests/stack_budget.rs).
    let session = boxed_apart(|| {
        destination_session(
            transport,
            negotiated,
            dst_root,
            data_plane_host,
            instruments,
            local_apply,
        )
    });
    match session.await {
        Ok(outcome) => Ok(outcome),
        Err(report) => {
            let mut fault = fault_from_report(report);
            if !fault.peer_notified {
                let _ = transport.send(error_frame(&fault)).await;
                fault.peer_notified = true;
            }
            Err(eyre::Report::new(fault))
        }
    }
}

/// Serve one transfer session as the RESPONDER, dispatching on the
/// initiator's declared role — the daemon's single serving entry
/// (contract §Invariants 3: one handshake, roles not directions). A
/// client that declares SOURCE makes this end the DESTINATION
/// (push-equivalent, otp-4); a client that declares DESTINATION makes
/// this end the SOURCE (pull-equivalent, otp-5). The two targets carry
/// the endpoint resolution for each role; only the one the initiator
/// selects is used. Returns a [`ResponderOutcome`] tagged with the role
/// that ran.
pub async fn run_responder(
    hello: HelloConfig,
    transport: FrameTransport,
    source_target: SourceResponderTarget,
    dest_target: DestinationTarget,
    instruments: ResponderInstruments,
    // Operator policy from the serving daemon's runtime config
    // (`--force-grpc-data`, `--no-server-checksums`).
    policy: ResponderPolicy,
) -> Result<ResponderOutcome> {
    let mut transport = transport;
    exchange_hello(&mut transport, &hello).await?;
    let open = match expect_frame(&mut transport).await? {
        Frame::Open(o) => *o,
        other => {
            return Err(notify_and_wrap(
                &mut transport,
                SessionFault::protocol_violation(format!(
                    "expected SessionOpen, got {}",
                    frame_name(&Some(other))
                )),
            )
            .await)
        }
    };
    let declared = TransferRole::try_from(open.initiator_role).unwrap_or(TransferRole::Unspecified);
    match declared {
        // Initiator SOURCE ⇒ this end is DESTINATION (push-equivalent).
        TransferRole::Source => {
            let receiver_capacity = crate::dial::local_receiver_capacity();
            let resolve = match &dest_target {
                DestinationTarget::Resolve(resolver) => Some(resolver.as_ref()),
                DestinationTarget::Fixed(_) | DestinationTarget::Held(..) => None,
            };
            let mut negotiated = responder_finish(
                &mut transport,
                open,
                TransferRole::Destination,
                &destination_open_validator,
                resolve,
                &policy,
                Some(&receiver_capacity),
            )
            .await?;
            let dst_root = match negotiated.resolved_root.clone() {
                Some(root) => root,
                None => match &dest_target {
                    DestinationTarget::Fixed(root) => root.clone(),
                    DestinationTarget::Held(root, held) => {
                        negotiated.resolved_destination = Some(Arc::clone(held));
                        root.clone()
                    }
                    DestinationTarget::Resolve(_) => {
                        return Err(eyre::Report::new(SessionFault::internal(
                            "resolver target produced no destination root",
                        )));
                    }
                },
            };
            // A DESTINATION responder (push) binds+accepts its receive
            // sockets — it never dials, so it needs no data-plane host.
            let outcome = drive_destination(
                &mut transport,
                negotiated,
                &dst_root,
                None,
                instruments.destination,
                // The serving daemon never applies locally — the local
                // carrier exists only inside run_local_session's process.
                None,
            )
            .await?;
            Ok(ResponderOutcome::Destination(outcome))
        }
        // Initiator DESTINATION ⇒ this end is SOURCE (pull-equivalent).
        TransferRole::Destination => {
            let resolve = match &source_target {
                SourceResponderTarget::Resolve(resolver) => Some(resolver.as_ref()),
                SourceResponderTarget::Fixed(_) => None,
            };
            let negotiated = responder_finish(
                &mut transport,
                open,
                TransferRole::Source,
                &source_open_validator,
                resolve,
                &policy,
                None,
            )
            .await?;
            let source: Arc<dyn TransferSource> = match source_target {
                SourceResponderTarget::Fixed(source) => source,
                SourceResponderTarget::Resolve(_) => {
                    // A Resolve target always yields a root on the
                    // Responder branch (establish only skips resolution
                    // on the Initiator branch, which uses Fixed).
                    let root = negotiated.resolved_root.clone().ok_or_else(|| {
                        eyre::Report::new(SessionFault::internal(
                            "resolver target produced no source root",
                        ))
                    })?;
                    // TREE_FIDELITY D12: read beneath the root as the
                    // resolver reached and held it.
                    match negotiated.resolved_source.clone() {
                        Some(held) => Arc::new(FsTransferSource::rooted(root, held)),
                        None => Arc::new(FsTransferSource::new(root)),
                    }
                }
            };
            // The SOURCE owns its planner knobs; a daemon-served source
            // has no client-supplied ones (§Transport selection). A SOURCE
            // responder binds+accepts its send sockets (otp-5b) — it never
            // dials, so it needs no data-plane host. An incomplete scan
            // already travels as `ManifestComplete{scan_complete}`.
            let summary = drive_source(
                PlanOptions::default(),
                None,
                instruments.source,
                negotiated,
                transport,
                source,
            )
            .await?;
            Ok(ResponderOutcome::Source(summary))
        }
        TransferRole::Unspecified => Err(notify_and_wrap(
            &mut transport,
            SessionFault::protocol_violation(
                "initiator declared no role (TRANSFER_ROLE_UNSPECIFIED)",
            ),
        )
        .await),
    }
}

fn violation(message: String) -> eyre::Report {
    eyre::Report::new(SessionFault::protocol_violation(message))
}

/// A protocol violation that names the file it concerns (otp-7b-2):
/// the path rides `SessionFault.relative_path` so the end-of-operation
/// summary can name it structurally.
fn violation_for(path: &str, message: String) -> eyre::Report {
    eyre::Report::new(SessionFault::protocol_violation(message).with_path(path))
}

/// Attach `path` to a non-fault error (otp-7b-2). A report already
/// carrying a `SessionFault` is left untouched — the fault owns its
/// own identity, and wrapping it would bury the downcast
/// `fault_from_report` depends on.
fn tag_path(report: eyre::Report, path: &str) -> eyre::Report {
    if report.downcast_ref::<SessionFault>().is_some() {
        report
    } else {
        report.wrap_err(FaultedPath(path.to_string()))
    }
}

/// otp-6b: the DESTINATION's mirror delete pass — the session's single
/// delete rule. Plans (enumerate dest + diff against the complete source
/// file set) and executes the extraneous deletions, all blocking FS work,
/// so it runs on the blocking pool. Returns `(files, dirs)` deleted —
/// split so the local carrier's summary (otp-11) can report both; wire
/// summaries carry the sum. `execute: false` (local `--dry-run` only)
/// plans and counts without touching the filesystem.
///
/// Every target is containment-checked against the canonical destination
/// root before any filesystem op (the same chokepoint the sink write paths
/// use). Missing entries are tolerated — the pass is idempotent. Deletion
/// order is files then dirs deepest-first (the plan sorts them). `remove_dir`
/// (not `remove_dir_all`) is used so out-of-scope content is never removed:
/// under `FilteredSubset` an extraneous dir that still holds filter-excluded
/// files fails with ENOTEMPTY and is left alone; under `All` the tree was
/// enumerated unfiltered, so a dir reaching here is empty and a non-empty one
/// is a genuine error.
///
/// cr-g3fix4-2: `filter`'s excludes came from the source side — spelled as
/// the source stores its names, or as typed — so the destination walk is
/// scoped by `destination_scope`, which also names the destination's own
/// spelling of each excluded entry (`dst/Cache` for an excluded
/// `src/cache`): a literal through the destination's own names, a glob as
/// written (cr-g3fix6-1), and each entry the source's walk pruned through
/// the destination's own names (cr-g3fix6-2). This is the one place every
/// destination's deletions are planned — the local carrier, a pull's
/// client, a destination daemon — and it runs on the blocking pool, after
/// every payload landed, so the destination is read once, as it stands.
///
/// cr-g3fix6-2: `pruned` is every entry the source's walk pruned because an
/// exclude named it, as the source spells it (`ManifestPruned`); the scope
/// also leaves out the entry the destination's filesystem pairs with each
/// one, whatever the exclude's text reads as here.
/// [`mirror_delete_pass_keeping`] with no claims — the pass's own guards.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn mirror_delete_pass(
    dst_root: &Path,
    source_files: &HashSet<String>,
    raw_entries: &[crate::mirror_planner::RawNamedEntry],
    shielded: &HashSet<String>,
    shielded_raw: &[crate::mirror_planner::RawNamedEntry],
    filter: &crate::fs_enum::FileFilter,
    pruned: &[String],
    tolerate_nonempty_dirs: bool,
    canonical_dst_root: Option<&Path>,
    abort: &AtomicBool,
    execute: bool,
    removed: &mut dyn FnMut(&Path, bool),
) -> Result<(u64, u64)> {
    mirror_delete_pass_keeping(
        dst_root,
        source_files,
        raw_entries,
        shielded,
        shielded_raw,
        filter,
        pruned,
        &crate::not_carried::Protection::default(),
        tolerate_nonempty_dirs,
        canonical_dst_root,
        None,
        abort,
        execute,
        removed,
        &crate::claims::DestinationClaims::new(),
    )
}

#[cfg(test)]
type BeforeAPlanIsWalked = Arc<dyn Fn(&Path) + Send + Sync>;

/// Test seam: hooks run in a `mirror` pass after its root was found to be
/// the one held and before its plan is walked, each keyed by a path the
/// root's starts with — for a guard to give the root's path away then, on
/// whatever thread the pass runs. Production never sets it.
#[cfg(test)]
static BEFORE_A_PLAN_IS_WALKED: std::sync::Mutex<Vec<(PathBuf, BeforeAPlanIsWalked)>> =
    std::sync::Mutex::new(Vec::new());

fn before_a_plan_is_walked(_dst_root: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BeforeAPlanIsWalked> = BEFORE_A_PLAN_IS_WALKED
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(under, _)| _dst_root.starts_with(under))
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_dst_root);
        }
    }
}

/// Run `hook` once, before the plan of a pass beneath `under` is walked.
#[cfg(all(test, unix))]
fn once_before_a_plan_is_walked(under: &Path, hook: impl FnOnce() + Send + 'static) -> impl Drop {
    struct Cleared(PathBuf);
    impl Drop for Cleared {
        fn drop(&mut self) {
            if let Ok(mut hooks) = BEFORE_A_PLAN_IS_WALKED.lock() {
                hooks.retain(|(under, _)| under != &self.0);
            }
        }
    }
    let hook = std::sync::Mutex::new(Some(hook));
    BEFORE_A_PLAN_IS_WALKED.lock().expect("plan seams").push((
        under.to_path_buf(),
        Arc::new(move |_: &Path| {
            if let Some(hook) = hook.lock().expect("plan seam").take() {
                hook();
            }
        }),
    ));
    Cleared(under.to_path_buf())
}

/// TRANSFER_RULINGS T2: [`mirror_delete_pass`], deleting nothing the run
/// claimed — a file this run wrote through a link at another name (`report
/// -> backing`: `backing` stays), or vouched for under another name. Each
/// file kept so is said, with the name it was vouched for under. A
/// directory is removed only when empty, so one that holds such a file, and
/// so every directory on the way to it, stays.
///
/// TREE_FIDELITY D10 (slice 2): `held`, the destination's root as the run
/// holds it — its writers' ([`TransferSink::held_root`]) — is where the
/// pass starts: its path must lead there before the plan is made and when
/// the removals begin, and every removal is reached from that directory
/// ([`crate::deletion::execute_deletion_plan_held`]). `None`: from the
/// canonical root, by its path, as before.
#[allow(clippy::too_many_arguments)]
fn mirror_delete_pass_keeping(
    dst_root: &Path,
    source_files: &HashSet<String>,
    raw_entries: &[crate::mirror_planner::RawNamedEntry],
    shielded: &HashSet<String>,
    shielded_raw: &[crate::mirror_planner::RawNamedEntry],
    filter: &crate::fs_enum::FileFilter,
    pruned: &[String],
    protecting: &crate::not_carried::Protection,
    tolerate_nonempty_dirs: bool,
    canonical_dst_root: Option<&Path>,
    held: Option<&crate::copy::Within>,
    abort: &AtomicBool,
    execute: bool,
    removed: &mut dyn FnMut(&Path, bool),
    claims: &crate::claims::DestinationClaims,
) -> Result<(u64, u64)> {
    // TREE_FIDELITY D10: a root whose path now names something else is not
    // walked for a plan — what it names is not the destination held.
    crate::deletion::the_root_is_the_one_held(dst_root, held, "mirror delete")
        .map_err(eyre::Report::new)?;
    before_a_plan_is_walked(dst_root);
    // TREE_FIDELITY D10 (slice 2): and the plan is made of the root held —
    // walked beneath the very directory the removals start from, never from
    // its path again — so that whatever the path names at any moment of the
    // pass, the plan and the removals are of one directory. Where nothing is
    // held, from the path, as before.
    let plan_root = match crate::deletion::the_root_held_to_plan(dst_root, held) {
        None => None,
        Some(Ok(root)) => Some(Arc::new(root)),
        Some(Err(gone)) if gone.kind() == std::io::ErrorKind::NotFound => {
            eyre::bail!("enumeration root does not exist: {}", dst_root.display())
        }
        Some(Err(error)) => {
            return Err(eyre::Report::new(
                crate::deletion::DeletionError::Filesystem {
                    operation: "mirror delete",
                    action: "hold the root",
                    target: dst_root.to_path_buf(),
                    source: error,
                },
            ))
        }
    };
    // TREE_FIDELITY D10 (slice 2): the destination's own spellings of what
    // the filter leaves out are read beneath the root held too.
    let disk = crate::transfers::filter::DestinationDisk::of(dst_root, plan_root.as_ref());
    let filter = crate::transfers::filter::destination_scope_on(filter, dst_root, pruned, &disk);
    // TREE_FIDELITY D9, D10 (slice 4): what the source did not carry keeps
    // what stands at its name — each name as a failed entry's does, with
    // everything in it and every directory on the way to it — and each
    // directory the source has and did not carry is kept as the source's
    // own directories are; each in the spelling the destination stores it
    // under — its own name, or another where a disk that folds case pairs
    // them — read beneath the root held as every spelling is; a name that is
    // not text by its bytes.
    let protected;
    let (source_files, raw_entries, shielded, shielded_raw) = if protecting.is_empty() {
        (source_files, raw_entries, shielded, shielded_raw)
    } else {
        let names_spelled =
            crate::transfers::filter::destination_spellings_on(&disk, dst_root, &protecting.names);
        let kept_spelled = crate::transfers::filter::destination_spellings_on(
            &disk,
            dst_root,
            &protecting.kept_directories,
        );
        // A name the destination holds is among its own spellings — exactly,
        // where it holds it so; one it does not hold has nothing to keep.
        let mut kept = source_files.clone();
        kept.extend(kept_spelled);
        let mut kept_raw = raw_entries.to_vec();
        kept_raw.extend(protecting.kept_directories_raw.iter().cloned());
        let mut shield = shielded.clone();
        shield.extend(names_spelled);
        let mut shield_raw = shielded_raw.to_vec();
        shield_raw.extend(protecting.names_raw.iter().cloned());
        protected = (kept, kept_raw, shield, shield_raw);
        (
            &protected.0,
            protected.1.as_slice(),
            &protected.2,
            protected.3.as_slice(),
        )
    };
    // cr-r50-1: a failed entry is shielded by its exact name (`shielded`, or
    // its bytes in `shielded_raw`) with the directories above it; and
    // TRANSFER_RULINGS T2: of what remains, a file the run claimed stays.
    let mut plan = crate::mirror_planner::MirrorPlanner::new(false)
        .plan_session_deletions_shielding(
            dst_root,
            source_files,
            raw_entries,
            shielded,
            shielded_raw,
            crate::raw_name::destination_can_store_raw_names(),
            &filter,
            plan_root.as_deref(),
        )?;
    // TREE_FIDELITY D8 (slice 5): nothing on the way to what the run wrote
    // or accepted through a destination link is deleted.
    keep_the_way(
        &mut plan,
        dst_root,
        canonical_dst_root,
        plan_root.as_deref(),
        claims,
        execute,
    );
    // TRANSFER_RULINGS T2: one look at each file to be deleted — itself,
    // never through a link — for which file it is; one the run claimed stays.
    // TREE_FIDELITY D10 (slice 2): looked at beneath the root held, by name,
    // where there is one: the file the removal would take, never what the
    // path leads to now. D8 (slice 5): a link the run claimed stays too.
    if !claims.is_empty() {
        #[cfg(unix)]
        let mut looks = plan_root.as_deref().map(crate::rooted::LooksBeneath::of);
        plan.files.retain(|candidate| {
            #[cfg(unix)]
            let identity = match looks.as_mut() {
                Some(looks) => candidate.strip_prefix(dst_root).ok().and_then(|relative| {
                    looks
                        .look(relative)
                        .ok()
                        .filter(|found| found.is_file() || found.is_symlink())
                        .map(|found| (found.dev(), found.ino()))
                }),
                None => std::fs::symlink_metadata(candidate)
                    .ok()
                    .filter(|found| found.is_file() || found.file_type().is_symlink())
                    .and_then(|found| crate::claims::identity_of(&found)),
            };
            #[cfg(not(unix))]
            let identity = std::fs::symlink_metadata(candidate)
                .ok()
                .filter(|found| found.is_file() || found.file_type().is_symlink())
                .and_then(|found| crate::claims::identity_of(&found));
            let held = identity.and_then(|identity| claims.holder(identity));
            match held {
                // TRANSFER_RULINGS T2 (a dry run): a dry run says what a run
                // would do — it claims by looking, as a run would.
                Some(holder) if execute => {
                    log::warn!(
                        "kept {}: this run vouched for it as {}; a mirror deletes nothing it claimed",
                        candidate.display(),
                        holder.shown()
                    );
                    false
                }
                Some(holder) => {
                    log::warn!(
                        "{} would be kept: a run would vouch for it as {}; a mirror deletes \
                         nothing it claimed",
                        candidate.display(),
                        holder.shown()
                    );
                    false
                }
                None => true,
            }
        });
    }
    // review otp-9b F2: a dropped session future (client disconnect,
    // CancelJob) cannot abort a running blocking task — the shared executor
    // checks this drop-guard before every filesystem operation.
    // TREE_FIDELITY D10 (slice 2): each entry removed relative to the
    // directory that holds it, reached from the root held — the run's own
    // hold, where it has one — never through a link.
    let stats = crate::deletion::execute_deletion_plan_held(
        &plan.files,
        &plan.dirs,
        dst_root,
        held,
        crate::deletion::DeletionOptions {
            operation: "mirror delete",
            canonical_root: canonical_dst_root,
            abort: Some(abort),
            execute,
            directory_mode: crate::deletion::DirectoryMode::EmptyOnly {
                tolerate_nonempty: tolerate_nonempty_dirs,
            },
        },
        removed,
    )
    .map_err(eyre::Report::new)?;
    Ok((stats.files, stats.dirs))
}

/// TREE_FIDELITY D8 (slice 5): nothing a run vouched for is deleted by it,
/// nor any link or folder on the way to it. Each destination link the plan
/// keeps — at a name the source has as a file or a directory, which the run
/// wrote or accepted through it (`report -> middle -> backing`; an empty
/// `album/` accepted through `album -> storage`) — is followed beneath the
/// root held, a name at a time ([`crate::mirror_planner::the_way`]), and
/// every link, directory and entry on its way is kept, and said. A link the
/// run made, replaced or accepted as the source's own is claimed under its
/// name: it is data, and where it leads is not vouched for. Looked at beneath
/// the root held where there is one, by path within the root otherwise; a
/// way out of the root ends where it leaves.
fn keep_the_way(
    plan: &mut crate::mirror_planner::MirrorDeletionPlan,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    held: Option<&crate::rooted::SourceRoot>,
    claims: &crate::claims::DestinationClaims,
    execute: bool,
) {
    use crate::mirror_planner::Met;
    let starts = std::mem::take(&mut plan.kept_links);
    if starts.is_empty() {
        return;
    }
    #[cfg(unix)]
    let looks = std::cell::RefCell::new(held.map(crate::rooted::LooksBeneath::of));
    #[cfg(not(unix))]
    let _ = held;
    let met_of = |link: bool, directory: bool| {
        if link {
            Met::Link
        } else if directory {
            Met::Directory
        } else {
            Met::Other
        }
    };
    let look = |relative: &Path| -> Option<(Met, Option<crate::claims::FileIdentity>)> {
        #[cfg(unix)]
        if let Some(looks) = looks.borrow_mut().as_mut() {
            return looks.look(relative).ok().map(|found| {
                (
                    met_of(found.is_symlink(), found.is_dir()),
                    Some((found.dev(), found.ino())),
                )
            });
        }
        std::fs::symlink_metadata(dst_root.join(relative))
            .ok()
            .map(|found| {
                (
                    met_of(found.file_type().is_symlink(), found.is_dir()),
                    crate::claims::identity_of(&found),
                )
            })
    };
    let read = |relative: &Path| -> Option<Vec<u8>> {
        #[cfg(unix)]
        if let Some(looks) = looks.borrow_mut().as_mut() {
            return looks.read_link(relative).ok();
        }
        link_bytes(&dst_root.join(relative)).ok()
    };
    let mut roots = vec![dst_root];
    roots.extend(canonical_dst_root);
    let mut kept: HashMap<PathBuf, PathBuf> = HashMap::new();
    for start in starts {
        let Ok(relative) = start.strip_prefix(dst_root) else {
            continue;
        };
        let own = look(relative)
            .and_then(|(_, identity)| identity)
            .and_then(|identity| claims.holder(identity))
            .is_some();
        if own {
            continue;
        }
        let way = crate::mirror_planner::the_way(
            relative,
            &roots,
            &mut |at| look(at).map(|(met, _)| met),
            &mut |at| read(at),
        );
        for on_the_way in way {
            kept.entry(on_the_way)
                .or_insert_with(|| relative.to_path_buf());
        }
    }
    if kept.is_empty() {
        return;
    }
    let said = |candidate: &Path, from: &Path| {
        let from = crate::shown::path(from);
        if execute {
            log::warn!(
                "kept {}: it is on the way from the link {from}, through which the source's entry \
                 of that name was written or accepted; a mirror deletes nothing on the way to what \
                 it vouched for",
                candidate.display()
            );
        } else {
            log::warn!(
                "{} would be kept: it is on the way from the link {from}, through which the \
                 source's entry of that name would be written or accepted; a mirror deletes \
                 nothing on the way to what it vouched for",
                candidate.display()
            );
        }
    };
    plan.files.retain(|candidate| {
        match candidate
            .strip_prefix(dst_root)
            .ok()
            .and_then(|relative| kept.get(relative))
        {
            Some(from) => {
                said(candidate, from);
                false
            }
            None => true,
        }
    });
    plan.dirs.retain(|candidate| {
        let Ok(relative) = candidate.strip_prefix(dst_root) else {
            return true;
        };
        match kept.iter().find(|(on, _)| on.starts_with(relative)) {
            Some((_, from)) => {
                said(candidate, from);
                false
            }
            None => true,
        }
    });
}

async fn destination_session(
    transport: &mut FrameTransport,
    negotiated: Negotiated,
    dst_root: &Path,
    data_plane_host: Option<&str>,
    instruments: DestinationInstruments,
    local_apply: Option<local::LocalApply>,
) -> Result<DestinationOutcome> {
    let phase_trace = bind_session_phase_trace(
        instruments.session_phase_trace.clone(),
        &negotiated,
        SessionPhaseRole::Destination,
    );
    let small_file_probe = bind_small_file_probe(
        instruments.small_file_probe.clone(),
        &negotiated,
        SessionPhaseRole::Destination,
    );
    // ci-win-stack-budget: built apart and boxed, out of this frame and out
    // of this future (tests/stack_budget.rs).
    let (traced, probed) = (phase_trace.clone(), small_file_probe.clone());
    let result = boxed_apart(|| {
        destination_session_inner(
            transport,
            negotiated,
            dst_root,
            data_plane_host,
            instruments,
            local_apply,
            traced,
            probed,
        )
    })
    .await;
    flush_session_phase_trace(phase_trace.as_ref()).await;
    finish_small_file_probe(small_file_probe.as_ref()).await;
    result
}

#[allow(clippy::too_many_arguments)]
/// TRANSFER_RULINGS T2: the claims are the run's, not the session's. A run's
/// own retry pass opens a new session under the same run (`SessionOpen.run_id`)
/// and meets the claims its earlier passes made on this destination, so a
/// name that failed for another reason is not then written over the file
/// that won. Kept in this process by run and destination while any session
/// of the run holds them, and for a while after (a pass waits before it
/// starts); a session of no run keeps its own.
fn claims_of_run(run_id: &str, dst_root: &Path) -> Arc<crate::claims::DestinationClaims> {
    /// How long a run's claims outlast its last session.
    const KEPT_IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
    /// How many idle runs' claims are kept at most.
    const KEPT_RUNS: usize = 16;
    type Kept = Vec<(String, PathBuf, Arc<crate::claims::DestinationClaims>)>;
    static RUNS: std::sync::Mutex<Kept> = std::sync::Mutex::new(Vec::new());
    if run_id.is_empty() {
        return Arc::default();
    }
    let mut runs = RUNS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Idle runs go after a while, the longest idle first past the cap; a
    // run a session still holds stays.
    runs.retain(|(_, _, claims)| Arc::strong_count(claims) > 1 || claims.idle_for() < KEPT_IDLE);
    while runs.len() >= KEPT_RUNS {
        let Some(oldest) = runs
            .iter()
            .enumerate()
            .filter(|(_, (_, _, claims))| Arc::strong_count(claims) == 1)
            .max_by_key(|(_, (_, _, claims))| claims.idle_for())
            .map(|(at, _)| at)
        else {
            break;
        };
        runs.remove(oldest);
    }
    let claims = match runs
        .iter()
        .find(|(run, root, _)| run == run_id && root == dst_root)
    {
        Some((_, _, kept)) => Arc::clone(kept),
        None => {
            let claims = Arc::new(crate::claims::DestinationClaims::new());
            runs.push((
                run_id.to_string(),
                dst_root.to_path_buf(),
                Arc::clone(&claims),
            ));
            claims
        }
    };
    claims.touch();
    claims
}

/// TRANSFER_RULINGS T2 (a later retry): at the session's end, what stands at
/// the place of each failed entry — `paths`, with `raw` at their places (or
/// none), as the summary lists them — in the wire's form, at the same
/// places, bounded by
/// [`crate::remote::transfer::sink::MAX_WIRE_PLACES_ENCODED_BYTES`] (a list
/// cut short leaves the rest not known). Every entry that failed is looked
/// up: one that failed at the source too, before this end saw its bytes —
/// one its scan could not even look at among them. A clash recorded this
/// session is that name's. A directory there is not known
/// ([`crate::claims::place_at_end`]). One look at the name, and one through
/// it, for each failed entry — none in a run that failed none.
async fn places_at_end(
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    paths: &[String],
    raw: &[Vec<u8>],
    clashes: &[crate::claims::SameFile],
    claims: &Arc<crate::claims::DestinationClaims>,
    retry_places: Option<&Arc<crate::claims::RetryPlaces>>,
) -> Vec<crate::generated::FailedPlace> {
    if paths.is_empty() {
        return Vec::new();
    }
    let names: Vec<crate::claims::EntryName> = paths
        .iter()
        .enumerate()
        .map(|(at, text)| crate::claims::EntryName {
            text: text.clone(),
            raw: raw.get(at).filter(|bytes| !bytes.is_empty()).cloned(),
        })
        .collect();
    let clashed: HashMap<crate::claims::EntryName, crate::claims::EntryName> = clashes
        .iter()
        .map(|clash| (clash.name.clone(), clash.other.clone()))
        .collect();
    let dst_root = dst_root.to_path_buf();
    let canonical = canonical_dst_root.map(Path::to_path_buf);
    let claims = Arc::clone(claims);
    let retry_places = retry_places.cloned();
    let looked = tokio::task::spawn_blocking(move || {
        names
            .iter()
            .map(|name| {
                if let Some(other) = clashed.get(name) {
                    return Some(crate::claims::Place::OtherName(other.clone()));
                }
                let joined = match canonical.as_deref() {
                    Some(canonical) => crate::path_safety::safe_join_contained_named(
                        canonical,
                        &dst_root,
                        &name.text,
                        name.raw.as_deref(),
                    ),
                    None => crate::path_safety::safe_join_named(
                        &dst_root,
                        &name.text,
                        name.raw.as_deref(),
                    ),
                };
                crate::claims::place_at_end(
                    joined.ok().as_deref(),
                    name,
                    &claims,
                    retry_places.as_deref().and_then(|places| places.get(name)),
                )
            })
            .collect::<Vec<Option<crate::claims::Place>>>()
    })
    .await
    .unwrap_or_default();
    crate::remote::transfer::sink::places_to_wire(&looked)
}

#[cfg(test)]
mod run_claims_tests {
    use super::*;

    /// TRANSFER_RULINGS T2: a run's passes meet one set of claims on one
    /// destination; another run, another destination, or a session of no
    /// run, meets its own.
    #[test]
    fn the_claims_are_the_runs() {
        let root = Path::new("/the/destination");
        let first = claims_of_run("run-of-the-test-a", root);
        let again = claims_of_run("run-of-the-test-a", root);
        assert!(Arc::ptr_eq(&first, &again), "one run, one set");
        assert!(!Arc::ptr_eq(
            &first,
            &claims_of_run("run-of-the-test-b", root)
        ));
        assert!(!Arc::ptr_eq(
            &first,
            &claims_of_run("run-of-the-test-a", Path::new("/another"))
        ));
        assert!(!Arc::ptr_eq(
            &claims_of_run("", root),
            &claims_of_run("", root)
        ));
    }
}

async fn destination_session_inner(
    transport: &mut FrameTransport,
    negotiated: Negotiated,
    dst_root: &Path,
    data_plane_host: Option<&str>,
    instruments: DestinationInstruments,
    local_apply: Option<local::LocalApply>,
    phase_trace: Option<BoundSessionPhaseTrace>,
    small_file_probe: Option<BoundSmallFileProbe>,
) -> Result<DestinationOutcome> {
    // otp-10b-2: the receive side's w6-1 progress lane. Need batches are
    // the denominator (reported where they're emitted, below); per-file
    // events ride each carrier's record handling.
    let progress = instruments.progress;
    // ph-1c: cloned out before the struct's remaining fields scatter,
    // fired at the summary's construction (§Closing).
    let on_terminal_summary = instruments.on_terminal_summary.clone();
    let compare_mode = ComparisonMode::try_from(negotiated.open.compare_mode)
        .unwrap_or(ComparisonMode::Unspecified);
    // Session deletions run via the otp-6b mirror pass (a whole-tree
    // diff at SourceDone), never a per-entry flag.
    let compare_opts = CompareOptions {
        mode: compare_mode.into(),
        ignore_existing: negotiated.open.ignore_existing,
    };
    // src_root is only consumed by local File payloads, which never
    // occur on a WIRE session destination (payload bytes arrive as
    // records and go through the stream/tar write paths); the LOCAL
    // carrier (otp-11) brings its own fully-configured sink, where
    // File payloads are the point. `Arc` so the data-plane receive
    // task (otp-4b) can share the one sink across sockets.
    // TRANSFER_RULINGS T2: the claims this run makes on its destination's
    // files — by the diff, for what it vouches for unwritten, and by every
    // writer, for what it opens — one set for both. The local carrier's sink
    // was built with its own.
    let claims: Arc<crate::claims::DestinationClaims> = match &local_apply {
        Some(la) => Arc::clone(&la.claims),
        None => claims_of_run(&negotiated.open.run_id, dst_root),
    };
    // TRANSFER_RULINGS T2 (a later retry): what the run this one retries
    // left of each retried entry's place.
    let retry_places: Option<Arc<crate::claims::RetryPlaces>> = match &local_apply {
        Some(la) => la.retry_places.clone(),
        None => negotiated
            .open
            .filter
            .as_ref()
            .filter(|filter| !filter.retry_places.is_empty())
            .map(|filter| Arc::new(crate::claims::RetryPlaces::from_wire(&filter.retry_places))),
    };
    let sink: Arc<dyn TransferSink> = match &local_apply {
        Some(la) => Arc::clone(&la.sink),
        None => {
            let mut sink = FsTransferSink::new(
                PathBuf::new(),
                dst_root.to_path_buf(),
                FsSinkConfig {
                    preserve_times: true,
                    dry_run: false,
                    checksum: None,
                    // resume-linked-dest-writers (D-2026-11-23-1): a resume
                    // session's whole-file writers — single records, the
                    // members of a batch of small files, a destination of no
                    // length — hold to the resume's rule for a destination
                    // with a second name: replaced, never written through.
                    // The block phase has its own sink-level handling.
                    resume: resume_negotiated(&negotiated.open),
                    compare_mode,
                    // cr-ecm15-1: a run that keeps what exists makes each
                    // destination by a creation that fails if its name
                    // is taken (cr-ecm14-2) — streams and shard members
                    // alike, which are this sink's. It was told `false`,
                    // so a file put at the destination after the need
                    // was worked out was truncated and written over.
                    ignore_existing: negotiated.open.ignore_existing,
                    claims: Some(Arc::clone(&claims)),
                },
            );
            // TREE_FIDELITY D12 (slice 2): a served destination is written
            // beneath the root its resolver reached and held.
            if let Some(held) = negotiated.resolved_destination.clone() {
                sink = sink.with_held_root(held);
            }
            // otp-9a: applied payload bytes report against the caller's live
            // counter (the delegated dst daemon's jobs row) through the sink's
            // existing ByteProgressSink contract.
            if let Some(bp) = instruments.byte_progress {
                sink = sink.with_byte_progress(bp);
            }
            sink = sink.with_small_file_probe(small_file_probe.clone());
            Arc::new(sink)
        }
    };
    // Same canonical-containment chokepoint the sink write paths use
    // (R46-F3), applied to diff stats so a hostile manifest path can't
    // make the destination stat outside its root.
    let canonical_dst_root = crate::path_safety::canonical_dest_root(dst_root).ok();

    // otp-6b: mirror config. The DESTINATION owns the delete pass (it holds
    // the tree). `mirror_filter` scopes the dest enumeration — the user
    // filter for FilteredSubset (out-of-scope dest entries are never
    // candidates), the whole-tree default for All. Globs were validated at
    // OPEN. `source_files` accumulates the COMPLETE source file set (only
    // when mirroring) so the pass can diff it against the dest at SourceDone.
    let mirror_enabled = negotiated.open.mirror_enabled;
    let mirror_kind = MirrorMode::try_from(negotiated.open.mirror_kind).unwrap_or(MirrorMode::Off);
    let mirror_filter: crate::fs_enum::FileFilter =
        if mirror_enabled && mirror_kind == MirrorMode::FilteredSubset {
            // otp-11: the local carrier threads the user's FileFilter
            // directly (process-local; no wire FilterSpec round-trip) —
            // same type, same delete pass, same scope semantics.
            if let Some(la) = &local_apply {
                la.mirror_scope_filter.clone_without_cache()
            } else {
                match negotiated.open.filter.as_ref() {
                    Some(spec) if *spec != FilterSpec::default() => {
                        crate::remote::transfer::operation_spec::filter_from_spec(spec.clone())
                            .map_err(|e| {
                                eyre::Report::new(SessionFault::internal(format!(
                                    "invalid filter: {e:#}"
                                )))
                            })?
                    }
                    _ => crate::fs_enum::FileFilter::default(),
                }
            }
        } else {
            crate::fs_enum::FileFilter::default()
        };
    let mut source_files: HashSet<String> = HashSet::new();
    // tf-5e-mirror-one-file: the source is one entry and no directory — its
    // manifest names its own root (the empty name) as a file. The
    // destination's root is then that one entry: nothing lies below it for a
    // mirror to remove, and its delete pass is not run.
    let mut source_is_one_entry = false;
    // Contract 8 (cr-g3fix6-2): every entry the source's walk pruned because
    // an exclude named it, as the source spells it, for the deletion scope.
    let mut pruned_paths: Vec<String> = Vec::new();
    // Contract v7 (D-F), manifest-key-display-text: every manifest name
    // seen, by its exact name, so a second header of the same name is
    // reported instead of overwriting — two names that only show as one
    // text are two entries; and the raw bytes of every kept non-UTF-8 name,
    // for the mirror pass.
    let mut seen_manifest: HashSet<EntryName> = HashSet::new();
    let mut source_raw_files: Vec<crate::mirror_planner::RawNamedEntry> = Vec::new();
    let raw_names_storable = sink.can_store_raw_names();

    // otp-7a: resume. Headers of resume-granted needs are retained so a
    // record's completion can finalize with the manifest's
    // size/mtime/permissions and be validated against the grant. Both
    // the header map and the resumed counter are SHARED with the
    // data-plane receive (otp-7b) exactly as `outstanding` is: on the
    // data plane the control loop never sees block records, so the
    // NeedListSink claims resume grants and counts completions as they
    // land on the sockets. The block size is chosen below, once the
    // carrier is known (the ceiling is per carrier).
    let resume_enabled = resume_negotiated(&negotiated.open);
    let files_resumed = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Contract v7 (SOURCE_SIDE_CONTAINMENT D-A): ONE ledger of granted
    // needs, shared between this control loop and the data-plane receive
    // workers, replaces the old outstanding/retained-header/resume-grant
    // trio. A need is Granted before its NeedBatch goes out (the source
    // can only send a payload after receiving its need, so
    // insert-before-send orders every socket-side lookup strictly after
    // the grant exists), moves to Active(lane) when a record announces
    // it, and settles Completed or Failed from the record's terminator —
    // or Failed from a skip. Nothing is ever removed, so a duplicate
    // manifest path is granted at most once and a late frame for a
    // settled need is named for what it is.
    let ledger: need_ledger::SharedNeedLedger = Arc::default();
    // The LOCAL carrier (otp-11) grants nothing on a wire: its apply
    // pipeline dedups manifest paths on this control-loop-local set
    // (`diff_chunk_and_apply_local`) and never enters the ledger.
    let mut granted: HashSet<EntryName> = HashSet::new();

    // Data plane (otp-4b/5b): when a TCP data plane is in play, payload
    // bytes arrive on sockets (not the control lane). Set it up NOW —
    // concurrent with the diff loop below, and before the peer sends — so
    // the connections are established promptly. Which end connects depends
    // on connection role (otp-5b): a DESTINATION **responder** (push)
    // accepts sockets off its bound listener; a DESTINATION **initiator**
    // (pull) dials the grant it received on `data_plane_host`. Byte
    // direction is the same either way (DESTINATION receives). The
    // NeedListSink gives the socket receive the same need-list strictness
    // the in-stream control loop applies inline; AbortOnDrop (inside the
    // responder run) bounds the accept task to this future. The shared resize
    // state below owns logical membership and the receiver's advertised
    // ceiling for both connection layouts; only socket acquisition differs.
    let recv_sink: Arc<dyn TransferSink> = Arc::new(data_plane::NeedListSink::new(
        Arc::clone(&sink),
        Arc::clone(&ledger),
        // otp-7b: only a resume session accepts block records on the
        // data plane; the sink validates + claims them against the same
        // ledger the in-stream arms use.
        resume_enabled.then(|| data_plane::ResumeRecv {
            resumed: Arc::clone(&files_resumed),
        }),
        small_file_probe.clone(),
    ));
    // D-2026-11-27-1: every receive worker's stall limit counts only while
    // bytes are owed; the ledger keeps the session's half of that account
    // (asked for and not yet begun, or every socket's END after
    // SourceDone) and the workers share it.
    let receive_stall = data_plane::ReceiveStall {
        owed: crate::remote::transfer::stall_guard::SessionOwed::new(
            ledger
                .lock()
                .expect("need ledger lock poisoned")
                .owed_bytes(),
        ),
        // TRANSFER_STALL_TIMEOUT, unless a test shortened the session's.
        limit: transport.stall_limit(),
    };
    #[cfg(test)]
    let receive_stall = data_plane::ReceiveStall {
        limit: instruments.stall_limit.unwrap_or(receive_stall.limit),
        ..receive_stall
    };
    // cr-r46-3: how long a receive worker's failure waits for the source's
    // own framed reason (`prefer_peer_error`).
    let receive_stall_limit = receive_stall.limit;
    let (mut data_plane_recv, resize_initial, resize_ceiling) =
        match negotiated.responder_data_plane {
            // DESTINATION responder (push, otp-4b): accept + receive.
            Some(rdp) => {
                let initial = rdp.initial_streams() as usize;
                let run = rdp.spawn(
                    recv_sink,
                    progress.clone(),
                    phase_trace.clone(),
                    small_file_probe.clone(),
                    receive_stall,
                );
                let ceiling = run.ceiling;
                (
                    Some(data_plane::DestRecvPlane::Responder(run)),
                    initial,
                    ceiling,
                )
            }
            // DESTINATION initiator (pull, otp-5b): dial + receive when the
            // SOURCE responder granted a data plane and we have a host to dial.
            None => match (&negotiated.accept.data_plane, data_plane_host) {
                (Some(grant), Some(host)) => {
                    let initial = grant.initial_streams as usize;
                    let run = data_plane::dial_destination_data_plane(
                        host,
                        grant,
                        negotiated.open.receiver_capacity.as_ref(),
                        recv_sink,
                        progress.clone(),
                        instruments.trace_data_plane,
                        phase_trace.clone(),
                        small_file_probe.clone(),
                        receive_stall,
                    )
                    .await?;
                    // The DESTINATION initiator seeds the same logical resize
                    // state from the exact epoch-0 sockets it dialed and uses
                    // the capacity it advertised in SessionOpen. The SOURCE
                    // responder's dial resolves that same ceiling, so both
                    // ends admit identical ADD/REMOVE targets even when the
                    // advertised limit is below this host's fresh local read.
                    // ADD dials an epoch-N socket here; REMOVE opens none.
                    let ceiling = crate::dial::receiver_stream_ceiling(
                        negotiated.open.receiver_capacity.as_ref(),
                    );
                    (
                        Some(data_plane::DestRecvPlane::Initiator(Box::new(run))),
                        initial,
                        ceiling,
                    )
                }
                // A grant with no host to dial is an inconsistent initiator
                // config: fail fast, mirroring the SOURCE initiator
                // (`source_send_half`). The SOURCE responder has already bound
                // and blocks accepting the socket this end would dial, so
                // silently taking the in-stream branch cannot fall back — it
                // would deadlock until the responder's accept times out. A
                // grant means the initiator MUST dial (contract §Transport).
                // (review otp-5b-1 finding.)
                (Some(_), None) => {
                    return Err(eyre::Report::new(SessionFault::internal(
                        "responder granted a TCP data plane but this DESTINATION \
                     initiator has no host to dial",
                    )))
                }
                // No grant (the responder could not bind, or the initiator
                // asked for in-stream): the in-stream carrier.
                (None, _) => (None, 0usize, 0usize),
            },
        };
    let mut resize_state = data_plane_recv
        .as_ref()
        .map(|_| DestinationResizeState::new(resize_initial, resize_ceiling));

    // otp-7a/7b: the DESTINATION chooses the resume block size (plan D5
    // — it hashes first; the SOURCE reads the size from each
    // BlockHashList): 0 ⇒ default, clamped to THIS CARRIER's cap
    // (D-2026-07-10-1 in-stream, D-2026-07-10-2 data plane) — decided
    // here, after the carrier is settled.
    let resume_block_size = {
        let ceiling = if data_plane_recv.is_some() {
            MAX_DATA_PLANE_RESUME_BLOCK_SIZE
        } else {
            MAX_IN_STREAM_RESUME_BLOCK_SIZE
        };
        match negotiated
            .open
            .resume
            .as_ref()
            .map(|r| r.block_size as usize)
            .unwrap_or(0)
        {
            0 => DEFAULT_BLOCK_SIZE,
            bs => bs.clamp(MIN_RESUME_BLOCK_SIZE, ceiling),
        }
    };

    let mut pending: Vec<FileHeader> = Vec::new();
    let mut needed_paths: Vec<String> = Vec::new();
    // TRANSFER_RULINGS T3: each resumed file whose source may still ask
    // for its next window of hashes, by path.
    let mut resume_windows: HashMap<EntryName, ResumeHasher> = HashMap::new();
    let mut manifest_complete = false;
    // unreadable-dir-exit-0: the source was not read whole, so a mirror
    // deletes nothing (set at `ManifestComplete`).
    let mut deletions_withheld = false;
    let mut files_written: u64 = 0;
    let mut bytes_written: u64 = 0;
    // Per-file failures the sink contained instead of faulting
    // (D-2026-07-30-1), merged from every lane. Only the failure report
    // is kept here — `files_written` / `bytes_written` above stay the
    // counters each lane folds into.
    let mut contained_failures = crate::remote::transfer::SinkOutcome::default();
    // cr-uv3-1: the source's ticket for what it sent, handed on in the
    // summary to whoever will ask for the source to be removed.
    let mut source_ticket: Vec<u8> = Vec::new();
    let mut need_batch_seq = 0u64;
    // pfc-6: metadata-only attribute repair at the diff. Shared by both
    // carriers because the DESTINATION owns its filesystem in every
    // topology; disabled for a destination that writes nothing, which on
    // this end is exactly a dry-run or `--null` local apply.
    let attribute_repair = Arc::new(AttributeRepair {
        enabled: local_apply
            .as_ref()
            .is_none_or(local::LocalApply::applies_changes),
        repaired: AtomicU64::new(0),
        // cr-ecm12-2: said by the list — the local carrier's own filter,
        // or the one the session was opened with.
        left_listed: match &local_apply {
            Some(apply) => apply.mirror_scope_filter.files_from_left,
            None => negotiated
                .open
                .filter
                .as_ref()
                .is_some_and(|filter| filter.files_from_left),
        },
        kept: std::sync::Mutex::new(Vec::new()),
        uncompared: std::sync::Mutex::new(Vec::new()),
        // A remote destination has no local-phase probe; ls-1 measures the
        // local route only, so the probe comes from `LocalApply` when one is
        // present and is inert otherwise.
        phase_probe: local_apply
            .as_ref()
            .map(|apply| apply.phase_probe.clone())
            .unwrap_or_else(LocalPhaseProbe::disabled),
        // TRANSFER_RULINGS T2: the run's claims, the ones its writers make.
        claims: Arc::clone(&claims),
        clashes: std::sync::Mutex::new(Vec::new()),
        link_clashes: std::sync::Mutex::new(Vec::new()),
        // TRANSFER_RULINGS T2 (a later retry): the run this one retries
        // left each entry's place — the local carrier's own, or the list the
        // session was opened with.
        retry_places: retry_places.clone(),
        refused: std::sync::Mutex::new(Vec::new()),
        // TRANSFER_RULINGS T2 (a dry run): a dry run notes the names it
        // would make where nothing stands.
        folds: local_apply
            .as_ref()
            .is_some_and(|la| la.dry_run)
            .then(|| std::sync::Mutex::new(UnseenFolds::default())),
        // diff-resolve-uncached, checker-dial-cheap-checks: the writers'
        // containment cache, for the comparison to resolve each entry's place
        // through as they do — on either carrier.
        containment: sink.containment(),
    });
    // ls-5: ONE destination directory-sweep cache for the whole session,
    // shared by both carriers for the same reason the repair state is —
    // the destination owns its filesystem in every topology. The local
    // carrier's rides `LocalApply` so a test can inject and observe the
    // very cache the session answers from; the wire destination builds
    // its own.
    let dir_stats: Arc<dir_stat::DirStatCache> = local_apply
        .as_ref()
        .map(|apply| Arc::clone(&apply.dir_stats))
        .unwrap_or_default();

    // otp-11: the LOCAL carrier's apply pipeline — spawned before the
    // loop so applies run concurrent with the diff, exactly as the
    // data-plane receive does.
    let mut local_run = local_apply.as_ref().map(|la| la.start(progress.clone()));

    // cr-r46-3, cr-r49-3: a receive worker that fails — a socket given up
    // at the stall limit among them — ends the session in either layout,
    // wherever this loop is waiting: for the next control frame (a wedged
    // source may never send one), in a control send the source is not
    // reading (a `NeedBatch`, `NeedComplete`, a resize's acknowledgement),
    // in a long step of its own (a chunk's diff hashing under
    // `--checksum`, a resume's block hashes). The whole loop runs inside
    // the one construction, so a wait added to it later is cut short too.
    // A worker that ends cleanly does not end it. (The mirror's delete pass
    // runs once `SourceDone` has joined every worker, so none is left to
    // fail during it.)
    let worker_failed = data_plane_recv
        .as_ref()
        .map(data_plane::DestRecvPlane::worker_failed);
    // grpc-carrier-no-stall-limit (D-2026-11-27-1): on the in-stream
    // carrier the payload rides the control lane, so a wait on it counts
    // toward the stall limit while the ledger says the lane is owed bytes —
    // a record open on it, or a need asked for and not begun. A source gone
    // silent then ends the session as stalled, as a data-plane socket's
    // guard ends it; with nothing owed, the lane waits without a limit.
    let in_stream_carrier = data_plane_recv.is_none() && local_apply.is_none();
    if in_stream_carrier {
        let account = Arc::clone(&ledger);
        transport.count_stalls(Some(Arc::new(move || {
            account
                .lock()
                .map_or(true, |ledger| ledger.control_lane_owed())
        })));
    }
    // Whether the source has said `SourceDone`: it then frames no reason
    // of its own, so a worker failing as the plane finishes is reported at
    // once, as `prefer_peer_error` rules.
    let mut source_said_done = false;
    let raced: Option<Result<DestinationOutcome>> = tokio::select! {
    biased;
    () = worker_failure(worker_failed.as_ref()) => None,
    // The driver rides boxed (tests/stack_budget.rs): held by value, every
    // debug frame above it — this one, the session's, the caller's — kept a
    // copy of its whole state, and with TRANSFER_RULINGS T2 the small stack
    // the sessions are held to overflowed.
    result = Box::pin(async {
    // TREE_FIDELITY D2 (slice 3): the directories the diff found nothing
    // at, made once the source's whole manifest is in (`settle_chunk_rest`);
    // in a run that writes nothing, how many would be. D3: whether the
    // manifest named anything but the source's own root. Held here, in the
    // boxed driver, not on the session's own frame (tests/stack_budget.rs).
    let mut directories_to_make = ToMake::default();
    let mut directories_would_make: u64 = 0;
    // TREE_FIDELITY D5, D9 (slice 5): and the links, made once every payload
    // has landed; in a run that writes nothing, how many would be.
    let mut links_would_make: u64 = 0;
    let mut named_beyond_root = false;
    // TREE_FIDELITY D9, D10 (slice 4): what the source did not carry —
    // counted, a sample named, and on a mirror every name kept. Boxed, and
    // here, off the session's own frame (tests/stack_budget.rs).
    let mut not_carried = Box::<crate::not_carried::NotCarriedAtDestination>::default();
    loop {
        let received = match transport.recv().await? {
            Some(f) => f,
            None => return Err(eyre::Report::new(SessionFault::closed("peer closed mid-session"))),
        };
        match received.frame {
            Some(Frame::ManifestEntry(header)) => {
                // ci-win-stack-budget: each of the larger frames is handled in
                // a future of its own, boxed, so that the driver's poll frame
                // holds none of its temporaries (see `SourceDone` below). An
                // entry passed over ends its future (`return Ok(())`), as it
                // ended the loop's turn.
                let taken: Result<()> = Box::pin(async {
                if manifest_complete {
                    return Err(violation(format!(
                        "manifest entry '{}' after ManifestComplete",
                        header.relative_path
                    )));
                }
                crate::windows_metadata::validate_manifest(header.windows_metadata.as_ref())
                    .map_err(|error| {
                        violation_for(
                            &header.relative_path,
                            format!(
                                "invalid manifest Windows metadata for '{}': {error:#}",
                                header.relative_path
                            ),
                        )
                    })?;
                // TREE_FIDELITY D1 (slice 3): an entry says what it is — a
                // kind this contract does not have, or a directory that
                // carries a file's metadata, is the peer's breach of it.
                let a_directory = crate::entry_kind::is_directory(&header);
                if !crate::entry_kind::is_known(&header)
                    || (a_directory && header.windows_metadata.is_some())
                {
                    return Err(violation_for(
                        &header.relative_path,
                        format!(
                            "manifest entry '{}' is of a kind this contract does not carry ({})",
                            header.relative_path, header.kind
                        ),
                    ));
                }
                // TREE_FIDELITY D1 (slice 5): a link's entry holds its target
                // and nothing of a file's — and no other entry holds a target.
                if let Some(breach) = crate::link::breach(&header) {
                    return Err(violation_for(&header.relative_path, breach));
                }
                let a_link = crate::entry_kind::is_link(&header);
                let the_root = header.relative_path.is_empty() && header.raw_relative_path.is_none();
                if !(a_directory && the_root) {
                    named_beyond_root = true;
                }
                // tf-5e-mirror-one-file: by the entry's kind, never its name's
                // shape. TREE_FIDELITY D3 (`tf-5e`): and a source that is one
                // link — the destination's root is that link, and nothing is
                // planned or removed through it, whatever it points to there.
                if the_root && (crate::entry_kind::has_payload(&header) || a_link) {
                    source_is_one_entry = true;
                }
                // otp-6b: retain the full source path set for the mirror
                // diff (the need list keeps only files needing transfer).
                if mirror_enabled {
                    // cr-ssc5-5: one identity per entry — a raw-named entry
                    // goes to the planner as (text, bytes) and is kept under
                    // whichever this destination stores; only representable
                    // names enter the text set.
                    match &header.raw_relative_path {
                        Some(raw) => source_raw_files.push(crate::mirror_planner::RawNamedEntry {
                            text: header.relative_path.clone(),
                            raw: raw.clone(),
                        }),
                        None => {
                            source_files.insert(header.relative_path.clone());
                        }
                    }
                }
                // Contract v7 (D-F, A13), manifest-key-display-text: a
                // manifest that names one exact name twice is reported,
                // never silently merged — the first header wins, the second
                // is recorded here, by that name, and never granted. Two
                // names that only show as one text are two names: each is
                // its own entry (they were refused here as one, the second
                // never copied).
                if !seen_manifest.insert(EntryName::of_header(&header)) {
                    let mut reason = crate::raw_name::DUPLICATE_MANIFEST_PATH_REASON.to_string();
                    if let Some(raw) = &header.raw_relative_path {
                        reason.push_str(": raw bytes ");
                        reason.push_str(&crate::raw_name::escape_raw(raw));
                    }
                    contained_failures.record_named_failure(
                        &header.relative_path,
                        header.raw_relative_path.clone(),
                        reason,
                    );
                    return Ok(());
                }
                // json-progress-not-json: the entry's size, for a display —
                // a file's (a directory has none, nor has a link).
                if let Some(p) = progress.as_ref().filter(|_| !a_directory && !a_link) {
                    p.report_file_size(&header);
                }
                // Contract v7 (D-F, A13): a name this destination cannot
                // create from its bytes is reported at intake, whatever the
                // diff would have said, and never granted; it stays in the
                // mirror's kept set above so no counterpart is deleted.
                if header.raw_relative_path.is_some() && !raw_names_storable {
                    contained_failures.record_named_failure(
                        &header.relative_path,
                        header.raw_relative_path.clone(),
                        crate::raw_name::DESTINATION_CANNOT_STORE_REASON.to_string(),
                    );
                    return Ok(());
                }
                // TREE_FIDELITY D6, D12 (slice 5): a link this destination
                // cannot make — on a system links are not carried to yet, or
                // of a target the other family stored — fails at intake, in a
                // kind of its own, and is never compared or made; what stands
                // at its name is left (the entry is in the mirror's kept set
                // above, and its failure shields it).
                if a_link {
                    let refused = crate::link::refused_at(dst_root).or_else(|| {
                        crate::link::target_of(&header)
                            .and_then(|link| crate::link::made_here(link).err())
                    });
                    if let Some(failure) = refused {
                        contained_failures.record_link_failure(
                            EntryName::of_header(&header),
                            failure,
                            crate::link::reason(failure),
                        );
                        return Ok(());
                    }
                }
                pending.push(header);
                if pending.len() >= DEST_DIFF_CHUNK {
                    let chunk = std::mem::take(&mut pending);
                    if let Some(la) = &local_apply {
                        diff_chunk_and_apply_local(
                            la,
                            &mut local_run,
                            chunk,
                            dst_root,
                            canonical_dst_root.as_deref(),
                            &compare_opts,
                            &mut granted,
                            &mut needed_paths,
                            progress.as_ref(),
                            &attribute_repair,
                            &dir_stats,
                            &mut contained_failures,
                            &mut directories_to_make,
                        )
                        .await?;
                    } else {
                        diff_chunk_and_send_needs(
                            transport,
                            sink.as_ref(),
                            chunk,
                            dst_root,
                            canonical_dst_root.as_deref(),
                            &compare_opts,
                            resume_enabled,
                            resume_block_size,
                            &ledger,
                            &mut needed_paths,
                            progress.as_ref(),
                            phase_trace.as_ref(),
                            &mut need_batch_seq,
                            &attribute_repair,
                            &dir_stats,
                            &mut resume_windows,
                            &mut contained_failures,
                            &mut directories_to_make,
                        )
                        .await?;
                    }
                }
                Ok(())
                })
                .await;
                taken?;
            }
            Some(Frame::ManifestPruned(pruned)) => {
                if manifest_complete {
                    return Err(violation("ManifestPruned after ManifestComplete".into()));
                }
                if !mirrors_filtered_subset(&negotiated.open) {
                    return Err(violation(
                        "ManifestPruned on a session that does not mirror a filtered subset"
                            .into(),
                    ));
                }
                pruned_paths.extend(pruned.paths);
            }
            Some(Frame::ManifestNotCarried(names)) => {
                let handled: Result<()> = Box::pin(async {
                // TREE_FIDELITY D9, D10 (slice 4): what the source's walk did
                // not carry, before its manifest's end, on any session: each
                // counted by its kind, named on this end's lane for the run's
                // log, and on a mirror kept by its exact name.
                if manifest_complete {
                    return Err(violation("ManifestNotCarried after ManifestComplete".into()));
                }
                let mut told = Vec::new();
                let logged = progress.is_some();
                not_carried
                    .take(names, mirror_enabled, |entry, kind| {
                        if logged {
                            told.push((
                                entry.relative_path.clone(),
                                entry.raw_relative_path.clone(),
                                kind,
                            ));
                        }
                    })
                    .map_err(|breach| violation(breach.0))?;
                if let Some(p) = progress.as_ref() {
                    for (path, raw, kind) in told {
                        p.report_not_carried(path, raw, kind).await;
                    }
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::ManifestComplete(complete)) => {
                let handled: Result<()> = Box::pin(async {
                if let Some(trace) = &phase_trace {
                    trace.event("manifest_complete_received", SessionPhaseFields::default());
                }
                if manifest_complete {
                    return Err(violation("duplicate ManifestComplete".into()));
                }
                source_ticket.clone_from(&complete.sent_ticket);
                // cr-ssc6-1: a scoped (retry) scan names every requested
                // path it could not put on the manifest; each is this
                // session's contained failure, recorded before the diff so
                // the summary, the exit status and the move gate all see it.
                // unreadable-dir-exit-0: and every scan names each entry it
                // could not read — a directory among them — the same way.
                record_scan_failures(&mut contained_failures, &complete.scan_failures);
                if complete.scan_failures_dropped > 0 {
                    contained_failures.record_unnamed_failures(complete.scan_failures_dropped);
                }
                // review otp-9b F1 (R49-F2 on the session): an initiator
                // that declared "the source will be deleted after this
                // transfer" (`blit move`) must NOT get a success out of
                // an incomplete source scan — files the scan could not
                // read would be silently lost when the caller deletes
                // the source. Same abort point as the mirror guard.
                if negotiated.open.require_complete_scan && !complete.scan_complete {
                    return Err(eyre::Report::new(SessionFault::refusal(
                        session_error::Code::ScanIncomplete,
                        format!(
                            "transfer refused: the source scan did not complete \
                             ({}) and the operation requires a complete scan \
                             (move deletes the source afterwards)",
                            unread_entries(&complete)
                        ),
                    )));
                }
                // otp-6b: mirror deletions are data-loss-dangerous when the
                // source scan was incomplete — a source file missing from an
                // aborted scan would be misclassified extraneous and deleted
                // at the dest. unreadable-dir-exit-0 (D-2026-07-09-1): so
                // such a mirror deletes nothing — and copies all the rest,
                // with what could not be read reported above, as `copy`
                // does. It refused the whole mirror here, before any
                // transfer, over one directory it could not read.
                if mirror_enabled && !complete.scan_complete {
                    deletions_withheld = true;
                    log::warn!(
                        "mirror deletes nothing: the source was not read whole ({}) — \
                         deleting now could remove files the source still has",
                        unread_entries(&complete)
                    );
                } else if mirror_enabled && complete.scan_failures_dropped > 0 {
                    // cr-r50-1: a scan complete without an entry that failed
                    // (its time could not be read) leaves that entry's
                    // destination alone by the entry's name — and a report
                    // past its bound names not every one. One it does not
                    // name cannot be shielded, so the mirror deletes nothing
                    // (it deleted the one the report dropped).
                    deletions_withheld = true;
                    log::warn!(
                        "mirror deletes nothing: {} of the entries that failed could \
                         not be named ({}) — deleting now could remove one of them",
                        complete.scan_failures_dropped,
                        unread_entries(&complete)
                    );
                }
                // D-2026-11-27-1: from here the source owes every need
                // asked for in full (before it, it may still be scanning,
                // and a mirror or complete-scan source holds every payload).
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .manifest_complete();
                let chunk = std::mem::take(&mut pending);
                if let Some(la) = &local_apply {
                    diff_chunk_and_apply_local(
                        la,
                        &mut local_run,
                        chunk,
                        dst_root,
                        canonical_dst_root.as_deref(),
                        &compare_opts,
                        &mut granted,
                        &mut needed_paths,
                        progress.as_ref(),
                        &attribute_repair,
                        &dir_stats,
                        &mut contained_failures,
                        &mut directories_to_make,
                    )
                    .await?;
                } else {
                    diff_chunk_and_send_needs(
                        transport,
                        sink.as_ref(),
                        chunk,
                        dst_root,
                        canonical_dst_root.as_deref(),
                        &compare_opts,
                        resume_enabled,
                        resume_block_size,
                        &ledger,
                        &mut needed_paths,
                        progress.as_ref(),
                        phase_trace.as_ref(),
                        &mut need_batch_seq,
                        &attribute_repair,
                        &dir_stats,
                        &mut resume_windows,
                        &mut contained_failures,
                        &mut directories_to_make,
                    )
                    .await?;
                }
                // TREE_FIDELITY D2, D5 (slice 3): every entry diffed, and the
                // session not refused for its scan — the directories the
                // source carries that the destination has nothing at are
                // made now, as parents are made, beneath the root held. A run
                // that writes nothing counts what it would make.
                let to_make = std::mem::take(&mut directories_to_make.directories);
                if local_apply
                    .as_ref()
                    .is_none_or(local::LocalApply::applies_changes)
                {
                    Box::pin(make_carried_directories(
                        sink.as_ref(),
                        to_make,
                        &mut contained_failures,
                    ))
                    .await?;
                } else {
                    directories_would_make += to_make.len() as u64;
                }
                // clp-2: every manifest entry has now been diffed, so the
                // `ManifestBatch` denominator this end reported is final.
                // Without the signal a consumer cannot tell an up-to-date
                // tree (nothing needed, ever) from a scan still running.
                if let Some(p) = progress.as_ref() {
                    p.report_diff_complete().await;
                }
                // NeedComplete only after ManifestComplete received
                // AND every entry diffed — both true here.
                transport
                    .send(frame(Frame::NeedComplete(NeedComplete {})))
                    .await?;
                if let Some(trace) = &phase_trace {
                    trace.event("need_complete_sent", SessionPhaseFields::default());
                }
                manifest_complete = true;
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::FileBegin(header)) => {
                let handled: Result<()> = Box::pin(async {
                // Payload records ride the control lane only under the
                // in-stream carrier; with a TCP data plane active they
                // flow over the sockets, so one here is a violation.
                if data_plane_recv.is_some() {
                    return Err(violation(format!(
                        "file record '{}' on the control lane while a TCP data plane is active",
                        header.relative_path
                    )));
                }
                if !manifest_complete {
                    return Err(violation(format!(
                        "payload record for '{}' before ManifestComplete",
                        header.relative_path
                    )));
                }
                // Contract v7: the ledger holds the grant. A resume-flagged
                // grant may be satisfied ONLY by its block record (review
                // F3); a path that is not Granted is named for what it is
                // (announced twice, delivered, failed, never granted).
                // manifest-key-display-text: the record names its entry by
                // its exact name (`file_begin` is the manifest's header).
                let manifest_header = {
                    let granted = ledger
                        .lock()
                        .expect("need ledger lock poisoned")
                        .granted(&header)
                        .map(|(manifest, resume)| (manifest.clone(), resume));
                    match granted {
                        Some((manifest, false)) => manifest,
                        _ => {
                            // Not an ordinary grant: the ledger words the
                            // violation (resume-flagged, or not on the list).
                            ledger
                                .lock()
                                .expect("need ledger lock poisoned")
                                .activate_file(&header, need_ledger::Lane::Control)?;
                            unreachable!("activate_file rejects every non-granted state")
                        }
                    }
                };
                // Contract v7 (D-F): the manifest is authoritative for the
                // name — the record's raw bytes are taken from it, never
                // from the wire record.
                let header = FileHeader {
                    relative_path: manifest_header.relative_path.clone(),
                    raw_relative_path: manifest_header.raw_relative_path.clone(),
                    ..header
                };
                let name = EntryName::of_header(&header);
                crate::windows_metadata::validate_payload_against_manifest(
                    header.windows_metadata.as_ref(),
                    manifest_header.windows_metadata.as_ref(),
                )
                .map_err(|error| {
                    violation_for(
                        &header.relative_path,
                        format!(
                            "invalid Windows metadata for '{}': {error:#}",
                            header.relative_path
                        ),
                    )
                })?;
                if header.size != manifest_header.size
                    || header.mtime_seconds != manifest_header.mtime_seconds
                    || header.permissions != manifest_header.permissions
                {
                    return Err(violation_for(
                        &header.relative_path,
                        format!(
                            "payload header for '{}' changed after the manifest",
                            header.relative_path
                        ),
                    ));
                }
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .activate_file(&name, need_ledger::Lane::Control)?;
                let outcome = receive_file_record(transport, sink.as_ref(), &header).await?;
                // The record's terminator settles the need from the
                // sink's own outcome: Completed if the writer committed,
                // Failed if it was discarding or the source retracted.
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .settle_file(
                        &name,
                        need_ledger::Lane::Control,
                        outcome.file_failed(&name),
                    )?;
                files_written += outcome.files_written as u64;
                bytes_written += outcome.bytes_written;
                contained_failures.merge_failures(&outcome);
                // otp-10b-2: in-stream per-file progress, same convention
                // as the data-plane receive (`execute_receive_pipeline`):
                // bytes ride Payload, FileComplete is byteless. A file the
                // sink contained as a per-file failure never completes on
                // this lane (D-2026-07-30-1).
                if let Some(p) = &progress {
                    p.report_payload(0, outcome.bytes_written);
                    p.report_file_outcome(name, &outcome).await;
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::FileSkipped(skipped)) => {
                let handled: Result<()> = Box::pin(async {
                // Contract v7 (SOURCE_SIDE_CONTAINMENT D-A): the SOURCE
                // will not deliver this granted file. Valid only on the
                // carrier the payloads ride, after ManifestComplete, and
                // only for a need still Granted — the ledger words any
                // other state as the violation it is. The failure goes
                // through the one chokepoint every contained failure uses.
                if data_plane_recv.is_some() {
                    return Err(violation(format!(
                        "skip for '{}' on the control lane while a TCP data plane is active",
                        skipped.relative_path
                    )));
                }
                if !manifest_complete {
                    return Err(violation(format!(
                        "skip for '{}' before ManifestComplete",
                        skipped.relative_path
                    )));
                }
                // manifest-key-display-text: the skip names its entry by
                // its exact name — its bytes where it is not text.
                let name =
                    EntryName::from_wire(&skipped.relative_path, &skipped.raw_relative_path);
                close_skipped_record(sink.as_ref(), &ledger, &name)?;
                if let Some(p) = &progress {
                    p.report_file_failed(name.clone(), skipped.reason.clone())
                        .await;
                }
                contained_failures.record_failure(name, skipped.reason);
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::Block(block)) => {
                let handled: Result<()> = Box::pin(async {
                // otp-7a: a resume block record opens with its first
                // BlockTransfer (no begin frame). Claim the need and run
                // the strictly-serialized record to its completion frame.
                let header = claim_resume_record(
                    &EntryName::of(&block.relative_path, block.raw_relative_path.as_deref()),
                    resume_enabled,
                    data_plane_recv.is_some(),
                    manifest_complete,
                    &ledger,
                    true,
                )?;
                let name = EntryName::of_header(&header);
                let outcome =
                    receive_block_record(transport, sink.as_ref(), &header, block).await?;
                files_written += outcome.files_written as u64;
                bytes_written += outcome.bytes_written;
                contained_failures.merge_failures(&outcome);
                // The whole block record (patch bytes + completion) ran
                // to its completion frame — one resumed file done, unless
                // the sink contained it as a per-file failure or the
                // source closed it failed: that is neither a resumed file
                // nor a completion.
                let resumed = !outcome.file_failed(&name);
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .settle_resume(&name, need_ledger::Lane::Control, !resumed)?;
                if resumed {
                    files_resumed.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(p) = &progress {
                    p.report_payload(0, outcome.bytes_written);
                    p.report_file_outcome(name, &outcome).await;
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::BlockComplete(complete)) => {
                let handled: Result<()> = Box::pin(async {
                // otp-7a: a zero-block record — every block matched
                // (identical content, e.g. an mtime-only touch), so the
                // completion frame arrives with no blocks before it and
                // finalization stamps size/mtime/perms.
                let header = claim_resume_record(
                    &EntryName::of(&complete.relative_path, complete.raw_relative_path.as_deref()),
                    resume_enabled,
                    data_plane_recv.is_some(),
                    manifest_complete,
                    &ledger,
                    false,
                )?;
                let name = EntryName::of_header(&header);
                let outcome = close_zero_block_record(sink.as_ref(), &header, &complete).await?;
                files_written += outcome.files_written as u64;
                bytes_written += outcome.bytes_written;
                contained_failures.merge_failures(&outcome);
                let resumed = !outcome.file_failed(&name);
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .settle_resume(&name, need_ledger::Lane::Control, !resumed)?;
                if resumed {
                    files_resumed.fetch_add(1, Ordering::Relaxed);
                }
                // Zero-block record: nothing transferred, the file is
                // complete (identical content, metadata stamped) unless
                // the sink contained its finalization as a failure.
                if let Some(p) = &progress {
                    if outcome.bytes_written > 0 {
                        p.report_payload(0, outcome.bytes_written);
                    }
                    p.report_file_outcome(name, &outcome).await;
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::TarShardHeader(shard)) => {
                let handled: Result<()> = Box::pin(async {
                if data_plane_recv.is_some() {
                    return Err(violation(
                        "tar shard record on the control lane while a TCP data plane is active"
                            .into(),
                    ));
                }
                if !manifest_complete {
                    return Err(violation("tar shard record before ManifestComplete".into()));
                }
                // Contract v7: every member must be an ordinary Granted need
                // (a resume-flagged grant may not be satisfied through a
                // tar shard — review F3) and match its retained manifest
                // header. Checked and RESERVED (`Granted` →
                // `Active(control, Shard)`, cr-ssc1-3) under one ledger
                // lock; the members settle after the record is written,
                // from its outcome.
                {
                    let wait_started = small_file_probe.as_ref().map(|p| p.start());
                    let mut ledger = ledger.lock().expect("need ledger lock poisoned");
                    let hold_started = small_file_probe.as_ref().map(|p| p.start());
                    for header in &shard.files {
                        // manifest-key-display-text: each member by its
                        // exact name.
                        let Some((manifest, _)) = ledger.granted(header) else {
                            return Err(violation_for(
                                &header.relative_path,
                                format!(
                                    "tar shard entry '{}' which is not on the need list",
                                    header.relative_path
                                ),
                            ));
                        };
                        crate::windows_metadata::validate_payload_against_manifest(
                            header.windows_metadata.as_ref(),
                            manifest.windows_metadata.as_ref(),
                        )
                        .map_err(|error| {
                            violation_for(
                                &header.relative_path,
                                format!(
                                    "invalid Windows metadata for '{}': {error:#}",
                                    header.relative_path
                                ),
                            )
                        })?;
                        if header.size != manifest.size
                            || header.mtime_seconds != manifest.mtime_seconds
                            || header.permissions != manifest.permissions
                        {
                            return Err(violation_for(
                                &header.relative_path,
                                format!(
                                    "tar shard header for '{}' changed after the manifest",
                                    header.relative_path
                                ),
                            ));
                        }
                    }
                    ledger.reserve_shard_members(&shard.files, need_ledger::Lane::Control)?;
                    drop(ledger);
                    if let (Some(probe), Some(wait_started), Some(hold_started)) =
                        (&small_file_probe, wait_started, hold_started)
                    {
                        probe.note_claim(
                            SmallFileCarrier::InStream,
                            shard.files.len(),
                            1,
                            shard.files.len(),
                            hold_started.duration_since(wait_started),
                            hold_started.elapsed(),
                        );
                    }
                }
                let shard_members = shard.files.clone();
                // Capture member paths for the per-file progress lane
                // before the record consumes the shard (the data-plane
                // receive does the same); skip the allocation when no one
                // is listening.
                let member_paths: Option<Vec<EntryName>> = progress
                    .as_ref()
                    .map(|_| shard.files.iter().map(EntryName::of_header).collect());
                let outcome =
                    receive_tar_record(transport, sink.as_ref(), shard, small_file_probe.as_ref())
                        .await?;
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .settle_shard_members(&shard_members, need_ledger::Lane::Control, |member| {
                        outcome.file_failed(member)
                    })?;
                files_written += outcome.files_written as u64;
                bytes_written += outcome.bytes_written;
                contained_failures.merge_failures(&outcome);
                if let Some(p) = &progress {
                    p.report_payload(0, outcome.bytes_written);
                    // pfc-3: a shard member the sink contained as its own
                    // failure never landed, so it never completes — the
                    // outcome answers per member (the data-plane carrier
                    // filters the same way at `pipeline.rs`).
                    for path in member_paths.unwrap_or_default() {
                        p.report_file_outcome(path, &outcome).await;
                    }
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::Resize(resize)) => {
                let handled: Result<()> = Box::pin(async {
                let state = resize_state.as_mut().ok_or_else(|| {
                    violation("DataPlaneResize on a session with no data plane".into())
                })?;
                if let Some(trace) = &phase_trace {
                    trace.event(
                        "resize_received",
                        SessionPhaseFields {
                            epoch: Some(resize.epoch),
                            target_streams: Some(resize.target_stream_count),
                            live_streams: Some(state.live_streams as u32),
                            ..Default::default()
                        },
                    );
                }
                let decision = state.classify(&resize)?;
                let (ack, action) = match decision {
                    DestinationResizeDecision::Replay(ack) => (ack, "replay"),
                    DestinationResizeDecision::Refuse => {
                        (state.settle(resize, false), "bound_refused")
                    }
                    DestinationResizeDecision::Apply(DataPlaneResizeOp::Remove) => {
                        // The SOURCE retires the logical worker and emits that
                        // stream's ordinary END. The DESTINATION closes no
                        // socket here; its receive worker drains END normally.
                        (state.settle(resize, true), "logical_remove")
                    }
                    DestinationResizeDecision::Apply(DataPlaneResizeOp::Add) => {
                        // ADD is the sole role-specific transport step. A
                        // responder arms an authenticated accept; an initiator
                        // dials and starts its receive worker before ACK. A
                        // preparation failure is a refusal because acceptance
                        // has not yet crossed the wire.
                        let accepted = match data_plane_recv
                            .as_mut()
                            .expect("resize state exists only with a data plane")
                        {
                            data_plane::DestRecvPlane::Responder(run) => {
                                if let Some(trace) = &phase_trace {
                                    trace.event(
                                        "resize_arm_queue_begin",
                                        SessionPhaseFields {
                                            epoch: Some(resize.epoch),
                                            target_streams: Some(resize.target_stream_count),
                                            ..Default::default()
                                        },
                                    );
                                }
                                run.arm(resize.epoch, resize.sub_token.clone())
                            }
                            data_plane::DestRecvPlane::Initiator(run) => {
                                match run.add_dialed_stream(resize.epoch, &resize.sub_token).await {
                                    Ok(()) => true,
                                    Err(err) => {
                                        if instruments.trace_data_plane {
                                            eprintln!(
                                                "[data-plane-client] refusing resize epoch {}: {err:#}",
                                                resize.epoch
                                            );
                                        }
                                        false
                                    }
                                }
                            }
                        };
                        if let Some(trace) = &phase_trace {
                            trace.event(
                                "destination_prepared",
                                SessionPhaseFields {
                                    action: Some(if accepted {
                                        "add_prepared"
                                    } else {
                                        "add_refused"
                                    }),
                                    epoch: Some(resize.epoch),
                                    target_streams: Some(resize.target_stream_count),
                                    accepted: Some(accepted),
                                    ..Default::default()
                                },
                            );
                        }
                        (state.settle(resize, accepted), "add")
                    }
                    DestinationResizeDecision::Apply(DataPlaneResizeOp::Unspecified) => {
                        unreachable!("classify rejects unspecified resize operations")
                    }
                };
                if let Some(trace) = &phase_trace {
                    trace.event(
                        "resize_ack_send_begin",
                        SessionPhaseFields {
                            action: Some(action),
                            epoch: Some(ack.epoch),
                            live_streams: Some(ack.effective_stream_count),
                            accepted: Some(ack.accepted),
                            ..Default::default()
                        },
                    );
                }
                transport.send(frame(Frame::ResizeAck(ack))).await?;
                if let Some(trace) = &phase_trace {
                    trace.event(
                        "resize_ack_sent",
                        SessionPhaseFields {
                            action: Some(action),
                            epoch: Some(ack.epoch),
                            live_streams: Some(ack.effective_stream_count),
                            accepted: Some(ack.accepted),
                            ..Default::default()
                        },
                    );
                }
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::ResumeWindow(request)) => {
                let handled: Result<()> = Box::pin(async {
                // TRANSFER_RULINGS T3: the source's word on a file whose
                // last window said there is more — the next window, hashed
                // now and no further, or, at 0, that it has stopped
                // comparing. Only for a file awaiting it, once.
                if !resume_enabled {
                    return Err(violation(format!(
                        "ResumeWindowRequest for '{}' in a session opened without resume",
                        request.relative_path
                    )));
                }
                // manifest-key-display-text: by the exact name it gives.
                let name = EntryName::of(
                    &request.relative_path,
                    request.raw_relative_path.as_deref(),
                );
                let Some(hasher) = resume_windows.remove(name.exact()) else {
                    return Err(violation_for(
                        &request.relative_path,
                        format!(
                            "ResumeWindowRequest for '{}' with no window of its hashes to follow",
                            shown_wire_name(&name.text, name.raw())
                        ),
                    ));
                };
                if request.blocks == 0 {
                    // D-2026-11-27-1: the comparing is over; the need is
                    // owed in full from here.
                    ledger
                        .lock()
                        .expect("need ledger lock poisoned")
                        .hashes_sent(&name);
                    return Ok(());
                }
                let blocks = u64::from(request.blocks).min(MAX_RESUME_BLOCK_HASHES);
                let window = resume_hash_next_window(hasher, blocks).await?;
                send_resume_window(
                    transport,
                    sink.as_ref(),
                    &ledger,
                    &mut resume_windows,
                    &name,
                    resume_block_size,
                    window,
                    true,
                )
                .await?;
                Ok(())
                })
                .await;
                handled?;
            }
            Some(Frame::SourceDone(_)) => {
                // ci-win-stack-budget: the session's close — the joins, the
                // links, the mirror's pass, the summary — runs in a future of
                // its own, boxed, so that the driver's poll frame holds none of
                // its temporaries: a debug build lays every temporary of a
                // function out side by side, and this driver's frame is on the
                // stack under every write the session makes
                // (tests/stack_budget.rs). Every way out of it ends the session.
                let closed: Result<DestinationOutcome> = Box::pin(async {
                if !manifest_complete {
                    return Err(violation("SourceDone before ManifestComplete".into()));
                }
                // TRANSFER_RULINGS T3: the source answers every window that
                // said there is more before it is done.
                if let Some(name) = resume_windows.keys().next() {
                    let path = &name.text;
                    return Err(violation_for(
                        path,
                        format!(
                            "SourceDone with {} resumed file(s) never told whether to go on \
                             comparing, '{path}' among them",
                            resume_windows.len()
                        ),
                    ));
                }
                // D-2026-11-27-1: the source closed every data socket
                // before saying so, so each one owes its END from now —
                // the join below is bounded by the stall limit, not by
                // a peer that never ends a socket.
                ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .source_done();
                source_said_done = true;
                // Completion, both carriers: the shared `outstanding`
                // set must be empty (every granted need claimed exactly
                // once). In-stream claims inline above; the data-plane
                // NeedListSink claims as payloads land, so joining the
                // receive task first drains the last of them (and
                // surfaces any receive error / stall). Set membership —
                // not a file count — is the contract (review F1: a count
                // proxy let a peer substitute or duplicate paths).
                // `finish()` drops the arm sender (no more ADD sockets) and
                // joins every receive worker. The shared resize state below,
                // not cumulative socket completions, reports final logical
                // membership.
                //
                // otp-11: the LOCAL carrier joins its apply pipeline with
                // the same discipline (drain every write, surface its
                // error) and takes the write totals as this end's
                // counters — the scorer stays the destination.
                if let Some(run) = local_run.take() {
                    let totals = run.finish().await?;
                    files_written = totals.files_written as u64;
                    bytes_written = totals.bytes_written;
                    contained_failures.merge_failures(&totals);
                }
                // SOURCE_SIDE_CONTAINMENT D3 (D-2026-09-28-4, ssc-4): the
                // R46-F2 apply-time refusal ("N source entries could not
                // be read during the transfer") is gone. A file that
                // enumerated is in the manifest, so its destination
                // counterpart is never extraneous and its unopenability
                // cannot make a deletion unsafe; the file is a per-file
                // failure (`files_failed`, exit 2, the D7 retry set). The
                // SCAN-time refusal at ManifestComplete stays.
                let final_logical_streams = resize_state.as_ref().map(|state| state.live_streams);
                let peak_logical_streams = resize_state.as_ref().map(|state| state.peak_streams);
                let receiver_ceiling = resize_state.as_ref().map(|state| state.ceiling);
                let (in_stream_carrier_used, data_plane_streams) = match data_plane_recv.as_mut() {
                    Some(run) => {
                        let totals = run.finish().await?;
                        if let Some(trace) = &phase_trace {
                            trace.event(
                                "data_plane_complete",
                                SessionPhaseFields {
                                    live_streams: final_logical_streams.map(|value| value as u32),
                                    receiver_ceiling: receiver_ceiling.map(|value| value as u32),
                                    peak_streams: peak_logical_streams.map(|value| value as u32),
                                    ..Default::default()
                                },
                            );
                        }
                        files_written = totals.outcome.files_written as u64;
                        bytes_written = totals.outcome.bytes_written;
                        contained_failures.merge_failures(&totals.outcome);
                        debug_assert!(
                            final_logical_streams.is_some(),
                            "receive data plane must have logical resize state"
                        );
                        data_plane_recv = None;
                        (false, final_logical_streams)
                    }
                    None => (true, None),
                };
                let unfulfilled = ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .open_count();
                if unfulfilled != 0 {
                    return Err(violation(format!(
                        "SourceDone with {unfulfilled} needed file(s) never delivered"
                    )));
                }
                // Belt-and-braces (review F3): with the per-record claims
                // above (in-stream inline, data-plane in NeedListSink),
                // an empty outstanding set implies every resume grant
                // completed as a block record — but verify the stronger
                // invariant directly rather than infer it. The data
                // plane's finish() above drained every receive worker,
                // so all socket-side claims have landed.
                let unresumed = ledger
                    .lock()
                    .expect("need ledger lock poisoned")
                    .open_resume_count();
                if unresumed != 0 {
                    return Err(violation(format!(
                        "SourceDone with {unresumed} resume grant(s) never completed by a block record"
                    )));
                }
                // TREE_FIDELITY D5 (slice 5): every payload has landed, so the
                // links the source carries that the destination has nothing at
                // are made now, each in its held parent — nothing of this run
                // is written through one, and a name another entry took since
                // the comparison (two names that are one where the destination
                // folds case) is that link's failure: nothing is made over it.
                // Before the mirror's deletions, which keep them. A run that
                // writes nothing counts what it would make.
                let links = std::mem::take(&mut directories_to_make.links);
                if local_apply
                    .as_ref()
                    .is_none_or(local::LocalApply::applies_changes)
                {
                    Box::pin(make_carried_links(
                        sink.as_ref(),
                        links,
                        &mut contained_failures,
                    ))
                    .await?;
                } else {
                    links_would_make += links.len() as u64;
                }
                // D-2026-07-30-1 Q1(b) is enforced at the CALLER's
                // source-delete step (pfc-5), never here: the contained
                // report rides the summary's `files_failed`, and every
                // source-deleting route refuses to delete while it is
                // non-zero. A session therefore contains per-file failures
                // under every declaration, mirror or not — pfc-2's interim
                // `!mirror_enabled` refusal existed only while the report
                // had no caller-side gate to reach.
                //
                // otp-6b: run the mirror delete pass now — after every payload
                // is written, so the dest tree is final and no about-to-arrive
                // file is misjudged extraneous. All blocking FS work (enumerate
                // + delete) runs on the blocking pool.
                //
                // Q1(a): the pass still runs under contained per-file
                // failures. The extraneous set is computed against a
                // complete source manifest (incomplete scans already refused
                // above), and a write-failed file is IN that manifest, so it
                // is never classified extraneous.
                //
                // tf-5e-mirror-one-file: a source that is one file has a
                // destination that is one file: nothing lies below it, and
                // the pass is not run. Run where nothing stood at the file's
                // name when the run began, it took the file just made for the
                // directory to plan beneath and refused it (`Not a
                // directory`): the file copied, and the run ended INTERNAL,
                // exit 1, on every route.
                let entries_deleted: u64 = if mirror_enabled
                    && !deletions_withheld
                    && !source_is_one_entry
                {
                    let dst = dst_root.to_path_buf();
                    let canonical = canonical_dst_root.clone();
                    let files = std::mem::take(&mut source_files);
                    let raw_files = source_raw_files.clone();
                    // cr-ssc1-1 (A19): every path that failed to land —
                    // source-side skip or retraction, destination-side
                    // containment — shields its destination subtree from
                    // the delete pass; the set is exact and uncapped.
                    // cr-r50-1: each by the identity it failed with — its
                    // exact bytes where its name is not text.
                    let (shielded, shielded_raw) = contained_failures.deletion_shield();
                    let pruned = std::mem::take(&mut pruned_paths);
                    // TREE_FIDELITY D9, D10 (slice 4): and what the source
                    // did not carry keeps what stands at its name.
                    let protecting = not_carried.take_protection();
                    let filter = mirror_filter.clone_without_cache();
                    let tolerate_nonempty = mirror_kind == MirrorMode::FilteredSubset;
                    // otp-11: `--dry-run` (local carrier only) plans the
                    // pass without deleting; every wire session executes.
                    let execute = local_apply.as_ref().is_none_or(|la| !la.dry_run);
                    // review otp-9b F2: if THIS future is dropped while the
                    // blocking pass runs (client disconnect, CancelJob),
                    // the guard's Drop flips the abort flag and the pass
                    // stops deleting instead of running to completion
                    // behind a cancelled job. (A completed await drops the
                    // guard too — harmless, the task is already done.)
                    let abort = Arc::new(AtomicBool::new(false));
                    let _abort_guard = AbortFlagOnDrop(Arc::clone(&abort));
                    // clp-2: the pass plans and deletes inside this one
                    // blocking call, so this is the only point at which a
                    // consumer can learn the copy is over and extraneous
                    // entries are being removed. A dry run plans without
                    // removing anything, so it must not announce deletion.
                    if execute {
                        if let Some(p) = progress.as_ref() {
                            p.report_delete_begin().await;
                        }
                    }
                    // ls-1: the delete pass owns one blocking call, so its
                    // span is the whole spawn_blocking body.
                    let delete_probe = local_apply
                        .as_ref()
                        .map(|la| la.phase_probe.clone())
                        .unwrap_or_else(LocalPhaseProbe::disabled);
                    // jl-1b: name each removal on the progress lane, as the
                    // wire-relative path (a directory's ends in `/`).
                    let deleted_progress = progress.clone();
                    let delete_claims = Arc::clone(&claims);
                    // TREE_FIDELITY D10 (slice 2): the root as the writers
                    // hold it — a served push's and a delegated pull's as
                    // their check judged it, any other's as the run began.
                    let held = sink.held_root();
                    let mut pass = tokio::task::spawn_blocking(move || {
                        let mut removed = |target: &Path, is_dir: bool| {
                            if let Some(p) = &deleted_progress {
                                if let Ok(relative) = target.strip_prefix(&dst) {
                                    let mut path = crate::path_posix::relative_path_to_posix(relative);
                                    let mut raw = crate::raw_name::raw_relative_bytes(relative);
                                    if is_dir {
                                        path.push('/');
                                        if let Some(raw) = raw.as_mut() {
                                            raw.push(b'/');
                                        }
                                    }
                                    p.report_deleted(path, raw);
                                }
                            }
                        };
                        delete_probe.measure(LocalPhase::Delete, || {
                            mirror_delete_pass_keeping(
                                &dst,
                                &files,
                                &raw_files,
                                &shielded,
                                &shielded_raw,
                                &filter,
                                &pruned,
                                &protecting,
                                tolerate_nonempty,
                                canonical.as_deref(),
                                held.as_deref(),
                                &abort,
                                execute,
                                &mut removed,
                                &delete_claims,
                            )
                        })
                    });
                    // review otp-10b-2 F1: a PEER fault mid-purge (a
                    // CancelJob on the serving source, a source-side
                    // abort) arrives as a control frame — a bare await
                    // here would leave it unread while deletions run to
                    // completion behind a cancelled session. Race ONE
                    // control-lane read against the pass (biased to the
                    // frame, so an already-queued cancel aborts the pass
                    // before its first delete); on any lane event, flip
                    // the abort flag, let the pass wind down at its next
                    // op, and surface the peer's fault instead of the
                    // aborted pass's error.
                    let mut peer_fault: Option<eyre::Report> = None;
                    let joined = tokio::select! {
                        biased;
                        received = transport.recv() => {
                            _abort_guard.0.store(true, Ordering::Release);
                            peer_fault = Some(match received {
                                Ok(Some(TransferFrame {
                                    frame: Some(Frame::Error(err)),
                                })) => eyre::Report::new(SessionFault::from_wire(err)),
                                Ok(Some(other)) => violation(format!(
                                    "unexpected {} during the mirror delete pass",
                                    frame_name(&other.frame)
                                )),
                                Ok(None) => eyre::Report::new(SessionFault::closed(
                                    "peer closed mid-session",
                                )),
                                Err(err) => err,
                            });
                            (&mut pass).await
                        }
                        joined = &mut pass => joined,
                    };
                    let pass_result = joined.map_err(|e| {
                        eyre::Report::new(SessionFault::internal(format!(
                            "mirror delete task panicked: {e}"
                        )))
                    })?;
                    if let Some(fault) = peer_fault {
                        // The peer's fault owns the outcome; the aborted
                        // pass's own "aborted" error is its consequence.
                        return Err(fault);
                    }
                    let (deleted_file_count, deleted_dir_count) = pass_result.map_err(|e| {
                        eyre::Report::new(SessionFault::internal(format!(
                            "mirror delete failed: {e:#}"
                        )))
                    })?;
                    // otp-11: the local summary reports the split; the
                    // wire summary keeps the one entries_deleted count.
                    if let Some(la) = &local_apply {
                        la.stats
                            .deleted_files
                            .store(deleted_file_count, Ordering::Relaxed);
                        la.stats
                            .deleted_dirs
                            .store(deleted_dir_count, Ordering::Relaxed);
                    }
                    deleted_file_count + deleted_dir_count
                } else {
                    0
                };
                // cr-ecm13-1: a file that stood where this run had left an
                // incomplete copy, and was kept, is a failure of that path.
                for (path, raw) in std::mem::take(
                    &mut *attribute_repair
                        .kept
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    contained_failures.record_failure_leaving(
                        path,
                        raw,
                        crate::remote::transfer::sink::A_FILE_WHERE_A_COPY_WAS_LEFT,
                        true,
                    );
                }
                // cr-r50-4: an entry the comparison could not compare is a
                // failure of that entry, its destination left as it stands —
                // by its exact name, as the manifest gave it.
                for (path, raw, kind) in std::mem::take(
                    &mut *attribute_repair
                        .uncompared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    contained_failures.record_known_failure(path, raw, kind.reason());
                }
                // TRANSFER_RULINGS T2: and each name the diff found to be a
                // file this run vouched for under another, a failure of its
                // own kind.
                for clash in std::mem::take(
                    &mut *attribute_repair
                        .clashes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    contained_failures.record_clash(&clash);
                }
                for clash in std::mem::take(
                    &mut *attribute_repair
                        .link_clashes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    contained_failures
                        .record_clash_as(&clash, crate::generated::ManifestEntryKind::Link);
                }
                // TRANSFER_RULINGS T2 (a later retry): and each entry not
                // written because what stands at its place is not shown to
                // be its own — by its exact name, its destination as it is.
                for refused in std::mem::take(
                    &mut *attribute_repair
                        .refused
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ) {
                    contained_failures.record_known_failure(
                        refused.name.text.clone(),
                        refused.name.raw.clone(),
                        refused.to_string(),
                    );
                }
                // manifest-key-display-text: every failure was recorded by
                // its exact name where it was made — none is named again
                // from the manifest by its text.
                let (retry_paths, failed_paths_raw, retry_paths_truncated) =
                    contained_failures.wire_failed_identities();
                // cr-r49-1: and which of them the source's scan could not
                // read.
                let failed_paths_unread =
                    contained_failures.wire_failed_unread(&retry_paths, &failed_paths_raw);
                // TRANSFER_RULINGS T2 (a later retry): and what stands at
                // each one's place now — every entry that failed, at the
                // source too — for a later retry to obey.
                let failed_paths_place = places_at_end(
                    dst_root,
                    canonical_dst_root.as_deref(),
                    &retry_paths,
                    &failed_paths_raw,
                    contained_failures.clashes(),
                    &claims,
                    retry_places.as_ref(),
                )
                .await;
                // cr-ecm13-3: and the bytes of those that are not text.
                // cr-ecm37-3: and an account inexact where the report cannot
                // carry every failure whose disposition is not known.
                // cr-ecm37-5: each entry linked to its exact name in the list.
                let failures =
                    contained_failures.wire_failures_linked(&retry_paths, &failed_paths_raw);
                let (left_in_place, left_in_place_raw, left_in_place_truncated) =
                    contained_failures.wire_left_account(&failures);
                let (removed_incomplete, removed_incomplete_raw, removed_incomplete_truncated) =
                    contained_failures.wire_removed_incomplete();
                // TRANSFER_RULINGS T2: every clash, past the 64 sampled. And
                // the run's claims are kept from now, for its next pass.
                let (clashes, clashes_truncated) = contained_failures.wire_clashes();
                claims.touch();
                let summary = TransferSummary {
                    files_transferred: files_written,
                    bytes_transferred: bytes_written,
                    entries_deleted,
                    in_stream_carrier_used,
                    files_resumed: files_resumed.load(Ordering::Relaxed),
                    // pfc-4 (contract v6): the destination is the scorer
                    // for failures too — this is the only end that knows
                    // which files did not land. `wire_failures` applies
                    // every sender-side bound the frame needs: the
                    // MAX_REPORTED_FILE_FAILURES count cap, per-entry
                    // string bounds, and the aggregate encoded-byte
                    // budget that keeps THIS frame under the 4 MiB
                    // decode limit (cr-pfc4-2 — same frame discipline as
                    // MAX_IN_STREAM_TAR_HEADER_BYTES above). The total
                    // stays exact. Every carrier and both roles ride this
                    // one construction, so no lane can report a short
                    // success the initiator cannot see.
                    files_failed: contained_failures.files_failed_total,
                    failures,
                    // TREE_FIDELITY D7 (slice 3): which of them are a
                    // directory's entry, from the exact set — made here,
                    // after the last await, so it is no part of what the
                    // session holds across one (tests/stack_budget.rs).
                    failed_paths_kind: contained_failures
                        .wire_failed_kinds(&retry_paths, &failed_paths_raw),
                    failed_paths: retry_paths,
                    failed_paths_truncated: retry_paths_truncated,
                    failed_paths_raw,
                    failed_paths_unread,
                    left_in_place,
                    left_in_place_truncated,
                    left_in_place_raw,
                    removed_incomplete,
                    removed_incomplete_truncated,
                    removed_incomplete_raw,
                    source_ticket: std::mem::take(&mut source_ticket),
                    clashes,
                    clashes_truncated,
                    failed_paths_place,
                    // TREE_FIDELITY D9 (slice 3): every directory this session
                    // made, a parent made for a file among them — or would
                    // make, in a run that writes nothing.
                    directories_made: sink
                        .directories_made()
                        .saturating_add(directories_would_make),
                    // TREE_FIDELITY D3: nothing but the source's own root —
                    // and (D9, slice 4) nothing it did not carry either: a
                    // source holding only a FIFO is not empty.
                    source_empty: !named_beyond_root && not_carried.counts.is_empty(),
                    // TREE_FIDELITY D9 (slice 4): what the source did not
                    // carry, by kind, and a sample of it by name.
                    not_carried: not_carried.counts.to_wire(),
                    not_carried_named: not_carried.named().0,
                    not_carried_named_truncated: not_carried.named().1,
                    // TREE_FIDELITY D9 (slice 5): every link this session made
                    // — or would make, in a run that writes nothing.
                    links_made: sink.links_made().saturating_add(links_would_make),
                };
                // ph-1c: this end is the scorer and its score is now
                // final — signal terminal state before the send, whose
                // completion only the peer needs.
                if let Some(hook) = on_terminal_summary.as_ref() {
                    hook(&summary);
                }
                if let Some(trace) = &phase_trace {
                    trace.event("summary_send_begin", SessionPhaseFields::default());
                }
                // Contract v6 made the summary non-Copy (it carries the
                // capped failure list), so the frame takes a clone and
                // this end keeps its own copy for `DestinationOutcome`.
                transport
                    .send(frame(Frame::Summary(Box::new(summary.clone()))))
                    .await?;
                if let Some(trace) = &phase_trace {
                    trace.event("summary_sent", SessionPhaseFields::default());
                }
                Ok(DestinationOutcome {
                    summary,
                    needed_paths: std::mem::take(&mut needed_paths),
                    data_plane_streams,
                    files_repaired: attribute_repair.repaired.load(Ordering::Relaxed),
                    unseen_clash: attribute_repair.folds.as_ref().and_then(|folds| {
                        folds
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clash()
                    }),
                })
                })
                .await;
                return closed;
            }
            Some(Frame::Error(err)) => {
                return Err(eyre::Report::new(SessionFault::from_wire(err)));
            }
            other => {
                // Everything else is off-lane or off-phase here:
                // destination-lane frames echoed back (a ResizeAck or
                // BlockHashList the destination would never receive),
                // stray handshake frames, bare FileData/TarShardChunk
                // outside a record. Fail fast, no tolerant parsing.
                return Err(violation(format!(
                    "{} not valid on the destination's receive lane in this phase",
                    frame_name(&other)
                )));
            }
        }
    }
    }) => Some(result),
    };
    // cr-r49-3: the loop stopped where it waited because a worker failed;
    // the plane gives the failure (a worker that failed is collected at
    // once), and the source's own framed reason is preferred as
    // `prefer_peer_error` rules.
    let result = match raced {
        Some(result) => result,
        None => Err(match data_plane_recv.as_mut() {
            Some(plane) => {
                let failure = plane.failed().await;
                let window = if source_said_done {
                    std::time::Duration::ZERO
                } else {
                    receive_stall_limit
                };
                prefer_peer_error(transport, failure, window).await
            }
            None => eyre::Report::new(SessionFault::internal(
                "a data-plane worker failed after its plane had finished",
            )),
        }),
    };
    if in_stream_carrier {
        transport.count_stalls(None);
    }

    if result.is_err() {
        let data_plane_was_live = data_plane_recv.is_some();
        if let Some(run) = data_plane_recv.as_mut() {
            run.abort_and_join().await;
        }
        if data_plane_was_live {
            if let (Some(trace), Some(state)) = (&phase_trace, &resize_state) {
                trace.event(
                    "data_plane_aborted",
                    SessionPhaseFields {
                        live_streams: Some(state.live_streams as u32),
                        receiver_ceiling: Some(state.ceiling as u32),
                        peak_streams: Some(state.peak_streams as u32),
                        ..Default::default()
                    },
                );
            }
        }
    }
    result
}

/// The LOCAL carrier's twin of [`diff_chunk_and_send_needs`] (otp-11):
/// identical per-entry verdicts (the same [`destination_needs`] compare,
/// the same `granted` dedup, the same `needed_paths` record), but the
/// needed headers are planned into payloads and queued onto the
/// in-process apply pipeline instead of being granted to the source —
/// no frame is sent and nothing enters `outstanding`. Resume is
/// sink-level on the local carrier (`FsSinkConfig.resume`), so no need
/// is ever resume-flagged here.
#[allow(clippy::too_many_arguments)]
async fn diff_chunk_and_apply_local(
    local: &local::LocalApply,
    run: &mut Option<local::LocalApplyRun>,
    chunk: Vec<FileHeader>,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    compare_opts: &CompareOptions,
    granted: &mut HashSet<EntryName>,
    needed_paths: &mut Vec<String>,
    progress: Option<&RemoteTransferProgress>,
    repair: &Arc<AttributeRepair>,
    dir_stats: &Arc<dir_stat::DirStatCache>,
    // TREE_FIDELITY slice 3: what the chunk leaves to the session — its
    // failures, and the directories to make (`settle_chunk_rest`) — settled
    // here, off the session's own frame (tests/stack_budget.rs).
    failures: &mut crate::remote::transfer::SinkOutcome,
    directories_to_make: &mut ToMake,
) -> Result<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    // Scanned workload (post-filter, pre-diff) — the summary's
    // scanned_files/scanned_bytes, folded where every manifest entry
    // passes through. TREE_FIDELITY D9 (slice 3): a directory's entry is
    // no file; one below the source's root is counted as what it is. Slice
    // 5: nor is a link's.
    let directories = chunk
        .iter()
        .filter(|header| !crate::entry_kind::has_payload(header))
        .count();
    let below_root = chunk
        .iter()
        .filter(|header| {
            crate::entry_kind::is_directory(header)
                && !(header.relative_path.is_empty() && header.raw_relative_path.is_none())
        })
        .count();
    local
        .stats
        .scanned_files
        .fetch_add((chunk.len() - directories) as u64, Ordering::Relaxed);
    local
        .stats
        .scanned_dirs
        .fetch_add(below_root as u64, Ordering::Relaxed);
    local
        .stats
        .scanned_bytes
        .fetch_add(chunk.iter().map(|h| h.size).sum::<u64>(), Ordering::Relaxed);

    // ONE diff core, both carriers (review otp-11a F1): only the
    // dispatch differs — the wire twin grants these to the source,
    // this one plans and applies them in-process. The resume flag is
    // meaningless here (the local carrier's block phase is
    // sink-level).
    // ls-1: the compare span. Attribute repair happens INSIDE this call
    // (pfc-6 repairs in place at diff time), so its own measured total is
    // subtracted below rather than double-counted here — otherwise a
    // repair-heavy run would report the same nanoseconds twice.
    // cr-ls1-4: close the span BEFORE `?` propagates. A diff that fails
    // after substantial work would otherwise record COMPARE as zero, and a
    // truncated zero reads as "compare was fast" — the exact misattribution
    // this instrument exists to prevent, arriving through the error path
    // instead of the success path.
    // cr-ls1-5: COMPARE is the plain wall span of the diff, NOT the span
    // minus nested repair time. With checkers running concurrently, several
    // repairs overlap each other and the enclosing span, so their summed
    // durations can exceed the wall clock and a subtraction would saturate
    // COMPARE to a meaningless zero. ATTRIBUTE_REPAIR is therefore reported
    // as a COMPONENT of COMPARE rather than a sibling of it — the module
    // docs already warn that phases overlap and do not partition.
    let compare_started = local.phase_probe.is_enabled().then(Instant::now);
    let verdicts = diff_chunk_verdicts(
        chunk,
        dst_root,
        canonical_dst_root,
        compare_opts,
        repair,
        dir_stats,
        Some(&local.checker_pool),
    )
    .await;
    if let Some(started) = compare_started {
        local
            .phase_probe
            .record(LocalPhase::Compare, started.elapsed());
    }
    // dest-link-out-ends-run: the refused go back to the caller, which
    // fails each as itself.
    let mut diffed = verdicts?;
    let needed = std::mem::take(&mut diffed.needed);
    settle_chunk_rest(failures, directories_to_make, diffed.rest());

    let fresh: Vec<FileHeader> = needed
        .into_iter()
        .map(|(header, _)| header)
        .filter(|header| granted.insert(EntryName::of_header(header)))
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    for header in &fresh {
        needed_paths.push(header.relative_path.clone());
    }
    if let Some(p) = progress {
        p.report_manifest_batch(
            fresh.len(),
            fresh.iter().fold(0u64, |total, header| {
                total.saturating_add(
                    header
                        .size
                        .saturating_add(crate::windows_metadata::payload_bytes(header)),
                )
            }),
        );
    }
    // cr-ls1-4: same shape — record before `?`, so a planner that fails
    // slowly is reported as slow rather than as absent.
    let plan_started = local.phase_probe.is_enabled().then(Instant::now);
    let planned = local.plan_chunk(fresh).await;
    if let Some(started) = plan_started {
        local
            .phase_probe
            .record(LocalPhase::Plan, started.elapsed());
    }
    let payloads = planned?;
    for payload in payloads {
        // cr-ls1-1: this await is where a slow sink actually costs wall
        // time — the queue is bounded, so once the pipeline falls behind,
        // the diff loop blocks here rather than in COMPARE, PLAN or the
        // tail drain. Leaving it untimed meant the dominant cost on an SMB
        // destination belonged to no phase at all.
        let queue_started = local.phase_probe.is_enabled().then(Instant::now);
        let queued = match run.as_ref() {
            Some(r) => r.queue(payload).await.is_ok(),
            None => false,
        };
        if let Some(started) = queue_started {
            local
                .phase_probe
                .record(LocalPhase::ApplyBackpressure, started.elapsed());
        }
        if !queued {
            // The pipeline died mid-run: surface ITS error as the root
            // cause — a bare "stopped early" would hide the write
            // failure that killed it.
            if let Some(r) = run.take() {
                return Err(r
                    .finish()
                    .await
                    .err()
                    .unwrap_or_else(|| eyre::eyre!("local apply pipeline stopped early")));
            }
            return Err(eyre::eyre!("local apply pipeline stopped early"));
        }
    }
    Ok(())
}

/// Stat-and-compare one chunk of manifest entries on the blocking
/// pool (2+ syscalls per entry — same rationale as the daemon's
/// w4-4 chunked checks), then stream the resulting need batch, followed
/// by a `BlockHashList` for each resume-flagged entry in it (otp-7a).
#[allow(clippy::too_many_arguments)]
async fn diff_chunk_and_send_needs(
    transport: &mut FrameTransport,
    sink: &dyn TransferSink,
    chunk: Vec<FileHeader>,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    compare_opts: &CompareOptions,
    resume_enabled: bool,
    resume_block_size: usize,
    // Contract v7: the one ledger every grant enters (shared with the
    // data-plane receive). `grant` dedups — a path the source manifests
    // twice is granted at most once, and nothing is ever removed, so a
    // concurrent socket-side lookup can never re-open a grant
    // (fix-review F1 posture, kept).
    ledger: &need_ledger::SharedNeedLedger,
    needed_paths: &mut Vec<String>,
    // otp-10b-2: w6-1 denominator — each NeedBatch sent reports a
    // ManifestBatch (files this DESTINATION requested), mirroring what
    // the push SOURCE reports per NeedBatch received.
    progress: Option<&RemoteTransferProgress>,
    phase_trace: Option<&BoundSessionPhaseTrace>,
    need_batch_seq: &mut u64,
    repair: &Arc<AttributeRepair>,
    dir_stats: &Arc<dir_stat::DirStatCache>,
    // TRANSFER_RULINGS T3: the hashing of each resumed file whose source
    // may ask for its next window.
    resume_windows: &mut HashMap<EntryName, ResumeHasher>,
    // TREE_FIDELITY slice 3: as `diff_chunk_and_apply_local`'s.
    failures: &mut crate::remote::transfer::SinkOutcome,
    directories_to_make: &mut ToMake,
) -> Result<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    // ONE diff core, both carriers (review otp-11a F1); plan D2: a need
    // is resume-flagged only when the session negotiated resume AND a
    // non-empty dest partial exists to diff against.
    // Sequential on the wire carrier, deliberately and for now only.
    // The same latency argument applies to a remote destination, but a
    // daemon serves many sessions at once, which is precisely the
    // resource-sharing hazard cr-ls1-6 raised — so remote checkers need
    // their own measurement (concurrent sessions, not one) before they
    // get a pool. Recorded in the plan rather than silently defaulted.
    // dest-link-out-ends-run: the refused go back to the caller, which
    // fails each as itself.
    let mut diffed = diff_chunk_verdicts(
        chunk,
        dst_root,
        canonical_dst_root,
        compare_opts,
        repair,
        dir_stats,
        None,
    )
    .await?;
    let needed = std::mem::take(&mut diffed.needed);
    settle_chunk_rest(failures, directories_to_make, diffed.rest());
    let needed: Vec<(FileHeader, bool)> = needed
        .into_iter()
        .map(|(header, resume_eligible)| (header, resume_enabled && resume_eligible))
        .collect();

    // Grant into the shared ledger BEFORE the NeedBatch goes out (dedup
    // is the ledger's). The source can only send a payload after
    // receiving its need, so grant-before-send orders the data-plane
    // receive's lookup strictly after the grant exists. cr-r46-2: the
    // grant is a reservation; the need is owed only once the batch has
    // gone out (`needs_sent`, below).
    let fresh: Vec<(FileHeader, bool)> = {
        let mut ledger = ledger.lock().expect("need ledger lock poisoned");
        needed
            .into_iter()
            .filter(|(header, resume)| ledger.grant(header.clone(), *resume))
            .collect()
    };
    let entries: Vec<NeedEntry> = fresh
        .iter()
        .map(|(header, resume)| {
            needed_paths.push(header.relative_path.clone());
            NeedEntry {
                relative_path: header.relative_path.clone(),
                resume: *resume,
                // manifest-key-display-text: the need names its entry
                // exactly, its bytes where its name is not text.
                raw_relative_path: header.raw_relative_path.clone(),
            }
        })
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(p) = progress {
        p.report_manifest_batch(
            entries.len(),
            fresh.iter().fold(0u64, |total, (header, _)| {
                total.saturating_add(
                    header
                        .size
                        .saturating_add(crate::windows_metadata::payload_bytes(header)),
                )
            }),
        );
    }
    let batch = *need_batch_seq;
    let count = entries.len() as u64;
    if let Some(trace) = phase_trace {
        trace.event(
            "need_batch_send_begin",
            SessionPhaseFields {
                batch: Some(batch),
                count: Some(count),
                ..Default::default()
            },
        );
    }
    transport
        .send(frame(Frame::NeedBatch(NeedBatch { entries })))
        .await?;
    // cr-r46-2: asked for only now — the stall limit counts nothing the
    // source has not been asked for, and a send that failed returned
    // above with its needs still unowed. A need the source has already
    // answered on a socket while the send was finishing is left as the
    // ledger holds it.
    ledger
        .lock()
        .expect("need ledger lock poisoned")
        .needs_sent(
            fresh
                .iter()
                .filter(|(_, resume)| !*resume)
                .map(|(header, _)| header),
        );
    if let Some(trace) = phase_trace {
        trace.event(
            "need_batch_sent",
            SessionPhaseFields {
                batch: Some(batch),
                count: Some(count),
                ..Default::default()
            },
        );
    }
    *need_batch_seq += 1;
    // otp-7a: each resume-flagged grant's hash list follows its batch on
    // the same ordered lane — the source HOLDS the need until the list
    // arrives, and ordered delivery guarantees every list precedes this
    // end's eventual NeedComplete. TRANSFER_RULINGS T3: the first window
    // of it; the source asks for any other.
    for (header, resume) in &fresh {
        if !*resume {
            continue;
        }
        let window = resume_hash_first_window(
            dst_root,
            canonical_dst_root,
            &header.relative_path,
            header.raw_relative_path.as_deref(),
            wire_source_mode(header),
            resume_block_size,
            crate::copy::resume_first_window_blocks(resume_block_size),
        )
        .await?;
        // The resume grant was retained in the ledger with its
        // NeedBatch above (otp-7b ordering: the data-plane receive
        // validates arriving block records against it on another task,
        // and the source holds the need until this list arrives).
        send_resume_window(
            transport,
            sink,
            ledger,
            resume_windows,
            &EntryName::of_header(header),
            resume_block_size,
            window,
            false,
        )
        .await?;
    }
    Ok(())
}

/// TRANSFER_RULINGS T3: send one window of a resumed file's hashes, the
/// baseline they were made of told to the sink first (the hold takes the
/// last one told). Where what stands there has more, its hashing waits for
/// the source's word; where it has not — or the hashes no longer stand
/// (`withdrawn`: a later window found the file changed) — the exchange is
/// over, and D-2026-11-27-1: the need is asked for in full only now — the
/// source holds it while it compares.
#[allow(clippy::too_many_arguments)]
async fn send_resume_window(
    transport: &mut FrameTransport,
    sink: &dyn TransferSink,
    ledger: &need_ledger::SharedNeedLedger,
    resume_windows: &mut HashMap<EntryName, ResumeHasher>,
    name: &EntryName,
    block_size: usize,
    window: ResumeWindow,
    later: bool,
) -> Result<()> {
    let withdrawn = later && window.baseline.is_whole();
    sink.note_resume_baseline(name, window.baseline);
    let more = window.next.is_some();
    transport
        .send(frame(Frame::BlockHashes(BlockHashList {
            relative_path: name.text.clone(),
            block_size: block_size as u32,
            hashes: window.hashes,
            first_block: window.first_block,
            more,
            withdrawn,
            blocks_held: window.blocks_held,
            raw_relative_path: name.raw.clone(),
        })))
        .await?;
    match window.next {
        Some(hasher) => {
            resume_windows.insert(name.clone(), hasher);
        }
        None => ledger
            .lock()
            .expect("need ledger lock poisoned")
            .hashes_sent(name),
    }
    Ok(())
}

/// Stat-and-compare one manifest chunk on the blocking pool (2+
/// syscalls per entry — the daemon's w4-4 chunked-check rationale),
/// abortable when the session dies: under Checksum compare this chunk
/// hashes up to DEST_DIFF_CHUNK files (review otp-10b-1 F3), so the
/// guard's Drop flips the flag, the loop checks it per entry, and the
/// hasher per 64 KiB chunk. The ONE diff core for both carriers
/// (review otp-11a F1): `diff_chunk_and_send_needs` grants the result
/// to the source over the wire; `diff_chunk_and_apply_local` plans and
/// applies it in-process. Returns `(header, resume_eligible)` per
/// entry that must transfer.
/// Test seam (checker-dial-cheap-checks): hooks run as each entry is
/// compared, on the thread comparing it, each keyed by a destination root
/// the comparison's starts with — for a test to make a destination slow, as
/// one whose metadata calls are round trips is. Production never sets it.
#[cfg(test)]
pub(crate) static AS_EACH_ENTRY_IS_COMPARED: std::sync::Mutex<
    Vec<(PathBuf, Arc<dyn Fn() + Send + Sync>)>,
> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn as_each_entry_is_compared(dst_root: &Path) {
    let hooks: Vec<Arc<dyn Fn() + Send + Sync>> = AS_EACH_ENTRY_IS_COMPARED
        .lock()
        .map(|hooks| {
            hooks
                .iter()
                .filter(|(under, _)| dst_root.starts_with(under))
                .map(|(_, hook)| Arc::clone(hook))
                .collect()
        })
        .unwrap_or_default();
    for hook in hooks {
        hook();
    }
}

async fn diff_chunk_verdicts(
    chunk: Vec<FileHeader>,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    compare_opts: &CompareOptions,
    repair: &Arc<AttributeRepair>,
    // ls-5: the session's directory-sweep cache. Explicit for the same
    // reason `checker_pool` is — a call site that forgot it would silently
    // re-buy the per-file round trips this slice removed.
    dir_stats: &Arc<dir_stat::DirStatCache>,
    // `checker_pool: None` runs the diff sequentially. Explicit rather than
    // defaulted so a caller cannot acquire or lose concurrency by accident —
    // the defect this slice exists to fix was a silently single-threaded diff.
    checker_pool: Option<&CheckerPool>,
) -> Result<DiffedChunk> {
    let dst_root_owned = dst_root.to_path_buf();
    let canonical = canonical_dst_root.map(Path::to_path_buf);
    let opts = compare_opts.clone();
    let abort = Arc::new(AtomicBool::new(false));
    let _abort_guard = AbortFlagOnDrop(Arc::clone(&abort));
    // pfc-6: the in-place attribute repair is a filesystem write, so it
    // rides this blocking chunk with the stats and hashes — never the
    // async control loop.
    let repair = Arc::clone(repair);
    let dir_stats = Arc::clone(dir_stats);
    // The per-file diff runs on the session's DEDICATED checker pool
    // (`--checkers`). This work is latency-bound — round trips to the
    // destination — so concurrency is the lever, the same one
    // `rclone --checkers` exposes.
    //
    // The three hazards r3 found in the first attempt are addressed here
    // rather than avoided:
    //
    // - cr-ls1-6: the pool is per-session and dedicated. Blocking destination
    //   I/O never touches rayon's global pool, which the tar-shard apply path
    //   and concurrent daemon sessions use, so a slow destination cannot
    //   stall unrelated transfers.
    // - cr-ls1-7a: errors are selected DETERMINISTICALLY. Results are
    //   collected positionally and the earliest failing index wins, so which
    //   error surfaces does not depend on thread scheduling.
    // - cr-ls1-7b: a chunk containing two headers for the same destination
    //   path falls back to sequential, because `destination_needs` can repair
    //   attributes in place and two concurrent repairs of one file is a
    //   write race. Duplicates are deduplicated downstream, not here, so this
    //   function cannot assume they are absent.
    let pool = checker_pool.cloned();
    tokio::task::spawn_blocking(move || -> Result<DiffedChunk> {
        use rayon::prelude::*;

        /// One entry's diff.
        enum Checked {
            Skip,
            Need(FileHeader, bool),
            /// dest-link-out-ends-run: refused as itself.
            Refused(Box<(FileHeader, EntryRefused)>),
            /// TREE_FIDELITY D2: a directory to make.
            Make(FileHeader),
            /// TREE_FIDELITY D5 (slice 5): a link to make, with what it
            /// replaces (D7).
            MakeLink(crate::link::LinkToMake),
            /// TREE_FIDELITY D7: a directory (slice 5: or a link) where
            /// something else stands.
            InTheWay(FileHeader, InTheWay),
        }

        let check = |header: &FileHeader| -> Result<Checked> {
            if abort.load(Ordering::Acquire) {
                eyre::bail!("destination diff aborted: session ended");
            }
            #[cfg(test)]
            as_each_entry_is_compared(&dst_root_owned);
            match destination_needs(
                header,
                &dst_root_owned,
                canonical.as_deref(),
                &opts,
                &abort,
                &repair,
                &dir_stats,
            ) {
                Ok(NeedVerdict::Skip) => Ok(Checked::Skip),
                Ok(NeedVerdict::Transfer { resume_eligible }) => {
                    Ok(Checked::Need(header.clone(), resume_eligible))
                }
                Ok(NeedVerdict::MakeDirectory) => Ok(Checked::Make(header.clone())),
                Ok(NeedVerdict::MakeLink(replacing)) => {
                    Ok(Checked::MakeLink(crate::link::LinkToMake {
                        header: header.clone(),
                        replacing,
                    }))
                }
                Ok(NeedVerdict::InTheWay(stands)) => Ok(Checked::InTheWay(header.clone(), stands)),
                // cr-r50-4: not asked for; the session records it a failure.
                Ok(NeedVerdict::Uncomparable(kind)) => {
                    repair
                        .uncompared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((
                            header.relative_path.clone(),
                            header.raw_relative_path.clone(),
                            kind,
                        ));
                    Ok(Checked::Skip)
                }
                // The entry's own refusal, told by its type: it fails, the
                // chunk goes on. Every other error is the session's.
                Err(error) => match error.downcast::<EntryRefused>() {
                    Ok(refused) => Ok(Checked::Refused(Box::new((header.clone(), refused)))),
                    Err(error) => Err(error),
                },
            }
        };

        // cr-ls1-7b: same destination path twice in one chunk ⇒ sequential.
        let mut seen: HashSet<&[u8]> = HashSet::with_capacity(chunk.len());
        let has_duplicate_paths = chunk
            .iter()
            .any(|header| !seen.insert(crate::entry_name::exact_of_header(header)));

        let started = std::time::Instant::now();
        let results: Vec<Result<Checked>> = match &pool {
            Some(pool) if !has_duplicate_paths => {
                // Live concurrency comes from the controller, which learns it
                // from the destination's own measured throughput. Bounded by
                // LANES rather than by pool size: rayon pools have a fixed
                // thread count, so the pool is built at the ceiling, and the
                // chunk is cut into at most `limit` contiguous lanes, each
                // checked in order by one thread — at most `limit` checks at
                // once, as before. checker-dial-cheap-checks: in ONE dispatch
                // onto the pool for the chunk. A dispatch for each `limit`
                // checks, ~31 µs each, outweighed checks the containment
                // cache made ~2 µs, and the dial read that overhead as the
                // destination's.
                let lanes = pool.limit().clamp(1, chunk.len().max(1));
                let per_lane = chunk.len().div_ceil(lanes).max(1);
                let checked: Vec<Vec<Result<Checked>>> = pool.install(|| {
                    chunk
                        .par_chunks(per_lane)
                        .map(|lane| lane.iter().map(&check).collect())
                        .collect()
                });
                checked.into_iter().flatten().collect()
            }
            _ => chunk.iter().map(&check).collect(),
        };
        if let Some(pool) = &pool {
            pool.observe(chunk.len(), started.elapsed());
        }

        // cr-ls1-7a: positional collection, earliest failure wins.
        let mut diffed = DiffedChunk::default();
        for result in results {
            match result {
                Ok(Checked::Need(header, resume)) => diffed.needed.push((header, resume)),
                Ok(Checked::Skip) => {}
                Ok(Checked::Refused(refused)) => diffed.refused.push(*refused),
                Ok(Checked::Make(header)) => diffed.directories.push(header),
                Ok(Checked::MakeLink(link)) => diffed.links.push(link),
                Ok(Checked::InTheWay(header, stands)) => diffed.in_the_way.push((header, stands)),
                Err(error) => return Err(error),
            }
        }
        Ok(diffed)
    })
    .await
    .map_err(|err| eyre::eyre!("destination diff task panicked: {err}"))?
}

/// The destination diff's per-entry verdict (otp-7a widened it from a
/// bool): does this entry transfer, and if so is it eligible for the
/// resume block phase — plan D2: the file exists at the dest as a
/// non-empty regular file (so there is a partial to hash) AND the
/// compare says it must transfer. Absent/empty/non-file targets are
/// plain full transfers. Session gating (ResumeSettings.enabled) is the
/// caller's, not this verdict's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NeedVerdict {
    Skip,
    Transfer {
        resume_eligible: bool,
    },
    /// cr-r50-4: the one comparison could not compare the entry with what
    /// stands at its destination — neither needed nor skipped as up to
    /// date, but failed as itself.
    Uncomparable(crate::manifest::Uncomparable),
    /// TREE_FIDELITY D2 (slice 3): a directory's entry, nothing at its name:
    /// the destination makes it (never asked of the source — a directory
    /// has no payload).
    MakeDirectory,
    /// TREE_FIDELITY D5 (slice 5): a link's entry, nothing at its name — or
    /// (D7) what the link replaces there: the destination makes it once every
    /// payload has landed (never asked of the source — a link has no
    /// payload).
    MakeLink(Option<crate::link::Replaced>),
    /// TREE_FIDELITY D7 (slice 3): a directory's entry where something that
    /// is no directory stands — slice 5: or a link's where something stands
    /// that is not that link: that entry fails, said, and what stands there
    /// is not replaced.
    InTheWay(InTheWay),
}

/// TREE_FIDELITY D7 (slice 3): what stands where the source has a
/// directory, when it is no directory — slice 5: or where it has a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InTheWay {
    /// A regular file (or, for a directory's entry, a link to one).
    File,
    /// A directory (where the source has a link).
    Directory,
    /// A link that holds another target (where the source has a link).
    OtherLink,
    /// Something that is neither a file nor a directory.
    Other,
}

impl InTheWay {
    /// What is said of a directory's entry — for people; the kind is the
    /// failure's.
    fn reason(self) -> &'static str {
        match self {
            Self::File => {
                "the directory is not made: a file stands where the source has a directory, \
                 and is not replaced"
            }
            Self::Directory | Self::OtherLink | Self::Other => {
                "the directory is not made: something that is not a directory stands where the \
                 source has one, and is not replaced"
            }
        }
    }

    /// TREE_FIDELITY D7 (slice 5): what is said of a link's entry — for
    /// people; the kind is the failure's.
    fn reason_for_a_link(self) -> &'static str {
        match self {
            Self::File => {
                "the link is not made: a file stands where the source has a link, and is not \
                 replaced"
            }
            Self::Directory => {
                "the link is not made: a directory stands where the source has a link, and is \
                 not replaced"
            }
            Self::OtherLink => {
                "the link is not made: a link that holds another target stands at its name, \
                 and is not replaced"
            }
            Self::Other => {
                "the link is not made: something that is neither a file nor a directory stands \
                 at its name, and is not replaced"
            }
        }
    }
}

/// TREE_FIDELITY D2, D5 (slices 3, 5): what the diff found to make — the
/// directories, made once the source's whole manifest is in, and the links,
/// made once every payload has landed.
#[derive(Debug, Default)]
struct ToMake {
    directories: Vec<FileHeader>,
    links: Vec<crate::link::LinkToMake>,
}

/// dest-link-out-ends-run: a manifest entry the destination refuses at its
/// diff for what it holds at the entry's place — a link there, or above,
/// that leads out of the destination, or a part of the path that cannot be
/// looked up. Carried as this type from [`destination_needs`] to the diff's
/// collection, which fails the entry as itself (one more contained
/// failure) and goes on; it used to end the whole session as a
/// `PROTOCOL_VIOLATION`, and the files after it were never copied.
#[derive(Debug)]
struct EntryRefused {
    /// The check's refusal, with its kind.
    uncontained: crate::path_safety::Uncontained,
    /// What the operator is told.
    reason: String,
}

impl std::fmt::Display for EntryRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for EntryRefused {}

/// One chunk's diff: the entries that must transfer (with their resume
/// eligibility), and the entries refused as themselves ([`EntryRefused`]),
/// each with its header, in the order of the chunk. TREE_FIDELITY D2, D7
/// (slice 3): and the directories the destination is to make, and those
/// where something else stands.
#[derive(Debug, Default)]
struct DiffedChunk {
    needed: Vec<(FileHeader, bool)>,
    refused: Vec<(FileHeader, EntryRefused)>,
    directories: Vec<FileHeader>,
    /// TREE_FIDELITY D5 (slice 5): the links to make.
    links: Vec<crate::link::LinkToMake>,
    in_the_way: Vec<(FileHeader, InTheWay)>,
}

/// What a chunk's diff leaves to the session once its needs are handed on:
/// the refused entries, and (TREE_FIDELITY D2, D7) the directories to make
/// and those where something else stands — (slice 5) and the links to make.
#[derive(Debug, Default)]
struct ChunkRest {
    refused: Vec<(FileHeader, EntryRefused)>,
    directories: Vec<FileHeader>,
    links: Vec<crate::link::LinkToMake>,
    in_the_way: Vec<(FileHeader, InTheWay)>,
}

impl DiffedChunk {
    fn rest(self) -> ChunkRest {
        ChunkRest {
            refused: self.refused,
            directories: self.directories,
            links: self.links,
            in_the_way: self.in_the_way,
        }
    }
}

/// TREE_FIDELITY D2, D5 (slice 3): make the directories the diff found
/// nothing at, through the session's sink — each failure the session's,
/// recorded with the rest. Boxed where it is awaited, so that what it holds
/// stays off the session's own frame (tests/stack_budget.rs).
async fn make_carried_directories(
    sink: &dyn TransferSink,
    directories: Vec<FileHeader>,
    failures: &mut crate::remote::transfer::SinkOutcome,
) -> Result<()> {
    if directories.is_empty() {
        return Ok(());
    }
    let made = sink.make_directories(directories).await?;
    failures.merge_failures(&made);
    Ok(())
}

/// TREE_FIDELITY D5 (slice 5): make the links the diff found nothing at,
/// through the session's sink — each failure the session's, recorded with
/// the rest. Boxed where it is awaited (tests/stack_budget.rs).
async fn make_carried_links(
    sink: &dyn TransferSink,
    links: Vec<crate::link::LinkToMake>,
    failures: &mut crate::remote::transfer::SinkOutcome,
) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let made = sink.make_links(links).await?;
    failures.merge_failures(&made);
    Ok(())
}

/// What a chunk's diff left to the session: each refused entry failed as
/// itself ([`record_refused_entries`]); TREE_FIDELITY D7 (slice 3) each
/// directory where something else stands failed, said as a directory, and
/// what stands there left — slice 5: each link so, said as a link; and each
/// directory to be made kept for the making, which waits for the source's
/// whole manifest — as a payload of a mirror or a move does — so that a
/// session refused there has made nothing; and each link to be made, which
/// waits for every payload.
fn settle_chunk_rest(
    failures: &mut crate::remote::transfer::SinkOutcome,
    to_make: &mut ToMake,
    rest: ChunkRest,
) {
    record_refused_entries(failures, rest.refused);
    for (header, stands) in rest.in_the_way {
        if crate::entry_kind::is_link(&header) {
            failures.record_link_failure(
                EntryName::of_header(&header),
                crate::generated::LinkFailure::None,
                stands.reason_for_a_link(),
            );
        } else {
            failures.record_directory_failure(EntryName::of_header(&header), stands.reason());
        }
    }
    to_make.directories.extend(rest.directories);
    to_make.links.extend(rest.links);
}

/// dest-link-out-ends-run: each entry the diff refused, failed as itself —
/// by its exact name, its bytes where it has them — with what stands in
/// its way. Nothing was granted for it, so nothing is written there or
/// through it; a mirror keeps what stands at its place (the entry is in
/// the source's set, and its failure shields it). TREE_FIDELITY D7
/// (slice 3): a directory's entry fails as a directory's, so that a retry
/// asks for the directory again.
fn record_refused_entries(
    failures: &mut crate::remote::transfer::SinkOutcome,
    refused: Vec<(FileHeader, EntryRefused)>,
) {
    for (header, refusal) in refused {
        log::debug!(
            "entry refused at the diff ({:?}): {}",
            refusal.uncontained.kind,
            refusal.uncontained
        );
        if crate::entry_kind::is_directory(&header) {
            failures.record_directory_failure(EntryName::of_header(&header), refusal.reason);
            continue;
        }
        // TREE_FIDELITY D5 (slice 5): and a link's as a link's.
        if crate::entry_kind::is_link(&header) {
            failures.record_link_failure(
                EntryName::of_header(&header),
                crate::generated::LinkFailure::None,
                refusal.reason,
            );
            continue;
        }
        failures.record_known_failure(
            header.relative_path,
            header.raw_relative_path,
            refusal.reason,
        );
    }
}

/// The compare's verdict BEFORE the destination's in-place attribute
/// repair is attempted (pfc-6). `RepairAttributes` is not an action the
/// need list can carry: [`destination_needs`] resolves it against the
/// filesystem into `Skip` (the repair converged — no payload, no need
/// entry) or `Transfer` (the repair failed — the file re-copies exactly
/// as it did before pfc-6), so nothing downstream sees this variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffVerdict {
    Settled(NeedVerdict),
    RepairAttributes { resume_eligible: bool },
}

/// Destination-side attribute-repair state for one session's diff
/// (pfc-6). `enabled` is false exactly when this destination writes
/// nothing (`--dry-run`, `--null`): a diff-time repair would otherwise be
/// the ONE mutation those runs perform. The counter is destination-local
/// — the wire `TransferSummary` is deliberately not extended for it, so a
/// remote session repairs without an initiator-visible count.
#[derive(Debug)]
struct AttributeRepair {
    enabled: bool,
    repaired: AtomicU64,
    /// cr-ecm12-2, cr-ecm13-1: this session's list is of paths at which
    /// the run left its own incomplete copy (`FilterSpec.files_from_left`).
    /// Under `ignore_existing` a file at such a path is kept like any
    /// other — and, unlike any other, reported.
    left_listed: bool,
    /// The entries of such a list at whose path a file stood and was kept
    /// — failures of this session, recorded with the rest when it ends.
    kept: std::sync::Mutex<Vec<(String, Option<Vec<u8>>)>>,
    /// cr-r50-4: the entries the one comparison could not compare with
    /// what stands at their destination (a time it needs could not be
    /// read), by their exact names and why — failures of this session,
    /// recorded with the rest when it ends.
    uncompared: std::sync::Mutex<Vec<(String, Option<Vec<u8>>, crate::manifest::Uncomparable)>>,
    /// ls-1: repairs run inside the diff, so their cost is timed here and
    /// subtracted from the enclosing compare span rather than being folded
    /// into it. The field check's 5445 repairs are the reason this is a
    /// phase of its own.
    phase_probe: LocalPhaseProbe,
    /// TRANSFER_RULINGS T2: the run's claims on its destination's files —
    /// the same the writers claim through — made here for each file the
    /// diff vouches for without writing it.
    claims: Arc<crate::claims::DestinationClaims>,
    /// The clashes the diff met: failures of this session, recorded with
    /// the rest when it ends.
    clashes: std::sync::Mutex<Vec<crate::claims::SameFile>>,
    /// TREE_FIDELITY D8 (slice 5): and the clashes it met of links' entries,
    /// said as links'.
    link_clashes: std::sync::Mutex<Vec<crate::claims::SameFile>>,
    /// TRANSFER_RULINGS T2 (a later retry): what the run this session's run
    /// retries left of each entry's place (`FilterSpec.retry_places`), when
    /// it is such a retry. The diff holds each listed entry to it.
    retry_places: Option<Arc<crate::claims::RetryPlaces>>,
    /// The entries the diff did not write because what stands at their
    /// place is not shown to be their own — failures of this session,
    /// recorded with the rest when it ends.
    refused: std::sync::Mutex<Vec<crate::claims::PlaceRefused>>,
    /// TRANSFER_RULINGS T2 (a dry run): in a dry run only, the names it would
    /// make where nothing stands ([`UnseenClash`]).
    folds: Option<std::sync::Mutex<UnseenFolds>>,
    /// diff-resolve-uncached: the containment cache the comparison resolves
    /// each entry's place through — the writers' own
    /// ([`TransferSink::containment`]), so the comparison and the writers
    /// hold one belief about the destination, proven once. `None`: each
    /// place is walked alone ([`crate::path_safety::safe_join_contained_named`]).
    containment: Option<Arc<crate::path_safety::ContainedPathCache>>,
}

/// ls-5: resolve one destination target — `(size, mtime)` when a regular
/// file is present, plus the Windows attribute DWORD — through the
/// session's directory-sweep cache, with the per-file stat as the
/// AUTHORITATIVE fallback for everything the sweep cannot judge exactly
/// (symlinks and reparse points, case-folded near-miss names, unsweepable
/// directories). The two paths share `wire_metadata::mtime_seconds` — the
/// one conversion of a time (TRANSFER_RULINGS T1), `None` where the time
/// cannot be read — so the only difference between them is round trips,
/// never the verdict.
///
/// cr-ecm14-2: the third answer, asked for with `ask_link`, is whether
/// the entry ITSELF is a symbolic link. The stat looks through a link, so
/// one that points to nothing reads as nothing there — and a write to
/// that path goes through it. Only a session that keeps what exists
/// (`ignore_existing`) asks, and only of an entry the sweep could not
/// judge: one more look at a link, none at anything else.
fn resolve_destination_target(
    dst: &Path,
    dir_stats: &dir_stat::DirStatCache,
    repair: &AttributeRepair,
    ask_link: bool,
) -> (
    Option<(u64, Option<i64>)>,
    Option<u32>,
    bool,
    Option<crate::claims::FileIdentity>,
) {
    use dir_stat::{DirStatLookup, SweptEntry};
    let looked = match (dst.parent(), dst.file_name()) {
        (Some(dir), Some(name)) => dir_stats.lookup(dir, name, &repair.phase_probe),
        // A destination path with no parent/name split (a bare root) has
        // no directory to sweep; only the stat can speak to it.
        _ => DirStatLookup::Fallback,
    };
    match looked {
        DirStatLookup::Entry(SweptEntry::File {
            size,
            mtime,
            attributes,
            identity,
        }) => (Some((size, Some(mtime))), attributes, false, identity),
        // Absent — or present as a directory/other, which a file write
        // must replace: both diff as "target does not have it" (matches
        // the push daemon's file_requires_upload).
        DirStatLookup::Entry(SweptEntry::NonFile | SweptEntry::Directory)
        | DirStatLookup::Absent => (None, None, false, None),
        DirStatLookup::Entry(SweptEntry::NeedsStat) | DirStatLookup::Fallback => {
            let link = ask_link
                && std::fs::symlink_metadata(dst).is_ok_and(|entry| entry.file_type().is_symlink());
            let stat_result = std::fs::metadata(dst);
            // ls-1: on Windows the stat ALREADY carries the attribute
            // DWORD, so capture it here and let the metadata verdict reuse
            // it instead of spending a second destination round trip on
            // `GetFileAttributesW`.
            #[cfg(windows)]
            let stat_attributes = {
                use std::os::windows::fs::MetadataExt;
                stat_result
                    .as_ref()
                    .ok()
                    .filter(|meta| meta.is_file())
                    .map(|meta| meta.file_attributes())
            };
            #[cfg(not(windows))]
            let stat_attributes: Option<u32> = None;
            // TRANSFER_RULINGS T2: and which file the name leads to, from
            // the same stat — through a link too.
            let (target, identity) = match stat_result {
                Ok(meta) if meta.is_file() => (
                    Some((
                        meta.len(),
                        crate::wire_metadata::mtime_seconds_at(dst, &meta),
                    )),
                    crate::claims::identity_of(&meta),
                ),
                _ => (None, None),
            };
            (target, stat_attributes, link, identity)
        }
    }
}

/// Does the destination need this manifest entry? Resolves its own file
/// (directory-sweep cache first, per-file stat as the authoritative
/// fallback — ls-5) and delegates the verdict to
/// `manifest::header_transfer_status` — the one mode-aware compare owner —
/// fed from a live resolution instead of a materialized target manifest.
fn destination_needs(
    header: &FileHeader,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    opts: &CompareOptions,
    abort: &AtomicBool,
    repair: &AttributeRepair,
    dir_stats: &dir_stat::DirStatCache,
) -> Result<NeedVerdict> {
    // TREE_FIDELITY D5, D6 (slice 5): a link's entry is compared by what
    // stands at its own name, never followed — only the directory that holds
    // it is resolved within the destination.
    if crate::entry_kind::is_link(header) {
        return link_needs(
            header,
            dst_root,
            canonical_dst_root,
            opts.ignore_existing,
            repair,
            dir_stats,
        );
    }
    // Contract v7 (D-F): a non-UTF-8 name is compared at its raw-byte
    // path, the only place its destination copy can exist.
    let raw = header.raw_relative_path.as_deref();
    let dst = resolve_entry_place(
        &header.relative_path,
        &header.relative_path,
        raw,
        dst_root,
        canonical_dst_root,
        repair,
    )?;

    // TREE_FIDELITY D2, D7 (slice 3): a directory's entry is compared by
    // what stands at its name alone.
    if crate::entry_kind::is_directory(header) {
        let root = header.relative_path.is_empty() && header.raw_relative_path.is_none();
        return Ok(directory_needs(&dst, root, dir_stats, repair));
    }

    // Strict cross-platform preservation is decided before any NeedBatch or
    // BlockHashList can be emitted. A resume-capable partial must never be
    // touched and then rejected later by the sink.
    crate::windows_metadata::validate_destination_support(header.windows_metadata.as_ref())?;

    // ls-1 sub-attribution: on a converged tree resolving the target and
    // the metadata read below are the ONLY destination I/O the diff
    // performs, and step (0) put ~100% of the wall clock in COMPARE.
    // ls-5: the resolution now answers from the directory-sweep cache
    // where the sweep's answer is exact, and drops to the per-file stat
    // — which REMAINS authoritative — everywhere it is not. The
    // COMPARE_STAT span covers the whole resolution either way, so the
    // ls-1 numbers stay comparable; COMPARE_SWEEP appears inside it as a
    // component on the sweeping thread.
    let stat_span = repair.phase_probe.is_enabled().then(Instant::now);
    let (target, stat_attributes, link_stands, identity) =
        resolve_destination_target(&dst, dir_stats, repair, opts.ignore_existing);
    if let Some(started) = stat_span {
        repair
            .phase_probe
            .record(LocalPhase::CompareStat, started.elapsed());
    }
    // cr-ecm13-1: `ignore_existing` keeps every file that is there, and
    // that is the whole of it. A path at which a failed write of this run
    // left its own incomplete copy (a retry lists those,
    // `files_from_left`) was retried with the option off, and replaced
    // whatever stood there by then; then by a mark on the copy
    // (cr-ecm12-2), which a file put in its place could carry too. What
    // stands at such a path is now never written over: it is kept — and
    // reported, for the run did not copy this path, and cannot say that
    // what stands there is the file. A path where nothing stands is
    // copied to, as any other.
    if target.is_some() && opts.ignore_existing && repair.left_listed {
        repair
            .kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                header.relative_path.clone(),
                header.raw_relative_path.clone(),
            ));
        return Ok(NeedVerdict::Skip);
    }
    // cr-ecm14-2: and a LINK standing at the path is something that
    // exists, whatever it points to — to a file (the block above, and the
    // compare below, have it), to a directory, or to nothing. Looked
    // through, a link to nothing read as an empty place, and the write
    // went through it and made what it names. Under `ignore_existing` it
    // is kept, as a file is; where the run left its own incomplete copy
    // it is reported too, as a file is.
    if link_stands && target.is_none() && opts.ignore_existing {
        if repair.left_listed {
            repair
                .kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    header.relative_path.clone(),
                    header.raw_relative_path.clone(),
                ));
        }
        return Ok(NeedVerdict::Skip);
    }
    // otp-10b-1: a Checksum session hashes the local candidate so a
    // content-equal file SKIPS regardless of mtime (the old pull's
    // `--checksum` behavior, now role-agnostic). Only the same-size
    // case needs the hash — a size mismatch is already Modified — and
    // a hash failure degrades to the empty checksum, whose
    // `compare_file` arm conservatively transfers. This runs inside
    // the diff's blocking-pool chunk (same rationale as the resume
    // block hashing), so the hash never blocks the async loop; the
    // abort flag bounds it when the session dies (review F3).
    let target_hash: Vec<u8> = match target {
        Some((size, _)) if crate::manifest::needs_checksums(header.size, size, opts.mode) => {
            match hash_file_abortable(&dst, abort) {
                Ok(hash) => hash,
                Err(_) if abort.load(Ordering::Acquire) => {
                    eyre::bail!("destination diff aborted: session ended")
                }
                Err(_) => Vec::new(),
            }
        }
        _ => Vec::new(),
    };
    // TRANSFER_RULINGS T1: the one comparison — up to date only at the
    // source's size and second; a newer destination is copied like any
    // other. cr-r50-4: and one of the source's size whose time cannot be
    // read cannot be compared: that entry's own failure, not copied (it was
    // copied over), recorded when the session ends.
    let status = match header_transfer_status(
        header,
        target.map(|(size, mtime_seconds)| FileFacts {
            size,
            mtime_seconds,
            checksum: target_hash.as_slice(),
        }),
        opts,
    ) {
        Ok(status) => status,
        Err(kind) => return Ok(NeedVerdict::Uncomparable(kind)),
    };
    let metadata = match status {
        FileStatus::Unchanged => {
            // Reached for EVERY file on a converged tree, which is the
            // owner's case: size and mtime match, so the only remaining
            // question is metadata. ls-1 answered the attribute half from
            // the stat we already did; ls-6 (D-2026-08-01-4) deletes the
            // named-stream interrogation from the default compare — the
            // attribute-only judge touches nothing, so a converged file
            // now costs the diff ZERO destination round trips beyond its
            // share of the directory sweep. Only `--checksum` still takes
            // the exhaustive per-file verdict.
            let span = repair.phase_probe.is_enabled().then(Instant::now);
            let verdict = match opts.mode {
                CompareMode::Checksum => crate::windows_metadata::destination_verdict_using(
                    &dst,
                    header.windows_metadata.as_ref(),
                    stat_attributes,
                ),
                _ => crate::windows_metadata::destination_attribute_verdict(
                    &dst,
                    header.windows_metadata.as_ref(),
                    stat_attributes,
                ),
            };
            if let Some(started) = span {
                repair
                    .phase_probe
                    .record(LocalPhase::CompareMetadata, started.elapsed());
            }
            verdict?
        }
        _ => DestinationMetadataVerdict::Converged,
    };
    let settled = finalize_need_verdict(status, target.map(|(size, _)| size), metadata);
    // TRANSFER_RULINGS T2 (a later retry): an entry a retry sends again is
    // held to what the run it retries found at its place — whatever the
    // comparison says, for a file vouched for unwritten is accounted to this
    // name as surely as one written. A place another name's file held is
    // not touched while anything stands there; one that was empty, or of
    // which nothing is known, is made only where nothing stands; one that
    // held the entry's own file is written only while that file is there.
    // In doubt, the entry stays failed. Its writer is held to the rule found
    // here, and looks again as it opens (`Claimer::claim_found`).
    if let Some(places) = repair.retry_places.as_deref() {
        let name = crate::claims::EntryName::of(
            &header.relative_path,
            header.raw_relative_path.as_deref(),
        );
        let fact = places.get(&name);
        let stands = fact.is_some()
            && (target.is_some() || link_stands || std::fs::symlink_metadata(&dst).is_ok());
        // Under `--ignore-existing` what stands there is kept and never
        // written, and a retry passes over it as any run does (cr-ecm13-1) —
        // unless the run found another name's file there: then it is that
        // clash, not a file passed over.
        let passed_over = opts.ignore_existing
            && stands
            && !matches!(fact, Some(Some(crate::claims::Place::OtherName(_))));
        if let Some(fact) = fact.filter(|_| !passed_over) {
            let holder = identity.and_then(|identity| repair.claims.holder(identity));
            match crate::claims::place_verdict(&name, fact, stands, identity, holder.as_ref()) {
                crate::claims::PlaceVerdict::Rule(rule) => repair.claims.set_rule(&name, rule),
                crate::claims::PlaceVerdict::Clash(clash) => {
                    repair
                        .clashes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(clash);
                    return Ok(NeedVerdict::Skip);
                }
                crate::claims::PlaceVerdict::Refused(refused) => {
                    repair
                        .refused
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(refused);
                    return Ok(NeedVerdict::Skip);
                }
            }
        }
    }
    // TRANSFER_RULINGS T2: a file the diff vouches for without writing it —
    // accepted as up to date, passed over by `--ignore-existing`, or about to
    // have its attributes put right — is claimed here, under this entry's
    // exact name, from the look just made (no call of its own). A run that
    // writes nothing claims by looking what it would write, too. One this
    // run will write is claimed by its writer, as it is opened; here it is
    // only asked whether another name holds it already, so that no byte is
    // sent for a write that would meet the clash. A second name is not
    // written and not counted delivered: the clash is this entry's failure.
    if target.is_some() {
        let name = crate::claims::EntryName::of(
            &header.relative_path,
            header.raw_relative_path.as_deref(),
        );
        let vouched_unwritten = match settled {
            DiffVerdict::Settled(NeedVerdict::Skip) | DiffVerdict::RepairAttributes { .. } => true,
            DiffVerdict::Settled(NeedVerdict::Transfer { .. }) => !repair.enabled,
            // cr-r50-4: an entry the comparison could not compare is not
            // claimed — it fails as itself (returned above, before this).
            DiffVerdict::Settled(NeedVerdict::Uncomparable(kind)) => {
                return Ok(NeedVerdict::Uncomparable(kind))
            }
            // A file's comparison gives neither: those are a directory's
            // (`directory_needs`, returned before this).
            DiffVerdict::Settled(
                verdict @ (NeedVerdict::MakeDirectory
                | NeedVerdict::MakeLink(_)
                | NeedVerdict::InTheWay(_)),
            ) => return Ok(verdict),
        };
        let claimed = if vouched_unwritten {
            repair.claims.claim(identity, &name)
        } else {
            repair.claims.check(identity, &name)
        };
        if let Err(clash) = claimed {
            repair
                .clashes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(clash);
            return Ok(NeedVerdict::Skip);
        }
    }
    let verdict = match settled {
        DiffVerdict::Settled(verdict) => verdict,
        // A destination that writes nothing must not repair either; it
        // still PLANS the file, so a dry run's would-copy count is exactly
        // what it reported before pfc-6.
        DiffVerdict::RepairAttributes { resume_eligible } if !repair.enabled => {
            NeedVerdict::Transfer { resume_eligible }
        }
        DiffVerdict::RepairAttributes { resume_eligible } => {
            resolve_attribute_repair(&dst, resume_eligible, &repair.repaired, || {
                repair.phase_probe.measure(LocalPhase::AttributeRepair, || {
                    crate::windows_metadata::repair_attributes(
                        &dst,
                        header.windows_metadata.as_ref(),
                    )
                })
            })
        }
    };
    // cr-ls5-2: the ONE place both carriers settle a need, so the ONE place
    // the sweep cache learns this session is about to write — every later
    // absence answer now costs an authoritative stat instead of trusting a
    // pre-write listing. Announced unconditionally: a Transfer verdict is the
    // write's only warning, and a destination that plans without writing
    // (`--dry-run`) pays nothing but the round trips it made before ls-5
    // anyway. cr-ls5-3: `dst` is deliberately not passed — the degradation is
    // session-global because a per-directory key matches a SPELLING, and
    // Windows reaches one directory through several of them.
    if matches!(verdict, NeedVerdict::Transfer { .. }) {
        dir_stats.mark_write_pending();
        // TRANSFER_RULINGS T2 (a dry run): a name it would make where
        // nothing stands — two that differ only in case could be one file
        // there, which only a run can find.
        if let (Some(folds), None) = (&repair.folds, target) {
            folds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .note(crate::claims::EntryName::of(
                    &header.relative_path,
                    header.raw_relative_path.as_deref(),
                ));
        }
    }
    Ok(verdict)
}

/// TREE_FIDELITY D2, D7 (slice 3): what the destination does with a
/// directory's entry, by what stands at `dst` (resolved within the
/// destination as every entry is): a directory there — or a link to one
/// within the destination, accepted as today's parents are (D8) — is up to
/// date; nothing there, it is to be made; anything else stands in the way.
/// The directory sweep answers where it can; a link, and anything it
/// cannot judge, is looked at through ([`std::fs::metadata`]).
///
/// The destination's root itself (`root`) is looked at by its own path: the
/// directory that holds it is no part of the destination, and is not listed.
fn directory_needs(
    dst: &Path,
    root: bool,
    dir_stats: &dir_stat::DirStatCache,
    repair: &AttributeRepair,
) -> NeedVerdict {
    use dir_stat::{DirStatLookup, SweptEntry};
    let looked = match (dst.parent(), dst.file_name()) {
        (Some(dir), Some(name)) if !root => dir_stats.lookup(dir, name, &repair.phase_probe),
        _ => DirStatLookup::Fallback,
    };
    let verdict = match looked {
        DirStatLookup::Entry(SweptEntry::Directory) => NeedVerdict::Skip,
        DirStatLookup::Entry(SweptEntry::File { .. }) => NeedVerdict::InTheWay(InTheWay::File),
        DirStatLookup::Entry(SweptEntry::NonFile) => NeedVerdict::InTheWay(InTheWay::Other),
        DirStatLookup::Absent => NeedVerdict::MakeDirectory,
        DirStatLookup::Entry(SweptEntry::NeedsStat) | DirStatLookup::Fallback => {
            match std::fs::metadata(dst) {
                Ok(found) if found.is_dir() => NeedVerdict::Skip,
                Ok(found) if found.is_file() => NeedVerdict::InTheWay(InTheWay::File),
                Ok(_) => NeedVerdict::InTheWay(InTheWay::Other),
                // Nothing there — or a link to nothing, or a part on the way
                // that is no directory: made as a parent is, whose making
                // says what it meets.
                Err(_) => NeedVerdict::MakeDirectory,
            }
        }
    };
    // cr-ls5-2 has a need warn the sweep cache that the session is about to
    // write; a directory to make is no such warning — it is made only once
    // every entry has been diffed (`make_carried_directories`), when the
    // cache answers nothing more.
    verdict
}

/// The place `text` (with its bytes `raw` where it has them) names beneath
/// the destination — the entry `entry`'s, or the directory that holds it —
/// resolved within the destination by the one containment chokepoint the
/// writers use. diff-resolve-uncached: through the session's containment
/// cache — the writers' — whose verdicts are the uncached walk's, error for
/// error, and cost a walk only where an anchor is not proven yet.
fn resolve_entry_place(
    entry: &str,
    text: &str,
    raw: Option<&[u8]>,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    repair: &AttributeRepair,
) -> Result<PathBuf> {
    match (canonical_dst_root, repair.containment.as_deref()) {
        (Some(canonical), Some(cache)) => {
            cache.safe_join_contained_named_blocking(canonical, dst_root, text, raw)
        }
        (Some(canonical), None) => {
            crate::path_safety::safe_join_contained_named(canonical, dst_root, text, raw)
        }
        (None, _) => crate::path_safety::safe_join_named(dst_root, text, raw),
    }
    .map_err(
        |err| match err.downcast::<crate::path_safety::Uncontained>() {
            // dest-link-out-ends-run: what the destination holds at this
            // entry's place — a link there that leads out, a part that cannot
            // be looked up — refuses this entry and no other. Its caller fails
            // it as itself (`EntryRefused`, by this type): nothing is written
            // there, or through it, and the run goes on.
            Ok(uncontained) => eyre::Report::new(EntryRefused {
                reason: uncontained.for_the_operator(dst_root, entry),
                uncontained,
            }),
            // The path the peer sent is itself malformed or hostile (`..`, an
            // absolute path): the peer's doing, a protocol violation.
            Err(err) => SessionFault::protocol_violation(format!(
                "manifest path '{entry}' escapes the destination root: {err:#}"
            ))
            .into(),
        },
    )
}

/// TREE_FIDELITY D5, D6, D7 (slice 5): what the destination does with a
/// link's entry, by what stands at its name — the name ITSELF, never
/// followed: a link is data, and one that points out of the destination is
/// as much a link as any. Only the directory that holds it is resolved within
/// the destination (a link out of it, there or above, refuses the entry as
/// every entry is refused); the name in it is looked at as it stands.
/// Nothing there: it is to be made. A link holding what a link made here of
/// this entry must hold ([`crate::link::made_here`], the one function a
/// mirror's comparison and `check` ask too): up to date, and claimed (D8).
/// D7: a link holding another target, or a file, is to be replaced — by its
/// writer, only while it is still what was found here, and never where
/// another source name of this run holds it (then that clash). A directory,
/// or anything else, stands in the way: the entry fails as a link's and
/// nothing is replaced. Under `ignore_existing` whatever stands is kept.
fn link_needs(
    header: &FileHeader,
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    ignore_existing: bool,
    repair: &AttributeRepair,
    dir_stats: &dir_stat::DirStatCache,
) -> Result<NeedVerdict> {
    use dir_stat::{DirStatLookup, SweptEntry};
    let raw = header.raw_relative_path.as_deref();
    // The whole name held to the rules every manifest name is: a hostile one
    // is the peer's doing.
    crate::path_safety::validate_wire_name(&header.relative_path, raw).map_err(|err| {
        eyre::Report::new(SessionFault::protocol_violation(format!(
            "manifest path '{}' escapes the destination root: {err:#}",
            header.relative_path
        )))
    })?;
    let (parent_text, parent_raw, own) = crate::link::split_name(&header.relative_path, raw);
    let wanted = crate::link::target_of(header).and_then(|link| crate::link::made_here(link).ok());
    let Some(wanted) = wanted else {
        // Refused at intake; never compared.
        return Ok(NeedVerdict::InTheWay(InTheWay::Other));
    };
    let parent = resolve_entry_place(
        &header.relative_path,
        &parent_text,
        parent_raw.as_deref(),
        dst_root,
        canonical_dst_root,
        repair,
    )?;
    #[cfg(unix)]
    let own = {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::OsStr::from_bytes(&own).to_os_string()
    };
    #[cfg(not(unix))]
    let own = std::ffi::OsString::from(String::from_utf8_lossy(&own).into_owned());
    // The empty name: the destination's root is the link (a source that is
    // one link), looked at by its own path.
    let dst = if own.is_empty() {
        parent.clone()
    } else {
        parent.join(&own)
    };
    let looked = if own.is_empty() {
        DirStatLookup::Fallback
    } else {
        dir_stats.lookup(&parent, &own, &repair.phase_probe)
    };
    /// What stands at a link's name, looked at as itself.
    enum Stands {
        Nothing,
        File(Option<crate::claims::FileIdentity>),
        Directory,
        /// A link: which it is, and whether it holds what this one must.
        Link(Option<crate::claims::FileIdentity>, bool),
        Other,
    }
    let stands = match looked {
        DirStatLookup::Absent => Stands::Nothing,
        DirStatLookup::Entry(SweptEntry::File { identity, .. }) => Stands::File(identity),
        DirStatLookup::Entry(SweptEntry::Directory) => Stands::Directory,
        DirStatLookup::Entry(SweptEntry::NonFile) => Stands::Other,
        DirStatLookup::Entry(SweptEntry::NeedsStat) | DirStatLookup::Fallback => {
            // Looked at itself: a link there is a link, wherever it leads.
            match std::fs::symlink_metadata(&dst) {
                Ok(found) if found.file_type().is_symlink() => match link_bytes(&dst) {
                    Ok(held) => Stands::Link(crate::claims::identity_of(&found), held == wanted),
                    Err(_) => Stands::Other,
                },
                Ok(found) if found.is_dir() => Stands::Directory,
                Ok(found) if found.is_file() => Stands::File(crate::claims::identity_of(&found)),
                Ok(_) => Stands::Other,
                // Nothing there — or a part on the way that is no directory:
                // made as a file's parents are, whose making says what it
                // meets.
                Err(_) => Stands::Nothing,
            }
        }
    };
    // TREE_FIDELITY D8: what stands is claimed by what it is, under this
    // entry's exact name — a file's or a link's identity; a directory is no
    // claim (two folders that are one at the destination merge, as T2 says).
    let name = crate::claims::EntryName::of(&header.relative_path, raw);
    let identity = match stands {
        Stands::File(identity) | Stands::Link(identity, _) => identity,
        _ => None,
    };
    let clash = |clash: crate::claims::SameFile| {
        repair
            .link_clashes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(clash);
        NeedVerdict::Skip
    };
    // TRANSFER_RULINGS T2 (a later retry): a place the run it retries found
    // another name's entry at is not made over while anything stands there
    // that this run does not hold.
    if let Some(places) = repair.retry_places.as_deref() {
        if let Some(Some(crate::claims::Place::OtherName(other))) = places.get(&name) {
            let held = identity.and_then(|identity| repair.claims.holder(identity));
            if !matches!(stands, Stands::Nothing) && held.is_none() {
                return Ok(clash(crate::claims::SameFile {
                    name,
                    other: other.clone(),
                }));
            }
        }
    }
    // D7: `--ignore-existing` keeps whatever stands at the name, of any kind
    // — a directory as it is kept without it: that entry fails, and the
    // directory, with all it holds, is protected from the run's deletion (a
    // directory kept by passing over its name would keep nothing within).
    if ignore_existing && !matches!(stands, Stands::Nothing | Stands::Directory) {
        return Ok(match repair.claims.claim(identity, &name) {
            Ok(()) => NeedVerdict::Skip,
            Err(met) => clash(met),
        });
    }
    let replace = |identity: crate::claims::FileIdentity, link: bool| {
        // Replaced by its writer, who claims; asked here only whether
        // another name holds it already. A run that writes nothing claims by
        // looking what it would replace (T2 — and so its mirror says what a
        // run's would).
        let looked = if repair.enabled {
            repair.claims.check(Some(identity), &name)
        } else {
            repair.claims.claim(Some(identity), &name)
        };
        match looked {
            Ok(()) => NeedVerdict::MakeLink(Some(crate::link::Replaced { identity, link })),
            Err(met) => clash(met),
        }
    };
    let verdict = match stands {
        Stands::Nothing => {
            // TRANSFER_RULINGS T2 (a dry run), ledger F104 (`tf-5k`): a link
            // it would make where nothing stands is a name it would make, as
            // a file's is — a file `a` and a link `A` could be one entry
            // there, which only a run can find. Links were not noted: a run
            // said the two, a dry run did not.
            if let Some(folds) = &repair.folds {
                folds
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .note(name.clone());
            }
            NeedVerdict::MakeLink(None)
        }
        // Accepted: the link the source has, claimed as it is.
        Stands::Link(identity, true) => match repair.claims.claim(identity, &name) {
            Ok(()) => NeedVerdict::Skip,
            Err(met) => clash(met),
        },
        // D7: a link holding another target, or a file, is replaced.
        Stands::Link(Some(identity), false) => replace(identity, true),
        Stands::File(Some(identity)) => replace(identity, false),
        // Which it is not known (a system that gives no identity): nothing
        // is replaced that could not be found again.
        Stands::Link(None, false) => NeedVerdict::InTheWay(InTheWay::OtherLink),
        Stands::File(None) => NeedVerdict::InTheWay(InTheWay::File),
        // A directory where the source has a link fails, and is protected.
        Stands::Directory => NeedVerdict::InTheWay(InTheWay::Directory),
        Stands::Other => NeedVerdict::InTheWay(InTheWay::Other),
    };
    Ok(verdict)
}

/// What the link at `path` holds, as bytes.
fn link_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let held = std::fs::read_link(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Ok(held.into_os_string().into_vec())
    }
    #[cfg(not(unix))]
    Ok(held.to_string_lossy().into_owned().into_bytes())
}

fn finalize_need_verdict(
    status: FileStatus,
    target_size: Option<u64>,
    metadata: DestinationMetadataVerdict,
) -> DiffVerdict {
    // Modified ⇒ a regular file exists at the dest (`target` was Some); it
    // is resume-eligible when non-empty (plan D2 — an empty partial has
    // nothing to hash, full transfer is strictly simpler and
    // byte-equivalent). TRANSFER_RULINGS T1: a file of the source's size
    // and another second is Modified now, and so eligible too — its blocks
    // are compared, and only those that differ travel.
    let resume_eligible = target_size.is_some_and(|size| size > 0);
    match status {
        FileStatus::Modified => DiffVerdict::Settled(NeedVerdict::Transfer { resume_eligible }),
        FileStatus::New => DiffVerdict::Settled(NeedVerdict::Transfer {
            resume_eligible: false,
        }),
        // pfc-6: an unchanged file whose data and named streams already
        // match needs no payload to fix its attributes — the destination
        // owns its own filesystem in every topology, so it repairs in
        // place. A stream divergence still needs the bytes.
        FileStatus::Unchanged => match metadata {
            DestinationMetadataVerdict::Converged => DiffVerdict::Settled(NeedVerdict::Skip),
            DestinationMetadataVerdict::AttributesOnly => {
                DiffVerdict::RepairAttributes { resume_eligible }
            }
            DestinationMetadataVerdict::Streams => {
                DiffVerdict::Settled(NeedVerdict::Transfer { resume_eligible })
            }
        },
        _ => DiffVerdict::Settled(NeedVerdict::Skip),
    }
}

/// Repair an attributes-only divergence in place, or degrade to a full
/// transfer (pfc-6). A failed repair is NEVER a new fatal path: the file
/// goes back on the need list exactly as it would have before this slice,
/// and if the transfer's own apply then fails, pfc-2's per-file
/// containment owns it. `repair` is injected so the degradation is
/// testable without a filesystem that refuses attribute writes — the same
/// idiom `set_and_verify_attributes` uses.
fn resolve_attribute_repair(
    dst: &Path,
    resume_eligible: bool,
    repaired: &AtomicU64,
    repair: impl FnOnce() -> Result<()>,
) -> NeedVerdict {
    match repair() {
        Ok(()) => {
            repaired.fetch_add(1, Ordering::Relaxed);
            NeedVerdict::Skip
        }
        Err(error) => {
            log::warn!(
                "repairing Windows attributes on {} failed; re-transferring the file: {error:#}",
                dst.display()
            );
            NeedVerdict::Transfer { resume_eligible }
        }
    }
}

/// Blake3 of one whole local file, abortable between 64 KiB chunks —
/// the destination diff's Checksum-mode hasher (review otp-10b-1 F3:
/// `checksum::hash_file` runs a whole file uninterruptibly; inside the
/// diff's blocking chunk that must yield to a dead session's abort
/// flag within one chunk).
///
/// cr-ecm29-4: opened without waiting — a FIFO put in the file's place after
/// the diff's look cannot hold the session — and hashed only if what was
/// opened is a regular file: anything else has no checksum, and the file is
/// sent. Opened to be read, the FIFO waited for a writer, and the transfer
/// with it.
fn hash_file_abortable(path: &Path, abort: &AtomicBool) -> Result<Vec<u8>> {
    use std::io::Read;
    // cr-ecm30-5: through the one opener every comparison that hashes a
    // file shares.
    let mut file = crate::checksum::open_regular_file(path)?;
    while_diff_hashing(path, abort);
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if abort.load(Ordering::Acquire) {
            eyre::bail!("hash aborted: session ended");
        }
        let got = file.read(&mut buf)?;
        if got == 0 {
            break;
        }
        hasher.update(&buf[..got]);
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

/// Test seam (cr-r49-3): runs once a destination file the diff hashes under
/// `--checksum` is open, with the diff's abort flag — for a test to make
/// that hash a long one, which the session ending cuts short. Keyed by
/// path. Production never sets it.
#[cfg(test)]
pub(crate) type DiffHashHook = Arc<dyn Fn(&Path, &AtomicBool) + Send + Sync>;

#[cfg(test)]
pub(crate) static DIFF_HASH_HOOKS: std::sync::Mutex<Vec<(PathBuf, DiffHashHook)>> =
    std::sync::Mutex::new(Vec::new());

fn while_diff_hashing(_path: &Path, _abort: &AtomicBool) {
    #[cfg(test)]
    {
        let hooks: Vec<DiffHashHook> = DIFF_HASH_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _path)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path, _abort);
        }
    }
}

/// otp-7a: hash the destination's existing partial for one
/// resume-flagged grant — Blake3 per `block_size` block, in order (the
/// wire shape of `BlockHashList.hashes`). Pure blocking FS work, so it
/// runs on the blocking pool (same rationale as the diff chunks). A file
/// that vanished (or emptied) between the diff and this read yields an
/// empty/short list — the implicit full-transfer fallback (plan D1): the
/// source sends every block a hash does not vouch for.
/// Test seam (cr-ecm25-3): a read of a destination being hashed fails, by
/// its path and at the block given — an `EIO` no test can make for real;
/// at `usize::MAX`, the look after the last block (cr-ecm26-3); at
/// `usize::MAX - 1`, the first look at the file opened (cr-ecm27-2).
/// Production never sets it.
#[cfg(test)]
pub(crate) static HASH_READ_FAULTS: StdMutex<Vec<(PathBuf, usize)>> = StdMutex::new(Vec::new());

fn hash_read_fault(_dst: &Path, _block: usize) -> std::io::Result<()> {
    #[cfg(test)]
    if HASH_READ_FAULTS.lock().is_ok_and(|faults| {
        faults
            .iter()
            .any(|(at, block)| at == _dst && *block == _block)
    }) {
        return Err(std::io::Error::other("an input/output error (a test's)"));
    }
    Ok(())
}

#[cfg(test)]
async fn compute_resume_block_hashes(
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    relative_path: &str,
    raw_relative_path: Option<&[u8]>,
    source_mode: Option<u32>,
    block_size: usize,
) -> Result<(Vec<Vec<u8>>, crate::remote::transfer::sink::ResumeBaseline)> {
    // The whole partial in one window: what every window's rules make of it.
    let window = resume_hash_first_window(
        dst_root,
        canonical_dst_root,
        relative_path,
        raw_relative_path,
        source_mode,
        block_size,
        u64::MAX,
    )
    .await?;
    Ok((window.hashes, window.baseline))
}

/// TRANSFER_RULINGS T3: one window of a resumed file's hashes, made by its
/// destination — of the blocks from `first_block` — with what they were
/// made of (the baseline the hold is told), and the hashing held open for
/// the next window where what stands there has more.
pub(crate) struct ResumeWindow {
    hashes: Vec<Vec<u8>>,
    baseline: crate::remote::transfer::sink::ResumeBaseline,
    first_block: u64,
    /// The blocks of what stands there that can be hashed in all.
    blocks_held: u64,
    next: Option<ResumeHasher>,
}

/// TRANSFER_RULINGS T3: a resumed file's partial, opened and looked at once
/// (`before`, the version every window's hashes are of), between the
/// windows its source asks for. Each window is read from where the last
/// ended, no further than the size the file had, and the file is looked at
/// again after it: changed, the hashes sent no longer stand. On Unix no
/// descriptor is held between windows — a run resuming thousands of files
/// would hold one for each while their sources compare — and each later
/// window opens the name again, and reads only while what it opened is
/// that same version, the file's identity and its change time with it.
pub(crate) struct ResumeHasher {
    /// The file, between windows where it is kept (not on Unix).
    file: Option<std::fs::File>,
    dst: PathBuf,
    before: crate::moved::Version,
    leaf: Option<crate::moved::Version>,
    place: Option<crate::copy::Place>,
    block_size: usize,
    /// The index of the next block to hash.
    next_block: u64,
    /// Where what stands there ends, for its hashing: its size, or the
    /// first hole in it ([`data_end`]).
    held_end: u64,
}

/// TRANSFER_RULINGS T3: where the data of a partial ends — at a hole that
/// runs to its end, rounded down to a whole block of `block_size`, or at
/// its `size`. An unfinished resume leaves its partial one byte longer than
/// its source, the length set at once (`set_len`), so all it has not yet
/// written is one hole to the end: none of it is the source's, and hashed,
/// it cost both ends a read and a hash of the whole partial. What lies past
/// it is not hashed, and is sent as the rest — no more than a fresh copy
/// sends. A hole that data follows (a sparse file) is hashed as any block
/// is. (A system that keeps no holes, or cannot say, gives the size; and
/// only Linux is asked — the others are as they were, not run here.)
fn data_end(file: &std::fs::File, size: u64, block_size: usize) -> u64 {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        let fd = file.as_raw_fd();
        // SAFETY: the descriptor is open; lseek moves only its offset, set
        // back to the start below for the first window's reads.
        let hole = unsafe { libc::lseek(fd, 0, libc::SEEK_HOLE) };
        let after = (hole >= 0 && (hole as u64) < size).then(|| {
            // SAFETY: as above.
            let data = unsafe { libc::lseek(fd, hole, libc::SEEK_DATA) };
            (data, std::io::Error::last_os_error().raw_os_error())
        });
        // SAFETY: as above.
        let back = unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
        if let (Some((-1, Some(libc::ENXIO))), 0) = (after, back) {
            let block = block_size.max(1) as u64;
            return hole as u64 / block * block;
        }
    }
    let _ = (file, block_size);
    size
}

impl ResumeHasher {
    /// cr-ecm31-1: where the hashing fails part-way, with the last
    /// trustworthy look at the file — the name itself, too, where that is
    /// the file and not a link to it. Sent as unknown, the hold looked for
    /// itself, and a file come to the name meanwhile was replaced.
    fn whole_at(&self, end: crate::moved::Version) -> ResumeWindow {
        let leaf = match self.leaf {
            Some(was) if (was.device, was.inode) == (end.device, end.inode) => Some(end),
            other => other,
        };
        ResumeWindow {
            hashes: Vec::new(),
            baseline: crate::remote::transfer::sink::ResumeBaseline::WholeOf {
                leaf,
                end: Some(end),
                place: self.place.clone(),
            },
            first_block: self.next_block,
            blocks_held: 0,
            next: None,
        }
    }

    /// The file for the next window: the one kept, or the name opened again
    /// — without waiting — and held to the version the first window was of.
    fn reopened(&mut self) -> Result<std::fs::File, ResumeWindow> {
        use std::io::Seek;
        if let Some(file) = self.file.take() {
            return Ok(file);
        }
        let opened = {
            let mut open = std::fs::OpenOptions::new();
            open.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                open.custom_flags(libc::O_NONBLOCK);
            }
            open.open(&self.dst)
        };
        let Ok(mut file) = opened else {
            return Err(self.whole_at(self.before));
        };
        match file.metadata() {
            Ok(found) if found.is_file() && crate::moved::Version::of(&found) == self.before => {}
            Ok(found) => return Err(self.whole_at(crate::moved::Version::of(&found))),
            Err(_) => return Err(self.whole_at(self.before)),
        }
        let at = self.next_block.saturating_mul(self.block_size as u64);
        if file.seek(std::io::SeekFrom::Start(at)).is_err() {
            return Err(self.whole_at(self.before));
        }
        Ok(file)
    }

    /// Hash the next `blocks` blocks (blocking work).
    fn window(mut self, blocks: u64) -> ResumeWindow {
        use std::io::Read;
        let mut file = match self.reopened() {
            Ok(file) => file,
            Err(withdrawn) => return withdrawn,
        };
        let first_block = self.next_block;
        let done = first_block.saturating_mul(self.block_size as u64);
        let mut bounded = Read::take(&mut file, self.held_end.saturating_sub(done));
        let mut hashes = Vec::new();
        let mut buf = vec![0u8; self.block_size];
        let mut ended = false;
        while (hashes.len() as u64) < blocks {
            let mut filled = 0usize;
            while filled < self.block_size {
                // cr-ecm25-3: a read that fails is that one file's matter:
                // its hashes, unfinished, are dropped and it comes whole. It
                // ended the transfer, every other file with it.
                let at = (first_block as usize).saturating_add(hashes.len());
                let read =
                    hash_read_fault(&self.dst, at).and_then(|()| bounded.read(&mut buf[filled..]));
                let Ok(got) = read else {
                    return self.whole_at(self.before);
                };
                if got == 0 {
                    break;
                }
                filled += got;
            }
            if filled == 0 {
                ended = true;
                break;
            }
            hashes.push(blake3::hash(&buf[..filled]).as_bytes().to_vec());
            between_hashed_blocks(&self.dst);
            // A file growing concurrently with this read could blow past
            // the stat-time cap check — degrade, don't overshoot.
            if first_block + hashes.len() as u64 > MAX_RESUME_BLOCK_HASHES {
                return self.whole_at(self.before);
            }
            if filled < self.block_size {
                ended = true;
                break;
            }
        }
        // cr-ecm26-3: the look after the hashes, failing, leaves them
        // unverified: the file comes whole. It ended the transfer.
        let Ok(after) = hash_read_fault(&self.dst, usize::MAX).and_then(|()| file.metadata())
        else {
            return self.whole_at(self.before);
        };
        if crate::moved::Version::of(&after) != self.before {
            return self.whole_at(crate::moved::Version::of(&after));
        }
        self.next_block = first_block + hashes.len() as u64;
        let more = !ended && self.next_block.saturating_mul(self.block_size as u64) < self.held_end;
        // Kept for the next window only where no system makes a version
        // that tells one file from another (identity, change time): Unix
        // opens the name again, and drops this one now.
        #[cfg(not(unix))]
        {
            self.file = Some(file);
        }
        #[cfg(unix)]
        drop(file);
        crate::remote::instrumentation::record_resume_dest_window(hashes.len() as u64);
        ResumeWindow {
            hashes,
            baseline: crate::remote::transfer::sink::ResumeBaseline::Hashed(self.before),
            first_block,
            blocks_held: self.held_end.div_ceil(self.block_size as u64),
            next: more.then_some(self),
        }
    }
}

/// TRANSFER_RULINGS T3: the next `blocks` hashes of a partial whose earlier
/// windows were sent ([`ResumeHasher`]); on the blocking pool.
async fn resume_hash_next_window(hasher: ResumeHasher, blocks: u64) -> Result<ResumeWindow> {
    tokio::task::spawn_blocking(move || hasher.window(blocks))
        .await
        .map_err(|err| eyre::eyre!("resume hash task panicked: {err}"))
}

/// otp-7a, TRANSFER_RULINGS T3: the first window of a resume-flagged
/// grant's hashes — at most `blocks` of them — with every rule of which
/// partial may be reused at all (below).
async fn resume_hash_first_window(
    dst_root: &Path,
    canonical_dst_root: Option<&Path>,
    relative_path: &str,
    raw_relative_path: Option<&[u8]>,
    source_mode: Option<u32>,
    block_size: usize,
    blocks: u64,
) -> Result<ResumeWindow> {
    use crate::remote::transfer::sink::ResumeBaseline;
    // cr-ssc5-2: hash the file the blocks will be applied to — by its raw
    // bytes when the name carries them (contract v7), exactly as the sink
    // resolves the record — never the lossy-text path beside it.
    let dst = match canonical_dst_root {
        Some(canonical) => crate::path_safety::safe_join_contained_named(
            canonical,
            dst_root,
            relative_path,
            raw_relative_path,
        ),
        None => crate::path_safety::safe_join_named(dst_root, relative_path, raw_relative_path),
    }
    .map_err(|err| {
        SessionFault::protocol_violation(format!(
            "resume path '{relative_path}' escapes the destination root: {err:#}"
        ))
    })?;
    tokio::task::spawn_blocking(move || -> Result<ResumeWindow> {
        let nothing = |baseline: ResumeBaseline| {
            Ok(ResumeWindow {
                hashes: Vec::new(),
                baseline,
                first_block: 0,
                blocks_held: 0,
                next: None,
            })
        };
        // cr-ecm32-1: a look that fails — at the name, or at where it leads
        // — observes nothing that could justify a write: the file fails at
        // its hold, and its retry compares afresh. Sent as unknown, the hold
        // looked for itself and replaced whatever had come.
        let unjustified = || nothing(ResumeBaseline::Unjustified);
        // cr-ecm30-1: and where a look decided it, what that found — the
        // file as it stood, or nothing — goes with it, for the hold to
        // replace that and nothing else. cr-ecm31-2: with the name itself as
        // it stood, never through a link: what the name leads to is found by
        // following, and a link to nothing put at a name found empty would
        // pass for nothing.
        let leaf = match std::fs::symlink_metadata(&dst) {
            Ok(meta) => Some(crate::moved::Version::of(&meta)),
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return unjustified(),
        };
        // cr-ecm32-1: and where the name leads, resolved as the hold resolves
        // it — the directory the chain ends in and the name there — for the
        // partial to be made there and nowhere else. cr-ecm33-3: every
        // resume asked for here is of a file the diff saw, so a directory
        // that cannot be established now — gone since, or anything else —
        // is no place to write: the file fails at its hold. Taken for a
        // directory not made yet, it was written wherever the hold's own
        // resolution led, a directory come back as a link to another among
        // them.
        #[cfg(unix)]
        let place = match crate::copy::resolve_destination(&dst, None)
            .and_then(|resolved| resolved.place().map_err(eyre::Report::new))
        {
            Ok(place) => Some(place),
            Err(_) => return unjustified(),
        };
        #[cfg(not(unix))]
        let place: Option<crate::copy::Place> = None;
        let whole_of = |found: Option<&std::fs::Metadata>| {
            nothing(ResumeBaseline::WholeOf {
                leaf,
                end: found.map(crate::moved::Version::of),
                place: place.clone(),
            })
        };
        // Re-stat inside the claim: a partial that vanished, stopped
        // being a regular file, or grew past the hash-count cap since
        // the diff yields the empty list — the full-transfer fallback
        // (D1) — never an error and never an oversized frame (review F1).
        // cr-ecm20-2, cr-ecm23-4, cr-ecm22-4: whether the file may be reused
        // — one this run's user owns, granting others nothing its source
        // does not; elsewhere than Unix, any.
        let reusable = |meta: &std::fs::Metadata| -> bool {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let ours = meta.uid() == crate::copy::effective_user(&dst);
                let others = meta.mode() & 0o077;
                // A source of mode 0000 is a mode known (cr-ecm22-4); only
                // one whose header carries none is not asked (cr-ecm23-5).
                let wider = source_mode.is_some_and(|source| others & !(source & 0o077) != 0);
                // cr-ecm28-5: and a file with one name: another would read
                // what the blocks write.
                ours && !wider && meta.nlink() == 1
            }
            #[cfg(not(unix))]
            {
                let _ = (meta, source_mode);
                true
            }
        };
        // cr-ecm24-4: asked of what was seen of the file BEFORE it is opened
        // to be read — one that may not be reused is sent whole unopened —
        // and one that cannot be opened to be read is sent whole too: its
        // hashes cannot be had, and it is that one file's matter. Opened
        // first, a destination this run could not read ended the transfer.
        let seen = match std::fs::metadata(&dst) {
            Ok(meta) if meta.is_file() && resume_hash_list_fits(meta.len(), block_size) => {
                if !reusable(&meta) {
                    return whole_of(Some(&meta));
                }
                meta
            }
            Ok(meta) => return whole_of(Some(&meta)),
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => return whole_of(None),
            // cr-ecm27-2: a look that fails — the file gone, a folder on its
            // way become a file (`ENOTDIR`), or anything else of this one
            // file's — sends it whole. It ended the transfer.
            Err(_) => return unjustified(),
        };
        // cr-ecm28-1: opened without waiting — a FIFO put in the file's place
        // after the look cannot hold the hashing — and what was opened is a
        // regular file (asked below), or the file comes whole.
        after_the_hashed_look(&dst);
        let opened = {
            let mut open = std::fs::OpenOptions::new();
            open.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                open.custom_flags(libc::O_NONBLOCK);
            }
            open.open(&dst)
        };
        let Ok(file) = opened else {
            return whole_of(Some(&seen));
        };
        // cr-ecm20-2: hashing changes nothing — it changed the file's mode,
        // or removed it, before the source had sent a byte; the writer
        // makes the partial safe before a block patches it (`hold_partial`).
        // Whether the file is reused is decided here, without a write: one
        // this run does not own, whose mode it may not set, or one that
        // grants others what the source does not — a reader who has it open
        // would read what the blocks write — is not hashed, and every block
        // comes, into a fresh private partial.
        // cr-ecm22-4: ONE look decides whether the file is reused and is
        // the version its hashes are of: two let a change between them
        // undo the decision.
        // cr-ecm27-2: and so does the first look at the file opened.
        let Ok(found) = hash_read_fault(&dst, usize::MAX - 1).and_then(|()| file.metadata()) else {
            return whole_of(Some(&seen));
        };
        // And asked again of the file opened, which the hashes are of.
        if !found.is_file() || !reusable(&found) {
            return whole_of(Some(&found));
        }
        // cr-ecm21-2: the hashes are of the file AS IT WAS BEFORE THEY WERE
        // READ, unchanged to the last of them — read no further than the
        // size it had — or none are sent. A block written once it was
        // hashed was paired with the version the file had after, which the
        // writer then found unchanged, and the source skipped the block.
        // TRANSFER_RULINGS T3: and so for every window — each is looked at
        // again after it is read, against this one look.
        let held_end = data_end(&file, found.len(), block_size);
        let hasher = ResumeHasher {
            file: Some(file),
            dst,
            before: crate::moved::Version::of(&found),
            leaf,
            place,
            block_size,
            next_block: 0,
            held_end,
        };
        Ok(hasher.window(blocks))
    })
    .await
    .map_err(|err| eyre::eyre!("resume hash task panicked: {err}"))?
}

/// Test seam (cr-ecm21-2): runs after each block a resume's partial is
/// hashed by, keyed by its path. Production never sets it.
#[cfg(test)]
pub(crate) type BetweenHashedBlocksHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(test)]
pub(crate) static BETWEEN_HASHED_BLOCKS_HOOKS: std::sync::Mutex<
    Vec<(PathBuf, BetweenHashedBlocksHook)>,
> = std::sync::Mutex::new(Vec::new());

fn between_hashed_blocks(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BetweenHashedBlocksHook> = BETWEEN_HASHED_BLOCKS_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _path)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path);
        }
    }
}

/// Test seam (cr-ecm28-1): runs once a destination being hashed has been
/// looked at by its path and before it is opened — for a test to put
/// something else there. Keyed by path. Production never sets it.
#[cfg(test)]
pub(crate) static AFTER_THE_HASHED_LOOK_HOOKS: std::sync::Mutex<
    Vec<(PathBuf, BetweenHashedBlocksHook)>,
> = std::sync::Mutex::new(Vec::new());

fn after_the_hashed_look(_path: &Path) {
    #[cfg(test)]
    {
        let hooks: Vec<BetweenHashedBlocksHook> = AFTER_THE_HASHED_LOOK_HOOKS
            .lock()
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(at, _)| at == _path)
                    .map(|(_, hook)| Arc::clone(hook))
                    .collect()
            })
            .unwrap_or_default();
        for hook in hooks {
            hook(_path);
        }
    }
}

/// otp-7a: validate and claim the resume-flagged need an IN-STREAM
/// block record opens for. Fail-fast on every off-contract shape:
/// control-lane block records are valid only when no data plane is
/// active (with one, blocks ride the sockets and `NeedListSink` claims
/// them — otp-7b), only after ManifestComplete, only in a resume
/// session, and only for a path this end granted with `resume=true` —
/// exactly once (the header map and the outstanding set are both
/// claimed here).
fn claim_resume_record(
    name: &EntryName,
    resume_enabled: bool,
    data_plane_active: bool,
    manifest_complete: bool,
    ledger: &need_ledger::SharedNeedLedger,
    // `true` for the record's first `BlockTransfer` (Granted → Active on
    // the control lane), `false` for a `BlockTransferComplete` arriving
    // with no blocks before it (the zero-block record, contract v7:
    // accepted straight from Granted).
    first_block: bool,
) -> Result<FileHeader> {
    let relative_path: &str = &name.text;
    if !resume_enabled {
        return Err(violation_for(
            relative_path,
            format!("block record for '{relative_path}' in a session opened without resume"),
        ));
    }
    if data_plane_active {
        return Err(violation_for(
            relative_path,
            format!(
                "block record for '{relative_path}' on the control lane while a TCP data plane is active"
            ),
        ));
    }
    if !manifest_complete {
        return Err(violation_for(
            relative_path,
            format!("block record for '{relative_path}' before ManifestComplete"),
        ));
    }
    let mut ledger = ledger.lock().expect("need ledger lock poisoned");
    if first_block {
        ledger.activate_resume(name, need_ledger::Lane::Control)
    } else {
        ledger.resume_completing(name, need_ledger::Lane::Control)
    }
}

/// otp-7a: receive one strictly-serialized resume block record whose
/// first `BlockTransfer` is already in hand: apply each block in place
/// through the sink, until the record's `BlockTransferComplete`. Nothing
/// may interleave with the open record on the source lane — same rule as
/// file records.
/// cr-ecm23-5: the Unix mode a source's header carries, or `None` for a
/// source that has none. A Unix source sends its whole `st_mode`, its
/// file-type bits with it, so even a file of mode 0000 arrives as more than
/// 0; a source with no Unix mode — Windows, whether its own metadata rides
/// beside the header or was dropped — sends 0. It was told by the Windows
/// metadata alone, and a Windows source without it counted as mode 0000:
/// every block was sent again.
fn wire_source_mode(header: &FileHeader) -> Option<u32> {
    (header.permissions != 0).then_some(header.permissions)
}

async fn receive_block_record(
    transport: &mut FrameTransport,
    sink: &dyn TransferSink,
    header: &FileHeader,
    first: BlockTransfer,
) -> Result<crate::remote::transfer::SinkOutcome> {
    // One record's totals, per-file failures included: every block write
    // and the closing finalization merge into it, so a contained failure
    // reaches the session instead of dying at the record boundary.
    //
    // The merge keeps the applied blocks' bytes even when the closing
    // record fails the file: those bytes WERE patched into the
    // destination partial, and `bytes_transferred` measures what the
    // destination wrote, not which files converged (contract v6,
    // docs/TRANSFER_SESSION.md). `files_written` and the resumed count
    // are the outcome-filtered lanes, and a patch block contributes zero
    // to the former by construction (`patch_file_block`).
    let mut record = crate::remote::transfer::SinkOutcome::default();
    // manifest-key-display-text: the record's file by its exact name, and
    // every frame of it held to that name.
    let name = EntryName::of_header(header);
    let mut block = first;
    loop {
        let len = block.content.len() as u64;
        if block.offset.saturating_add(len) > header.size {
            return Err(violation_for(
                &header.relative_path,
                format!(
                    "block record '{}' overran its size: offset {} + {} byte(s) > {}",
                    header.relative_path, block.offset, len, header.size
                ),
            ));
        }
        // cr-win-1: before the first patch lands, so an interrupted record
        // never leaves the partial at the source's size — cr-ecm21-1: the
        // first block that carries bytes; one that carries nothing has
        // nothing.
        if !block.content.is_empty() {
            sink.hold_resume_partial(&name, header.size)
                .await
                .map_err(|e| tag_path(e, &header.relative_path))?;
        }
        let outcome = sink
            .write_payload(PreparedPayload::FileBlock {
                name: name.clone(),
                offset: block.offset,
                bytes: block.content,
            })
            .await
            .map_err(|e| tag_path(e, &header.relative_path))?;
        record.merge(&outcome);
        // review 7b-2 G3: a transport break inside the record names the
        // file the record already identified.
        let received = match transport
            .recv()
            .await
            .map_err(|e| tag_path(e, &header.relative_path))?
        {
            Some(f) => f,
            None => {
                return Err(eyre::Report::new(
                    SessionFault::internal(format!(
                        "peer closed inside block record '{}'",
                        header.relative_path
                    ))
                    .with_path(header.relative_path.as_str()),
                ))
            }
        };
        match received.frame {
            Some(Frame::Block(next))
                if crate::entry_name::exact_of(
                    &next.relative_path,
                    next.raw_relative_path.as_deref(),
                ) == name.exact() =>
            {
                block = next;
            }
            Some(Frame::BlockComplete(complete))
                if crate::entry_name::exact_of(
                    &complete.relative_path,
                    complete.raw_relative_path.as_deref(),
                ) == name.exact() =>
            {
                if !complete.ok {
                    // Contract v7: the source closed the record failed —
                    // the partial stays unstamped (D-2026-07-09-1's
                    // re-run resumes it) and the file is reported.
                    // cr-ecm22-5: by the sink, told so, which lets go of
                    // the partial it holds: reported here, it never was.
                    let outcome = sink
                        .fail_resume_record(&name, &complete.reason)
                        .await
                        .map_err(|e| tag_path(e, &header.relative_path))?;
                    record.merge(&outcome);
                    return Ok(record);
                }
                let outcome = finish_block_record(sink, header, &complete).await?;
                record.merge(&outcome);
                return Ok(record);
            }
            Some(Frame::Error(err)) => {
                // A mid-record abort (plan D4): the peer says why before
                // closing — surface ITS fault, not a violation about the
                // frame's position.
                return Err(eyre::Report::new(SessionFault::from_wire(err)));
            }
            other => {
                // Strict serialization: nothing may interleave with an
                // open record on the source lane — including a block for
                // a different path.
                return Err(violation_for(
                    &header.relative_path,
                    format!(
                        "{} inside block record '{}'",
                        frame_name(&other),
                        header.relative_path
                    ),
                ));
            }
        }
    }
}

/// otp-7a: finalize one resume block record — truncate to the manifest
/// size and stamp mtime/permissions from the retained manifest header
/// (the wire complete frame carries only `total_bytes`, which must match
/// the size the manifest promised, exactly as a file record must
/// complete at `header.size` bytes).
/// Contract v7: a skip record on the control lane closes its need —
/// Granted → Failed — and (cr-ecm25-6) the sink forgets what it noted for
/// the file. Settled in the ledger alone, a resumed file's baseline stayed
/// to the session's end.
fn close_skipped_record(
    sink: &dyn TransferSink,
    ledger: &need_ledger::SharedNeedLedger,
    name: &EntryName,
) -> Result<()> {
    ledger
        .lock()
        .expect("need ledger lock poisoned")
        .skip(name)?;
    sink.forget_resume(name);
    Ok(())
}

/// otp-7a: the close of a resume record no block came before — every
/// block matched, or the source failed before its first: finalized, or
/// (contract v7) failed — the partial stays unstamped and the file is
/// reported, by the sink, told so (cr-ecm23-6). Reported here, the sink
/// was never told, and kept what it had noted for the file to the
/// session's end.
async fn close_zero_block_record(
    sink: &dyn TransferSink,
    header: &FileHeader,
    complete: &BlockTransferComplete,
) -> Result<crate::remote::transfer::SinkOutcome> {
    if complete.ok {
        return finish_block_record(sink, header, complete).await;
    }
    sink.fail_resume_record(&EntryName::of_header(header), &complete.reason)
        .await
        .map_err(|e| tag_path(e, &header.relative_path))
}

async fn finish_block_record(
    sink: &dyn TransferSink,
    header: &FileHeader,
    complete: &BlockTransferComplete,
) -> Result<crate::remote::transfer::SinkOutcome> {
    if complete.total_bytes != header.size {
        return Err(violation_for(
            &header.relative_path,
            format!(
                "block record '{}' completed at {} byte(s), manifest promised {}",
                header.relative_path, complete.total_bytes, header.size
            ),
        ));
    }
    crate::windows_metadata::validate_payload_against_manifest(
        complete.windows_metadata.as_ref(),
        header.windows_metadata.as_ref(),
    )
    .map_err(|error| {
        violation_for(
            &header.relative_path,
            format!(
                "invalid Windows metadata for '{}': {error:#}",
                header.relative_path
            ),
        )
    })?;
    sink.write_payload(PreparedPayload::FileBlockComplete {
        name: EntryName::of_header(header),
        total_size: complete.total_bytes,
        mtime_seconds: header.mtime_seconds,
        permissions: header.permissions,
        windows_metadata: complete.windows_metadata.clone(),
    })
    .await
    .map_err(|e| tag_path(e, &header.relative_path))
}

/// Receive one strictly-serialized file record (`file_begin` already
/// consumed) and stream its bytes into the sink through a bounded
/// in-memory pipe. Contract v7: the record ends with the source's
/// `FileEnd` — `ok` requires exactly `header.size` cumulative bytes and
/// commits the sink's writer; `!ok` is accepted at any byte count and
/// aborts it (the partial is discarded, the file reported failed with
/// the source's reason). A record is never inferred complete from a
/// byte count alone.
async fn receive_file_record(
    transport: &mut FrameTransport,
    sink: &dyn TransferSink,
    header: &FileHeader,
) -> Result<crate::remote::transfer::SinkOutcome> {
    let mut writer = sink
        .begin_record(header)
        .await
        .map_err(|e| tag_path(e, &header.relative_path))?;
    let (mut pipe_wr, mut pipe_rd) = tokio::io::duplex(FILE_RECORD_PIPE_BYTES);
    let write = writer.write_from(&mut pipe_rd);
    let feed = async {
        let mut remaining = header.size;
        loop {
            // review 7b-2 G3: a transport break inside the record names
            // the file the record already identified.
            let received = match transport
                .recv()
                .await
                .map_err(|e| tag_path(e, &header.relative_path))?
            {
                Some(f) => f,
                None => {
                    return Err(eyre::Report::new(
                        SessionFault::internal(format!(
                            "peer closed inside file record '{}'",
                            header.relative_path
                        ))
                        .with_path(header.relative_path.as_str()),
                    ))
                }
            };
            match received.frame {
                Some(Frame::FileData(data)) => {
                    let len = data.content.len() as u64;
                    if len > remaining {
                        return Err(violation_for(
                            &header.relative_path,
                            format!(
                                "file record '{}' overran its size by {} byte(s)",
                                header.relative_path,
                                len - remaining
                            ),
                        ));
                    }
                    pipe_wr.write_all(&data.content).await?;
                    remaining -= len;
                }
                Some(Frame::FileEnd(end)) => {
                    if end.ok && remaining != 0 {
                        return Err(violation_for(
                            &header.relative_path,
                            format!(
                                "file record '{}' ended ok with {} byte(s) still promised",
                                header.relative_path, remaining
                            ),
                        ));
                    }
                    pipe_wr.shutdown().await?;
                    return Ok(end);
                }
                Some(Frame::Error(err)) => {
                    // A mid-record abort (plan D4): the peer says why
                    // before closing — surface ITS fault (a CANCELLED
                    // must stay CANCELLED), not a violation about the
                    // frame's position.
                    return Err(eyre::Report::new(SessionFault::from_wire(err)));
                }
                other => {
                    // Strict serialization: nothing else may interleave
                    // with an open record on the source lane.
                    return Err(violation_for(
                        &header.relative_path,
                        format!(
                            "{} inside file record '{}' ({} byte(s) short)",
                            frame_name(&other),
                            header.relative_path,
                            remaining
                        ),
                    ));
                }
            }
        }
    };
    let (_written, end) =
        tokio::try_join!(write, feed).map_err(|e| tag_path(e, &header.relative_path))?;
    let outcome = if end.ok {
        writer.commit().await
    } else {
        writer.abort(&end.reason).await
    }
    .map_err(|e| tag_path(e, &header.relative_path))?;
    Ok(outcome)
}

/// Receive one tar-shard record (`tar_shard_header` already consumed):
/// buffer to exactly `archive_size` (bounded by the shared tar cap)
/// and hand the archive to the sink's tar-safety unpack path.
async fn receive_tar_record(
    transport: &mut FrameTransport,
    sink: &dyn TransferSink,
    shard: TarShardHeader,
    small_file_probe: Option<&BoundSmallFileProbe>,
) -> Result<crate::remote::transfer::SinkOutcome> {
    if shard.archive_size > MAX_TAR_SHARD_BYTES {
        return Err(violation(format!(
            "tar shard of {} bytes exceeds the {} byte cap",
            shard.archive_size, MAX_TAR_SHARD_BYTES
        )));
    }
    let members = shard.files.len();
    let archive_bytes = shard.archive_size;
    let receive_started = small_file_probe.map(BoundSmallFileProbe::start);
    let mut data: Vec<u8> = Vec::new();
    data.try_reserve_exact(shard.archive_size as usize)
        .map_err(|err| eyre::eyre!("allocating {} byte tar shard: {err}", shard.archive_size))?;
    loop {
        let received = match transport.recv().await? {
            Some(f) => f,
            None => {
                return Err(eyre::Report::new(SessionFault::internal(
                    "peer closed inside tar shard record",
                )))
            }
        };
        match received.frame {
            Some(Frame::TarShardChunk(chunk)) => {
                if data.len() as u64 + chunk.content.len() as u64 > shard.archive_size {
                    return Err(violation(format!(
                        "tar shard record overran its declared {} bytes",
                        shard.archive_size
                    )));
                }
                data.extend_from_slice(&chunk.content);
            }
            Some(Frame::TarShardComplete(_)) => {
                if data.len() as u64 != shard.archive_size {
                    return Err(violation(format!(
                        "tar shard record completed at {} of {} declared bytes",
                        data.len(),
                        shard.archive_size
                    )));
                }
                let decoded = receive_started.map(|_| std::time::Instant::now());
                let shard_id = small_file_probe.map(|probe| probe.shard_id(&shard.files));
                let correlated = receive_started.map(|_| std::time::Instant::now());
                let payload = PreparedPayload::TarShard {
                    headers: shard.files,
                    data,
                    skipped: Vec::new(),
                };
                let sink_started = receive_started.map(|_| std::time::Instant::now());
                let outcome = sink.write_payload(payload).await?;
                if let (
                    Some(probe),
                    Some(shard_id),
                    Some(started),
                    Some(decoded),
                    Some(correlated),
                    Some(sink_started),
                ) = (
                    small_file_probe,
                    shard_id,
                    receive_started,
                    decoded,
                    correlated,
                    sink_started,
                ) {
                    probe.note_shard_receive(
                        shard_id,
                        SmallFileCarrier::InStream,
                        members,
                        archive_bytes,
                        started,
                        decoded,
                        correlated,
                        sink_started,
                        std::time::Instant::now(),
                    );
                }
                return Ok(outcome);
            }
            Some(Frame::Error(err)) => {
                // Same mid-record abort contract (plan D4) as file and
                // block records: the peer's fault owns the outcome.
                return Err(eyre::Report::new(SessionFault::from_wire(err)));
            }
            other => {
                return Err(violation(format!(
                    "{} inside tar shard record",
                    frame_name(&other)
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-process pair standing for a connection on the loopback: a
    /// responder over either end opens its data plane there, as a daemon
    /// reached on the loopback does (cr-r47-5: a bare pair has no address,
    /// and a responder over it grants none).
    fn loopback_pair() -> (transport::FrameTransport, transport::FrameTransport) {
        let (a, b) = transport::in_process_pair();
        (a.with_local_addr(loopback()), b.with_local_addr(loopback()))
    }

    /// The loopback, as the local address of a transport's connection.
    fn loopback() -> Option<std::net::SocketAddr> {
        Some(std::net::SocketAddr::from((
            std::net::Ipv4Addr::LOCALHOST,
            0,
        )))
    }

    /// The lists a mirror is refused with: a list of names, one holding no
    /// name (only the marker says it was given), a list of lines that name
    /// nothing, a retry's exact paths, and a retry of a source that is one
    /// file.
    fn every_kind_of_list() -> Vec<(&'static str, FilterSpec)> {
        vec![
            (
                "a list of names",
                FilterSpec {
                    files_from: vec!["a.txt".into()],
                    files_from_set: true,
                    ..FilterSpec::default()
                },
            ),
            (
                "a list that names nothing",
                FilterSpec {
                    files_from_set: true,
                    ..FilterSpec::default()
                },
            ),
            (
                "lines that name nothing",
                FilterSpec {
                    files_from_unnamed: vec!["./a.txt".into()],
                    files_from_set: true,
                    ..FilterSpec::default()
                },
            ),
            (
                "a retry's exact paths",
                FilterSpec {
                    files_from: vec!["a.txt".into()],
                    files_from_set: true,
                    files_from_exact: true,
                    ..FilterSpec::default()
                },
            ),
            (
                "a retry of the source itself",
                FilterSpec {
                    files_from_root: true,
                    files_from_exact: true,
                    ..FilterSpec::default()
                },
            ),
        ]
    }

    fn mirror_open(
        role: TransferRole,
        kind: MirrorMode,
        filter: Option<FilterSpec>,
    ) -> SessionOpen {
        SessionOpen {
            initiator_role: role as i32,
            mirror_enabled: kind != MirrorMode::Off,
            mirror_kind: kind as i32,
            filter,
            ..SessionOpen::default()
        }
    }

    /// mirror-list-deletes-unlisted: a responder refuses at OPEN, on either
    /// role, an open that asks for a mirror together with a list of any
    /// kind — a `PROTOCOL_VIOLATION` in the refusal's own words, which is
    /// what an asker of an earlier build is sent. A copy with the list, and
    /// a mirror with no list (or only patterns), pass.
    #[test]
    fn an_open_that_mirrors_a_list_is_refused_on_either_role() {
        type Validator = fn(&SessionOpen) -> std::result::Result<(), SessionFault>;
        let validators: [(&str, Validator); 2] = [
            ("source", source_open_validator),
            ("destination", destination_open_validator),
        ];
        for (role, validate) in validators {
            for kind in [MirrorMode::All, MirrorMode::FilteredSubset] {
                for (what, list) in every_kind_of_list() {
                    let open = mirror_open(TransferRole::Source, kind, Some(list.clone()));
                    let fault = validate(&open).expect_err("refused at open");
                    assert_eq!(
                        fault.code,
                        session_error::Code::ProtocolViolation,
                        "{role}, {kind:?}, {what}"
                    );
                    assert_eq!(
                        fault.message,
                        MirrorListRefusal.to_string(),
                        "{role}, {kind:?}, {what}: in the refusal's words"
                    );
                    // LIST_JOBS slice 2: a copy with a retry's exact paths
                    // is taken; with a list of names it is refused at open,
                    // in the refusal's own words.
                    let exact = list.files_from_exact;
                    let copy = mirror_open(TransferRole::Source, MirrorMode::Off, Some(list));
                    if exact {
                        validate(&copy).unwrap_or_else(|f| panic!("{role}, {what}: a copy: {f}"));
                    } else {
                        let fault = validate(&copy).expect_err("a copy of a list of names");
                        assert_eq!(
                            fault.code,
                            session_error::Code::ProtocolViolation,
                            "{role}, {what}"
                        );
                        assert_eq!(
                            fault.message,
                            ListLinesRefusal.to_string(),
                            "{role}, {what}: in the refusal's words"
                        );
                    }
                }
                let patterns = FilterSpec {
                    exclude: vec!["*.tmp".into()],
                    ..FilterSpec::default()
                };
                for filter in [None, Some(patterns)] {
                    validate(&mirror_open(TransferRole::Source, kind, filter))
                        .unwrap_or_else(|f| panic!("{role}, {kind:?}: a mirror with no list: {f}"));
                }
            }
        }
    }

    /// mirror-list-deletes-unlisted: an INITIATOR given such an open — a
    /// SOURCE (push) or a DESTINATION (pull) — refuses it typed
    /// ([`MirrorListRefusal`]) before it sends a frame: the peer's end of
    /// the transport hears nothing.
    #[tokio::test]
    async fn an_initiator_refuses_to_open_a_mirror_of_a_list() {
        let tmp = tempfile::tempdir().unwrap();
        let at_once = std::time::Duration::from_secs(10);
        for (what, list) in every_kind_of_list() {
            for kind in [MirrorMode::All, MirrorMode::FilteredSubset] {
                // SOURCE initiator.
                let (ours, mut theirs) = loopback_pair();
                let cfg = SourceSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: SessionEndpoint::initiator(mirror_open(
                        TransferRole::Source,
                        kind,
                        Some(list.clone()),
                    )),
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                    instruments: SourceInstruments::default(),
                };
                let source: Arc<dyn TransferSource> =
                    Arc::new(FsTransferSource::new(tmp.path().to_path_buf()));
                // Bounded: an initiator that did not refuse would wait for a
                // peer HELLO that never comes.
                let refused = tokio::time::timeout(at_once, run_source(cfg, ours, source))
                    .await
                    .unwrap_or_else(|_| panic!("source, {kind:?}, {what}: opened a session"))
                    .expect_err(what);
                assert!(
                    refused.downcast_ref::<MirrorListRefusal>().is_some(),
                    "source, {kind:?}, {what}: {refused:#}"
                );
                assert!(
                    theirs.recv().await.unwrap_or(None).is_none(),
                    "source, {kind:?}, {what}: no frame was sent"
                );

                // DESTINATION initiator.
                let (ours, mut theirs) = loopback_pair();
                let cfg = DestinationSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: SessionEndpoint::initiator(mirror_open(
                        TransferRole::Destination,
                        kind,
                        Some(list.clone()),
                    )),
                    data_plane_host: None,
                    receiver_capacity: None,
                    instruments: DestinationInstruments::default(),
                    local_apply: None,
                };
                let refused = tokio::time::timeout(
                    at_once,
                    run_destination(
                        cfg,
                        ours,
                        DestinationTarget::Fixed(tmp.path().to_path_buf()),
                    ),
                )
                .await
                .unwrap_or_else(|_| panic!("destination, {kind:?}, {what}: opened a session"))
                .expect_err(what);
                assert!(
                    refused.downcast_ref::<MirrorListRefusal>().is_some(),
                    "destination, {kind:?}, {what}: {refused:#}"
                );
                assert!(
                    theirs.recv().await.unwrap_or(None).is_none(),
                    "destination, {kind:?}, {what}: no frame was sent"
                );
            }
        }
    }

    /// LIST_JOBS slice 2: an INITIATOR given a copy's open with a list of
    /// NAMES — a SOURCE (push) or a DESTINATION (pull) — refuses it typed
    /// ([`ListLinesRefusal`]) before it sends a frame; a list is resolved
    /// into a saved job's entries, and no session reads its lines.
    #[tokio::test]
    async fn an_initiator_refuses_to_open_a_copy_of_a_list_of_names() {
        let tmp = tempfile::tempdir().unwrap();
        let at_once = std::time::Duration::from_secs(10);
        for (what, list) in every_kind_of_list() {
            if list.files_from_exact {
                continue;
            }
            let (ours, mut theirs) = loopback_pair();
            let cfg = SourceSessionConfig {
                hello: HelloConfig::default(),
                endpoint: SessionEndpoint::initiator(mirror_open(
                    TransferRole::Source,
                    MirrorMode::Off,
                    Some(list.clone()),
                )),
                plan_options: PlanOptions::default(),
                data_plane_host: None,
                instruments: SourceInstruments::default(),
            };
            let source: Arc<dyn TransferSource> =
                Arc::new(FsTransferSource::new(tmp.path().to_path_buf()));
            let refused = tokio::time::timeout(at_once, run_source(cfg, ours, source))
                .await
                .unwrap_or_else(|_| panic!("source, {what}: opened a session"))
                .expect_err(what);
            assert!(
                refused.downcast_ref::<ListLinesRefusal>().is_some(),
                "source, {what}: {refused:#}"
            );
            assert!(
                theirs.recv().await.unwrap_or(None).is_none(),
                "source, {what}: no frame was sent"
            );
            let (ours, mut theirs) = loopback_pair();
            let cfg = DestinationSessionConfig {
                hello: HelloConfig::default(),
                endpoint: SessionEndpoint::initiator(mirror_open(
                    TransferRole::Destination,
                    MirrorMode::Off,
                    Some(list.clone()),
                )),
                data_plane_host: None,
                receiver_capacity: None,
                instruments: DestinationInstruments::default(),
                local_apply: None,
            };
            let refused = tokio::time::timeout(
                at_once,
                run_destination(
                    cfg,
                    ours,
                    DestinationTarget::Fixed(tmp.path().to_path_buf()),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("destination, {what}: opened a session"))
            .expect_err(what);
            assert!(
                refused.downcast_ref::<ListLinesRefusal>().is_some(),
                "destination, {what}: {refused:#}"
            );
            assert!(
                theirs.recv().await.unwrap_or(None).is_none(),
                "destination, {what}: no frame was sent"
            );
        }
    }

    /// EXCLUDE_CASE_MATCHING AC-10 (slice 1b): "a daemon handed such a
    /// pattern refuses at session open" — on either role. The open's
    /// filter goes through the one validation a command line's does, so a
    /// class holding a character beyond ASCII is a protocol violation at
    /// OPEN, in the words the command line uses; the advised spelling, and
    /// an open with no filter, pass.
    #[test]
    fn an_open_whose_filter_holds_a_class_beyond_ascii_is_refused_on_either_role() {
        let open_with = |exclude: &[&str], include: &[&str]| SessionOpen {
            filter: Some(FilterSpec {
                exclude: exclude.iter().map(|p| p.to_string()).collect(),
                include: include.iter().map(|p| p.to_string()).collect(),
                ..FilterSpec::default()
            }),
            ..SessionOpen::default()
        };
        type Validator = fn(&SessionOpen) -> std::result::Result<(), SessionFault>;
        let validators: [(&str, Validator); 2] = [
            ("source", source_open_validator),
            ("destination", destination_open_validator),
        ];
        for (role, validate) in validators {
            for open in [open_with(&["[aé].txt"], &[]), open_with(&[], &["[!é]x"])] {
                let fault = validate(&open).expect_err("refused at open");
                assert_eq!(fault.code, session_error::Code::ProtocolViolation, "{role}");
                assert!(
                    fault.message.contains("invalid filter")
                        && fault.message.contains("cannot work")
                        && fault.message.contains("matches one byte"),
                    "{role}: {}",
                    fault.message
                );
            }
            validate(&open_with(&["{a,é}.txt"], &["é*"])).expect("the advised spelling");
            validate(&SessionOpen::default()).expect("no filter");
        }
    }

    /// EXCLUDE_CASE_MATCHING slice 3: the case mode is a field an older
    /// peer would not know and so would ignore — reading every pattern
    /// exactly and, on a mirror, deleting what the initiator was told to
    /// keep. The contract number is what keeps that peer out, so the field
    /// and a contract of 9 or later go together.
    #[test]
    fn the_case_mode_travels_only_under_contract_9_or_later() {
        use prost::Message as _;
        let sent = FilterSpec {
            exclude: vec!["*cache".to_string()],
            ignore_case: true,
            ..FilterSpec::default()
        };
        let received = FilterSpec::decode(sent.encode_to_vec().as_slice()).unwrap();
        assert!(received.ignore_case, "the mode is on the wire");
        assert_eq!(received, sent);
        // Read at run time: the number is what a peer is told at HELLO.
        let contract = std::hint::black_box(CONTRACT_VERSION);
        assert!(
            contract >= 9,
            "a wire that carries the case mode is contract 9 or later, not {contract}"
        );
    }

    /// cr-ecm5-1: the marker that a list of exact names was given — even
    /// one holding no name — is on the wire, and the wire that carries it
    /// is contract 10 or later. A contract-9 peer discards the field and
    /// reads an empty list as none; it must be refused at HELLO, not
    /// handed the request.
    #[test]
    fn the_empty_list_marker_travels_only_under_contract_10_or_later() {
        use prost::Message as _;
        let sent = FilterSpec {
            include: vec!["*.jpg".to_string()],
            files_from_set: true,
            ..FilterSpec::default()
        };
        let bytes = sent.encode_to_vec();
        let received = FilterSpec::decode(bytes.as_slice()).unwrap();
        assert!(received.files_from_set, "the marker is on the wire");
        assert!(received.files_from.is_empty() && received.files_from_raw.is_empty());
        // Without the marker the same filter is another message: nothing
        // else in it says a list was given.
        let unmarked = FilterSpec {
            files_from_set: false,
            ..sent.clone()
        };
        assert_ne!(unmarked.encode_to_vec(), bytes);
        // Read at run time: the number is what a peer is told at HELLO.
        let contract = std::hint::black_box(CONTRACT_VERSION);
        assert!(
            contract >= 10,
            "a wire that carries the empty-list marker is contract 10 or later, not {contract}"
        );
    }

    /// cr-ecm6-3: the rule that a directory a name list does not name is
    /// never deleted (cr-ecm5-5) is the DESTINATION's, and a destination
    /// of contract 10 does not follow it. A peer that would plan other
    /// deletions for the same request is refused at HELLO: the contract
    /// is 11 or later.
    #[test]
    fn the_name_list_deletion_rule_holds_only_under_contract_11_or_later() {
        // Read at run time: the number is what a peer is told at HELLO.
        let contract = std::hint::black_box(CONTRACT_VERSION);
        assert!(
            contract >= 11,
            "a peer that plans deletions under a name list by this rule is contract 11 or \
             later, not {contract}"
        );
    }

    /// cr-ecm7-1: a listed name is its components joined by `/`, read
    /// component by component, only from contract 12 — an earlier peer
    /// sends and reads the text of a path on its own host, and is refused
    /// at HELLO like any other contract.
    #[test]
    fn a_listed_name_travels_by_its_components_only_under_contract_12_or_later() {
        // Read at run time: the number is what a peer is told at HELLO.
        let contract = std::hint::black_box(CONTRACT_VERSION);
        assert!(
            contract >= 12,
            "a peer that sends and reads listed names by component is contract 12 or later, \
             not {contract}"
        );
    }

    /// cr-ecm7-1: a list line that names no entry is reported by the
    /// source as a listed name it did not find — beside the names its
    /// scan did not enumerate, by the text it was written in. Such a line
    /// travels apart from the names; were it dropped on the way, a list
    /// made of them would run, copy nothing and report success.
    #[test]
    fn a_list_line_that_names_nothing_is_reported_as_not_found() {
        let scope: HashSet<PathBuf> = [PathBuf::from("sent.txt"), PathBuf::from("gone.txt")].into();
        let sent: HashMap<String, FileHeader> =
            [("sent.txt".to_string(), FileHeader::default())].into();
        let unnamed = vec!["./dot.txt".to_string(), "/abs.txt".to_string()];
        let sent = names_of(&sent);
        let (failures, dropped) = requested_but_unscanned(
            Some(&scope),
            &none_reread(),
            &unnamed,
            &sent,
            None,
            &[],
            None,
        );
        assert_eq!(dropped, 0);
        let reported: Vec<(&str, &str)> = failures
            .iter()
            .map(|failure| (failure.relative_path.as_str(), failure.reason.as_str()))
            .collect();
        let missing = "source: missing at retry (not found by the retry scan)";
        assert_eq!(
            reported,
            [
                ("./dot.txt", missing),
                ("/abs.txt", missing),
                ("gone.txt", missing)
            ]
        );
        // No list in force: nothing was requested.
        assert!(
            requested_but_unscanned(None, &none_reread(), &unnamed, &sent, None, &[], None)
                .0
                .is_empty()
        );
    }

    /// cr-r49-1: a list that reads no entry again.
    fn none_reread() -> HashSet<PathBuf> {
        HashSet::new()
    }

    /// The names a manifest of texts holds, for the guards that write
    /// one: each key, as the bytes of a name that is text.
    fn names_of(sent: &HashMap<String, FileHeader>) -> HashSet<Vec<u8>> {
        sent.keys().map(|text| text.clone().into_bytes()).collect()
    }

    /// cr-ecm14-1: two names of one text are two names to the account of
    /// what a retry did not find. The reviewer's case: `dup` and the byte
    /// `FF`, and `dup` and U+FFFD, both asked for; the first gone from
    /// the source, the second found — the first is reported missing, by
    /// its bytes. It was not: its text was in the manifest, the other's.
    /// And the other way round; and both found, neither is missing.
    #[cfg(unix)]
    #[test]
    fn a_name_is_not_found_because_another_of_its_text_was() {
        use std::os::unix::ffi::OsStrExt as _;
        let by_a_byte: &[u8] = b"sub/dup\xff";
        let by_the_character = "sub/dup\u{fffd}";
        let scope: HashSet<PathBuf> = [
            PathBuf::from(std::ffi::OsStr::from_bytes(by_a_byte)),
            PathBuf::from(by_the_character),
        ]
        .into();
        let missing = |found: &[&[u8]]| -> Vec<(String, Vec<u8>)> {
            let scanned: HashSet<Vec<u8>> = found.iter().map(|name| name.to_vec()).collect();
            requested_but_unscanned(Some(&scope), &none_reread(), &[], &scanned, None, &[], None)
                .0
                .into_iter()
                .map(|failure| (failure.relative_path, failure.raw_relative_path))
                .collect()
        };
        assert_eq!(
            missing(&[by_the_character.as_bytes()]),
            [(by_the_character.to_string(), by_a_byte.to_vec())],
            "the name that is not text has gone"
        );
        assert_eq!(
            missing(&[by_a_byte]),
            [(by_the_character.to_string(), Vec::new())],
            "the name that is text has gone"
        );
        assert!(missing(&[by_a_byte, by_the_character.as_bytes()]).is_empty());
        assert_eq!(missing(&[]).len(), 2);
        // A manifest entry's own name: its bytes when it is not text.
        let entry = FileHeader {
            relative_path: by_the_character.to_string(),
            raw_relative_path: Some(by_a_byte.to_vec()),
            ..FileHeader::default()
        };
        assert_eq!(own_name(&entry), by_a_byte);
        let entry = FileHeader {
            relative_path: by_the_character.to_string(),
            ..FileHeader::default()
        };
        assert_eq!(own_name(&entry), by_the_character.as_bytes());
    }

    /// cr-ecm37-2, cr-ecm38-1, manifest-key-display-text: a retry scan's
    /// failure keeps the identity the scan gave it — a vanished `dup` +
    /// U+FFFD stays a text name, as given, beside a failure of `dup` + byte
    /// `FF`, a file of that spelling: two entries, each its own.
    #[test]
    fn a_scan_failure_keeps_its_own_identity() {
        let mut contained = crate::remote::transfer::sink::SinkOutcome::default();
        let missing = crate::generated::FileFailure {
            relative_path: "dup\u{FFFD}".into(),
            reason: "source: missing at retry".into(),
            ..Default::default()
        };
        record_scan_failures(&mut contained, &[missing]);
        contained.record_failure(
            EntryName::of("dup\u{FFFD}", Some(b"dup\xff")),
            "destination: denied",
        );
        let (paths, raw, truncated) = contained.wire_failed_identities();
        assert_eq!(paths, ["dup\u{FFFD}", "dup\u{FFFD}"]);
        assert_eq!(
            raw,
            [Vec::new(), b"dup\xff".to_vec()],
            "each by its own name"
        );
        assert!(!truncated);
        assert_eq!(contained.failures[0].raw_relative_path, None);
    }

    /// cr-ecm36-4: two requested names of one text are two files: the scan's
    /// entry for one, by its bytes, is that one's reason only — the other
    /// is reported missing. Found by the text, both took the one reason.
    #[cfg(unix)]
    #[test]
    fn a_scan_entry_is_found_by_its_bytes_too() {
        use crate::remote::transfer::source::Unreadable;
        use std::os::unix::ffi::OsStrExt as _;
        let scope: HashSet<PathBuf> = [
            PathBuf::from(std::ffi::OsStr::from_bytes(b"dup\xff")),
            PathBuf::from(std::ffi::OsStr::from_bytes(b"dup\xfe")),
        ]
        .into();
        let unreadable = [Unreadable {
            path: "dup\u{FFFD}".into(),
            raw: Some(b"dup\xff".to_vec()),
            reason: "Permission denied".into(),
            kind: crate::remote::transfer::source::UnreadableKind::Subtree,
        }];
        let (missing, _) = requested_but_unscanned(
            Some(&scope),
            &none_reread(),
            &[],
            &HashSet::new(),
            None,
            &unreadable,
            None,
        );
        let reasons: HashMap<Vec<u8>, &str> = missing
            .iter()
            .map(|failure| (failure.raw_relative_path.clone(), failure.reason.as_str()))
            .collect();
        assert_eq!(
            reasons[&b"dup\xff".to_vec()],
            "source: unreadable at retry: Permission denied"
        );
        assert_eq!(
            reasons[&b"dup\xfe".to_vec()],
            "source: missing at retry (not found by the retry scan)"
        );
    }

    fn unread(
        path: &str,
        raw: Option<&[u8]>,
        kind: crate::remote::transfer::source::UnreadableKind,
    ) -> crate::remote::transfer::source::Unreadable {
        crate::remote::transfer::source::Unreadable {
            path: path.into(),
            raw: raw.map(<[u8]>::to_vec),
            reason: format!("{kind:?}"),
            kind,
        }
    }

    /// unreadable-dir-exit-0: an unscoped scan names each entry it could
    /// not read as a failure of its own, by its exact bytes where it is not
    /// text, and counts the one that names no entry. It named none: the
    /// list was a retry scan's alone, and a directory the scan could not
    /// read was no failure of the run.
    #[test]
    fn an_unscoped_scan_names_each_entry_it_could_not_read() {
        use crate::remote::transfer::source::UnreadableKind::*;
        let unreadable = [
            unread("locked", None, Subtree),
            unread("src/<a listing>", None, Unplaced),
            unread("gone.txt", None, Vanished),
            unread("dup\u{FFFD}", Some(b"dup\xff"), Subtree),
        ];
        let (failures, dropped) = requested_but_unscanned(
            None,
            &none_reread(),
            &[],
            &HashSet::new(),
            None,
            &unreadable,
            None,
        );
        let named: Vec<(&str, &[u8], &str, bool)> = failures
            .iter()
            .map(|failure| {
                (
                    failure.relative_path.as_str(),
                    failure.raw_relative_path.as_slice(),
                    failure.reason.as_str(),
                    failure.unread,
                )
            })
            .collect();
        // cr-r49-1: and each says whether it is an entry the scan could not
        // read — a directory — or a file it selected.
        assert_eq!(
            named,
            [
                ("dup\u{FFFD}", &b"dup\xff"[..], "source: Subtree", true),
                ("gone.txt", &b""[..], "source: Vanished", false),
                ("locked", &b""[..], "source: Subtree", true),
            ]
        );
        assert_eq!(dropped, 1, "the entry with no name is counted");
        // And nothing for a scan that read everything.
        assert_eq!(
            requested_but_unscanned(None, &none_reread(), &[], &HashSet::new(), None, &[], None),
            (Vec::new(), 0)
        );
    }

    /// unreadable-dir-exit-0, cr-r49-1: a retry reads a directory that could
    /// not be read again. What of it is on the manifest accounts for it;
    /// what below it still cannot be read is a failure of its own, and is
    /// read again on the next pass if it is a directory; a path a directory
    /// above it hid is said to be so, and is the exact path it is.
    #[test]
    fn a_retry_accounts_for_a_directory_by_what_it_holds() {
        use crate::remote::transfer::source::UnreadableKind::*;
        let scope: HashSet<PathBuf> = [PathBuf::from("locked"), PathBuf::from("x/y")].into();
        let reread: HashSet<PathBuf> = [PathBuf::from("locked")].into();
        let scanned: HashSet<Vec<u8>> = [b"locked/b".to_vec()].into();
        let unreadable = [
            unread("locked/deeper", None, Subtree),
            unread("locked/gone", None, Vanished),
            unread("x", None, Subtree),
            unread("elsewhere", None, Subtree),
        ];
        let (failures, dropped) = requested_but_unscanned(
            Some(&scope),
            &reread,
            &[],
            &scanned,
            None,
            &unreadable,
            None,
        );
        let named: Vec<(&str, &str, bool)> = failures
            .iter()
            .map(|failure| {
                (
                    failure.relative_path.as_str(),
                    failure.reason.as_str(),
                    failure.unread,
                )
            })
            .collect();
        assert_eq!(
            named,
            [
                ("x/y", "source: unreadable at retry: x: Subtree", false),
                (
                    "locked/deeper",
                    "source: unreadable at retry: Subtree",
                    true
                ),
                (
                    "locked/gone",
                    "source: unreadable at retry: Vanished",
                    false
                ),
            ]
        );
        assert_eq!(dropped, 0);
        // cr-r49-1: the same names in a list of names, or as exact paths:
        // nothing below one is taken, so nothing below it is accounted, and
        // what could not be read there hides nothing the list selected.
        let (failures, _) = requested_but_unscanned(
            Some(&scope),
            &none_reread(),
            &[],
            &scanned,
            None,
            &unreadable,
            None,
        );
        let named: Vec<(&str, bool)> = failures
            .iter()
            .map(|failure| (failure.relative_path.as_str(), failure.unread))
            .collect();
        assert_eq!(named, [("locked", false), ("x/y", false)]);
        // Nothing of it on the manifest: missing — unless the walk says it
        // came to it (cr-r49-4).
        let scope: HashSet<PathBuf> = [PathBuf::from("locked")].into();
        let empty = HashSet::new();
        let missing = |read: Option<&HashSet<Vec<u8>>>| {
            requested_but_unscanned(Some(&scope), &reread, &[], &empty, None, &[], read).0
        };
        assert_eq!(missing(None).len(), 1);
        assert!(missing(Some(&[b"locked".to_vec()].into())).is_empty());
        assert_eq!(
            missing(Some(&HashSet::new())).len(),
            1,
            "the walk did not come to it"
        );
    }

    /// cr-r49-4: a directory a retry reads again is judged by the walk's
    /// own account of it, and an error the walk could place nowhere counts.
    /// The reviewer's three cases: one that holds only an empty directory
    /// is read, not missing; one whose one child still cannot be read is
    /// read, and the child is the one failure; a retry with one file found
    /// and a listing error that names no entry fails once. They gave
    /// missing; two failures; none.
    #[test]
    fn a_retry_judges_a_directory_by_what_its_walk_read() {
        use crate::remote::transfer::source::UnreadableKind::*;
        let scope: HashSet<PathBuf> = [PathBuf::from("locked")].into();
        let reread = scope.clone();
        let read: HashSet<Vec<u8>> = [b"locked".to_vec()].into();
        let nothing = HashSet::new();
        let named = |unreadable: &[crate::remote::transfer::source::Unreadable]| {
            let (failures, dropped) = requested_but_unscanned(
                Some(&scope),
                &reread,
                &[],
                &nothing,
                None,
                unreadable,
                Some(&read),
            );
            let names: Vec<String> = failures
                .into_iter()
                .map(|failure| failure.relative_path)
                .collect();
            (names, dropped)
        };
        // Only an empty directory below it: nothing on the manifest.
        assert_eq!(named(&[]), (Vec::<String>::new(), 0));
        // One child still unreadable: that child alone.
        assert_eq!(
            named(&[unread("locked/inner", None, Subtree)]),
            (vec!["locked/inner".to_string()], 0)
        );
        // Itself still unreadable: itself alone.
        assert_eq!(
            named(&[unread("locked", None, Subtree)]),
            (vec!["locked".to_string()], 0)
        );
        // A file found, and an error that names no entry: counted.
        let file_scope: HashSet<PathBuf> = [PathBuf::from("found")].into();
        let found: HashSet<Vec<u8>> = [b"found".to_vec()].into();
        let (failures, dropped) = requested_but_unscanned(
            Some(&file_scope),
            &none_reread(),
            &[],
            &found,
            None,
            &[unread("src/<a listing>", None, Unplaced)],
            Some(&HashSet::new()),
        );
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(dropped, 1, "the error no entry is named for is counted");
    }

    /// cr-ecm35-8: a requested path the scan could not read is reported with
    /// the scan's own reason for it, found by the path — never another
    /// file's whose name begins as this one's does: `a (backup)`'s entry
    /// made `a`'s reason "backup) (not found".
    #[test]
    fn a_scan_entry_is_found_by_its_path_not_a_prefix() {
        use crate::remote::transfer::source::Unreadable;
        let scope: HashSet<PathBuf> = [PathBuf::from("a"), PathBuf::from("b")].into();
        let unreadable = [
            Unreadable {
                path: "a (backup)".into(),
                raw: None,
                reason: "not found".into(),
                kind: crate::remote::transfer::source::UnreadableKind::Vanished,
            },
            Unreadable {
                path: "b".into(),
                raw: None,
                reason: "Permission denied".into(),
                kind: crate::remote::transfer::source::UnreadableKind::Subtree,
            },
        ];
        let (missing, _) = requested_but_unscanned(
            Some(&scope),
            &none_reread(),
            &[],
            &HashSet::new(),
            None,
            &unreadable,
            None,
        );
        let reasons: HashMap<&str, &str> = missing
            .iter()
            .map(|failure| (failure.relative_path.as_str(), failure.reason.as_str()))
            .collect();
        assert_eq!(
            reasons["a"],
            "source: missing at retry (not found by the retry scan)"
        );
        assert_eq!(
            reasons["b"],
            "source: unreadable at retry: Permission denied"
        );
    }

    /// cr-ecm13-3: a requested name that is not text, and was not found,
    /// is reported with its bytes — the retry after it asks by them.
    #[cfg(unix)]
    #[test]
    fn a_requested_name_that_is_not_text_is_reported_missing_by_its_bytes() {
        use std::os::unix::ffi::OsStrExt as _;
        let scope: HashSet<PathBuf> = [
            PathBuf::from(std::ffi::OsStr::from_bytes(b"sub/dup\xff")),
            PathBuf::from("plain.txt"),
        ]
        .into();
        let (missing, dropped) = requested_but_unscanned(
            Some(&scope),
            &none_reread(),
            &[],
            &HashSet::new(),
            None,
            &[],
            None,
        );
        assert_eq!(dropped, 0);
        let by_text: HashMap<&str, &[u8]> = missing
            .iter()
            .map(|failure| {
                (
                    failure.relative_path.as_str(),
                    failure.raw_relative_path.as_slice(),
                )
            })
            .collect();
        assert_eq!(by_text.len(), 2);
        assert_eq!(by_text["sub/dup\u{fffd}"], b"sub/dup\xff");
        assert_eq!(by_text["plain.txt"], b"");
    }

    /// cr-ecm12-1: a list of exact paths has no name for a source that is
    /// one file; a list of names has the file's own.
    #[test]
    fn only_a_list_of_names_calls_a_single_file_by_its_name() {
        let root = Path::new("/srv/data/Report.txt");
        assert_eq!(sole_name_of(root, false).as_deref(), Some("Report.txt"));
        assert_eq!(sole_name_of(root, true), None);
        // So a child of that name stays missing though the source itself
        // was sent, under a list of exact paths.
        let scope: HashSet<PathBuf> = [PathBuf::from("Report.txt")].into();
        let sent: HashMap<String, FileHeader> = [(String::new(), FileHeader::default())].into();
        let sent = names_of(&sent);
        let missing = |exact: bool| {
            requested_but_unscanned(
                Some(&scope),
                &none_reread(),
                &[],
                &sent,
                sole_name_of(root, exact).as_deref(),
                &[],
                None,
            )
            .0
            .len()
        };
        assert_eq!((missing(false), missing(true)), (0, 1));
    }

    /// cr-ecm11-1: a retry lists the source ITSELF by the empty path —
    /// the path its one file is sent under. Sent, it is accounted for;
    /// not sent — the source is a directory now — it is reported missing
    /// under that same path, whatever else was sent.
    #[test]
    fn the_source_itself_is_missing_unless_it_was_sent() {
        let scope: HashSet<PathBuf> = [PathBuf::new()].into();
        let missing = |sent: &[&str], sole: Option<&str>| -> Vec<(String, String)> {
            let sent: HashMap<String, FileHeader> = sent
                .iter()
                .map(|path| (path.to_string(), FileHeader::default()))
                .collect();
            requested_but_unscanned(
                Some(&scope),
                &none_reread(),
                &[],
                &names_of(&sent),
                sole,
                &[],
                None,
            )
            .0
            .into_iter()
            .map(|failure| (failure.relative_path, failure.reason))
            .collect()
        };
        assert!(missing(&[""], Some("Report.txt")).is_empty());
        let not_found = "source: missing at retry (not found by the retry scan)".to_string();
        for sent in [&[][..], &["Report.txt"][..]] {
            assert_eq!(
                missing(sent, Some("Report.txt")),
                [(String::new(), not_found.clone())],
                "{sent:?}"
            );
        }
    }

    /// cr-ecm9-3: a source that is one file is sent under the empty path
    /// and listed by its own name; listed and sent, it is not missing.
    /// What else the list names still is.
    #[test]
    fn the_one_file_of_a_single_file_source_is_not_missing_when_it_was_sent() {
        let scope: HashSet<PathBuf> =
            [PathBuf::from("Report.txt"), PathBuf::from("other.txt")].into();
        let sent: HashMap<String, FileHeader> = [(String::new(), FileHeader::default())].into();
        let missing = |sole: Option<&str>, sent: &HashMap<String, FileHeader>| -> Vec<String> {
            requested_but_unscanned(
                Some(&scope),
                &none_reread(),
                &[],
                &names_of(sent),
                sole,
                &[],
                None,
            )
            .0
            .into_iter()
            .map(|failure| failure.relative_path)
            .collect()
        };
        assert_eq!(missing(Some("Report.txt"), &sent), ["other.txt"]);
        // Another name is another file; and a source that sent nothing
        // under the empty path sent no such file.
        assert_eq!(
            missing(Some("report.txt"), &sent),
            ["Report.txt", "other.txt"]
        );
        assert_eq!(missing(None, &sent), ["Report.txt", "other.txt"]);
        assert_eq!(
            missing(Some("Report.txt"), &HashMap::new()),
            ["Report.txt", "other.txt"]
        );
    }

    /// EXCLUDE_CASE_MATCHING slice 3 (contract 9): an open's filter is
    /// validated in the case mode it carries, on either role. A pattern
    /// nested as deep as the compiler takes as written is one level too
    /// deep once widened: the same open is accepted without the mode and
    /// refused with it, at OPEN — before a file is read or a name deleted.
    #[test]
    fn an_open_is_validated_in_the_case_mode_it_carries() {
        let nested = |depth: usize| format!("{}s{}", "{".repeat(depth), "}".repeat(depth));
        let open_with = |pattern: String, ignore_case: bool| SessionOpen {
            filter: Some(FilterSpec {
                exclude: vec!["*.cfg".to_string(), pattern],
                ignore_case,
                ..FilterSpec::default()
            }),
            ..SessionOpen::default()
        };
        let deepest = (1..2000)
            .take_while(|&depth| source_open_validator(&open_with(nested(depth), false)).is_ok())
            .last()
            .expect("one level compiles");
        type Validator = fn(&SessionOpen) -> std::result::Result<(), SessionFault>;
        let validators: [(&str, Validator); 2] = [
            ("source", source_open_validator),
            ("destination", destination_open_validator),
        ];
        for (role, validate) in validators {
            validate(&open_with(nested(deepest), false))
                .unwrap_or_else(|fault| panic!("{role}, as written: {}", fault.message));
            let fault = validate(&open_with(nested(deepest), true)).expect_err("widened");
            assert_eq!(fault.code, session_error::Code::ProtocolViolation, "{role}");
            assert!(
                fault
                    .message
                    .contains("cannot be compiled with --ignore-case"),
                "{role}: {}",
                fault.message
            );
            // An ordinary pattern passes in either mode.
            validate(&open_with("*cache".to_string(), true)).expect("an ordinary pattern");
        }
    }

    #[cfg(not(windows))]
    struct WindowsMetadataInjectingSource {
        inner: FsTransferSource,
    }

    #[cfg(not(windows))]
    #[async_trait::async_trait]
    impl TransferSource for WindowsMetadataInjectingSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(64);
            let task = tokio::spawn(async move {
                while let Some(mut header) = inner_rx.recv().await {
                    // As a Windows source does, for every regular file
                    // (TREE_FIDELITY slice 3: a directory carries none; slice
                    // 5: nor does a link).
                    if crate::entry_kind::has_payload(&header) {
                        header.windows_metadata = Some(crate::generated::WindowsFileMetadata {
                            file_attributes: 0x20,
                            named_streams: Vec::new(),
                        });
                    }
                    if tx.send(header).await.is_err() {
                        break;
                    }
                }
            });
            scan.add_auxiliary(task);
            (rx, scan)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    #[cfg(not(windows))]
    async fn run_windows_metadata_policy_session(
        src_root: &Path,
        dst_root: &Path,
        drop_windows_metadata: bool,
    ) -> (Result<TransferSummary>, Result<DestinationOutcome>) {
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            compare_mode: ComparisonMode::IgnoreTimes as i32,
            in_stream_bytes: true,
            drop_windows_metadata,
            ..Default::default()
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let destination_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let source: Arc<dyn TransferSource> = Arc::new(WindowsMetadataInjectingSource {
            inner: FsTransferSource::new(src_root.to_path_buf()),
        });
        let (source_transport, destination_transport) = loopback_pair();
        tokio::join!(
            run_source(source_cfg, source_transport, source),
            run_destination(
                destination_cfg,
                destination_transport,
                DestinationTarget::Fixed(dst_root.to_path_buf())
            )
        )
    }

    #[test]
    fn windows_metadata_difference_overrides_an_ordinary_skip() {
        // pfc-6 adapted the divergence argument from a bool to the
        // three-way `DestinationMetadataVerdict`: a STREAM divergence is
        // the case that still overrides the skip with a full transfer,
        // which is what this pin has always been about.
        assert_eq!(
            finalize_need_verdict(
                FileStatus::Unchanged,
                Some(1),
                DestinationMetadataVerdict::Streams
            ),
            DiffVerdict::Settled(NeedVerdict::Transfer {
                resume_eligible: true,
            })
        );
        assert_eq!(
            finalize_need_verdict(
                FileStatus::Unchanged,
                Some(0),
                DestinationMetadataVerdict::Streams
            ),
            DiffVerdict::Settled(NeedVerdict::Transfer {
                resume_eligible: false,
            })
        );
        assert_eq!(
            finalize_need_verdict(
                FileStatus::Unchanged,
                Some(1),
                DestinationMetadataVerdict::Converged
            ),
            DiffVerdict::Settled(NeedVerdict::Skip)
        );
        assert_eq!(
            finalize_need_verdict(
                FileStatus::SkippedExisting,
                Some(1),
                DestinationMetadataVerdict::Streams
            ),
            DiffVerdict::Settled(NeedVerdict::Skip)
        );
    }

    /// pfc-6: the diff SPLITS the divergence. Attributes-only asks for the
    /// in-place repair; streams still take the payload; a converged compare
    /// — the pfc-1 synthesized-HIDDEN tolerance included, which reports
    /// `Converged` — asks for nothing, so no repair can loop every session.
    #[test]
    fn attributes_only_divergence_asks_for_repair_not_a_transfer() {
        assert_eq!(
            finalize_need_verdict(
                FileStatus::Unchanged,
                Some(4096),
                DestinationMetadataVerdict::AttributesOnly
            ),
            DiffVerdict::RepairAttributes {
                resume_eligible: true
            }
        );
        // The degradation must be byte-identical to the pre-pfc-6 verdict,
        // resume eligibility included.
        assert_eq!(
            finalize_need_verdict(
                FileStatus::Unchanged,
                Some(0),
                DestinationMetadataVerdict::AttributesOnly
            ),
            DiffVerdict::RepairAttributes {
                resume_eligible: false
            }
        );
        // A file that must transfer anyway is never a repair candidate: its
        // attributes land with its bytes.
        for status in [FileStatus::Modified, FileStatus::New] {
            assert!(matches!(
                finalize_need_verdict(
                    status,
                    Some(4096),
                    DestinationMetadataVerdict::AttributesOnly
                ),
                DiffVerdict::Settled(NeedVerdict::Transfer { .. })
            ));
        }
    }

    /// pfc-6: a converged repair skips the file and counts it; a FAILED
    /// repair degrades to the full transfer it would have been before this
    /// slice and counts nothing — never a new error path out of the diff.
    #[test]
    fn failed_attribute_repair_degrades_to_a_full_transfer() {
        let repaired = AtomicU64::new(0);
        assert_eq!(
            resolve_attribute_repair(Path::new("dest/tool.exe"), true, &repaired, || Ok(())),
            NeedVerdict::Skip
        );
        assert_eq!(repaired.load(Ordering::Relaxed), 1);

        assert_eq!(
            resolve_attribute_repair(Path::new("dest/tool.exe"), true, &repaired, || Err(
                eyre::eyre!("access denied setting Windows attributes")
            )),
            NeedVerdict::Transfer {
                resume_eligible: true
            }
        );
        assert_eq!(
            resolve_attribute_repair(Path::new("dest/empty.bin"), false, &repaired, || Err(
                eyre::eyre!("access denied setting Windows attributes")
            )),
            NeedVerdict::Transfer {
                resume_eligible: false
            }
        );
        assert_eq!(
            repaired.load(Ordering::Relaxed),
            1,
            "a failed repair is not a repaired file"
        );
    }

    /// dest-link-out-ends-run, at the diff: a manifest entry whose place at
    /// the destination is a link out of it is refused AS THAT ENTRY — an
    /// `EntryRefused`, told by its type, with its kind — and a diffed chunk
    /// holding it grants its siblings and refuses it alone; a path the peer
    /// sent that is itself hostile stays a protocol violation that ends the
    /// session.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_diff_refuses_an_entry_behind_a_link_out_and_no_other() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target.txt"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.join("target.txt"), dst.join("f.txt")).unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
        let header = |name: &str| FileHeader {
            relative_path: name.into(),
            size: 3,
            mtime_seconds: 0,
            permissions: 0,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        };
        let repair = || AttributeRepair {
            enabled: true,
            repaired: AtomicU64::new(0),
            left_listed: false,
            kept: std::sync::Mutex::new(Vec::new()),
            uncompared: std::sync::Mutex::new(Vec::new()),
            phase_probe: LocalPhaseProbe::disabled(),
            claims: Arc::default(),
            clashes: std::sync::Mutex::new(Vec::new()),
            link_clashes: std::sync::Mutex::new(Vec::new()),
            retry_places: None,
            refused: std::sync::Mutex::new(Vec::new()),
            folds: None,
            containment: Default::default(),
        };
        let needs = |name: &str| {
            destination_needs(
                &header(name),
                &dst,
                Some(&canonical),
                &CompareOptions::default(),
                &AtomicBool::new(false),
                &repair(),
                &dir_stat::DirStatCache::default(),
            )
        };

        let refused = needs("f.txt")
            .expect_err("the link stands in the way")
            .downcast::<EntryRefused>()
            .unwrap_or_else(|other| panic!("not the entry's refusal: {other:#}"));
        assert_eq!(
            refused.uncontained.kind,
            crate::path_safety::UncontainedKind::LeadsOutside
        );
        assert!(
            refused
                .reason
                .starts_with("`f.txt` at the destination is a link that leads outside"),
            "{}",
            refused.reason
        );

        // The peer's own hostile path: the session's protocol violation.
        let hostile = needs("../evil.txt").expect_err("a hostile path");
        assert!(
            hostile.downcast_ref::<EntryRefused>().is_none(),
            "{hostile:#}"
        );
        assert_eq!(
            hostile
                .downcast_ref::<SessionFault>()
                .map(|fault| fault.code),
            Some(session_error::Code::ProtocolViolation),
            "{hostile:#}"
        );

        // One chunk: the sibling is needed, the entry behind the link is
        // refused alone, and the chunk does not fail.
        let diffed = diff_chunk_verdicts(
            vec![header("f.txt"), header("g.txt")],
            &dst,
            Some(&canonical),
            &CompareOptions::default(),
            &Arc::new(repair()),
            &Arc::new(dir_stat::DirStatCache::default()),
            None,
        )
        .await
        .expect("one entry's refusal is not the chunk's");
        assert_eq!(
            diffed
                .needed
                .iter()
                .map(|(header, _)| header.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["g.txt"]
        );
        assert_eq!(
            diffed
                .refused
                .iter()
                .map(|(header, _)| header.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["f.txt"]
        );
        assert_eq!(
            std::fs::read(outside.join("target.txt")).unwrap(),
            b"outside"
        );
    }

    /// diff-resolve-uncached: the comparison resolves each entry's place
    /// through the session's containment cache, when it has one — so a tree
    /// of real directories, those there and those not yet, with the files
    /// in them, costs the one walk of its root (once for each checker that
    /// meets it unproven at once, where a checker pool runs it) — and each
    /// verdict is the one it had: a directory to make, one up to date, a
    /// file to send. Resolved alone, each entry walked from the filesystem's
    /// root, and a place not there yet once more for each part of it
    /// missing. The session gives its wire carrier's comparison the writers'
    /// cache ([`TransferSink::containment`]); here, one told the root is held.
    #[tokio::test]
    async fn the_comparison_resolves_each_place_through_the_sessions_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(dst.join("there")).unwrap();
        std::fs::write(dst.join("there/f"), b"other bytes").unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
        let file = |name: &str| FileHeader {
            relative_path: name.into(),
            size: 3,
            ..Default::default()
        };
        let chunk = || {
            let mut chunk = Vec::new();
            for at in 0..40 {
                chunk.push(crate::entry_kind::directory_header(
                    format!("new{at}/deeper"),
                    None,
                ));
                chunk.push(crate::entry_kind::directory_header(
                    format!("new{at}"),
                    None,
                ));
                chunk.push(file(&format!("new{at}/deeper/h")));
            }
            chunk.push(crate::entry_kind::directory_header("there".into(), None));
            chunk.push(file("there/f"));
            chunk.push(file("there/g"));
            chunk
        };
        let pool = crate::transfer_session::checkers::CheckerPool::new(4).expect("pool");
        for pool in [None, Some(&pool)] {
            let repair = Arc::new(AttributeRepair {
                enabled: true,
                repaired: AtomicU64::new(0),
                left_listed: false,
                kept: std::sync::Mutex::new(Vec::new()),
                uncompared: std::sync::Mutex::new(Vec::new()),
                phase_probe: LocalPhaseProbe::disabled(),
                claims: Arc::default(),
                clashes: std::sync::Mutex::new(Vec::new()),
                link_clashes: std::sync::Mutex::new(Vec::new()),
                retry_places: None,
                refused: std::sync::Mutex::new(Vec::new()),
                folds: None,
                containment: Some(Arc::new(
                    crate::path_safety::ContainedPathCache::beneath_a_held_root(),
                )),
            });
            let diffed = diff_chunk_verdicts(
                chunk(),
                &dst,
                Some(&canonical),
                &CompareOptions::default(),
                &repair,
                &Arc::new(dir_stat::DirStatCache::default()),
                pool,
            )
            .await
            .expect("the chunk is diffed");
            let pooled = pool.is_some();
            // Checkers that meet the root unproven at once each walk it once.
            let most = if pooled { 4 } else { 1 };
            let walks = repair.containment.as_ref().expect("a cache").walks();
            assert!(
                (1..=most).contains(&walks),
                "pooled {pooled}: the root's walk, once for each checker at most: {walks}"
            );
            assert!(
                diffed.refused.is_empty(),
                "pooled {pooled}: {:?}",
                diffed.refused
            );
            assert_eq!(diffed.directories.len(), 80, "pooled {pooled}");
            assert_eq!(diffed.needed.len(), 42, "pooled {pooled}");
        }
    }

    /// checker-dial-cheap-checks: a chunk is checked in ONE dispatch onto the
    /// pool, cut into at most `limit` lanes — so a slow destination's checks
    /// still run `limit` at once, and no more — and each verdict comes back
    /// at its entry's place. A dispatch for each `limit` checks (~31 µs each)
    /// cost the local carrier more than its checks once they were cheap, and
    /// the dial read it as the destination's.
    #[tokio::test]
    async fn a_chunk_is_one_dispatch_onto_the_pool_and_at_most_limit_checks_run_at_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
        let chunk: Vec<FileHeader> = (0..64)
            .map(|at| FileHeader {
                relative_path: format!("f{at:02}"),
                size: 3,
                ..Default::default()
            })
            .collect();
        // A destination whose every look is a round trip: each check waits.
        let (in_flight, peak) = (
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let (in_flight, peak) = (Arc::clone(&in_flight), Arc::clone(&peak));
            Arc::new(move || {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(5));
                in_flight.fetch_sub(1, Ordering::SeqCst);
            })
        };
        AS_EACH_ENTRY_IS_COMPARED
            .lock()
            .unwrap()
            .push((dst.clone(), hook));
        struct Cleared(PathBuf);
        impl Drop for Cleared {
            fn drop(&mut self) {
                if let Ok(mut hooks) = AS_EACH_ENTRY_IS_COMPARED.lock() {
                    hooks.retain(|(under, _)| under != &self.0);
                }
            }
        }
        let _seam = Cleared(dst.clone());
        // A pool pinned to eight, where the limit is the pool's size; and one
        // whose dial starts below the threads it owns, as every real run's
        // does — there "at most `limit` at once" is not "at most the pool":
        // cut into a lane for each entry, the first case stayed green.
        for requested in [8, 0] {
            let pool =
                crate::transfer_session::checkers::CheckerPool::new(requested).expect("pool");
            let limit = pool.limit();
            if requested == 0 {
                assert!(
                    limit < pool.threads(),
                    "the dial starts below its pool's {} threads: {limit}",
                    pool.threads()
                );
            }
            peak.store(0, Ordering::SeqCst);
            let repair = Arc::new(AttributeRepair {
                enabled: true,
                repaired: AtomicU64::new(0),
                left_listed: false,
                kept: std::sync::Mutex::new(Vec::new()),
                uncompared: std::sync::Mutex::new(Vec::new()),
                phase_probe: LocalPhaseProbe::disabled(),
                claims: Arc::default(),
                clashes: std::sync::Mutex::new(Vec::new()),
                link_clashes: std::sync::Mutex::new(Vec::new()),
                retry_places: None,
                refused: std::sync::Mutex::new(Vec::new()),
                folds: None,
                containment: Some(Arc::new(
                    crate::path_safety::ContainedPathCache::beneath_a_held_root(),
                )),
            });
            let diffed = diff_chunk_verdicts(
                chunk.clone(),
                &dst,
                Some(&canonical),
                &CompareOptions::default(),
                &repair,
                &Arc::new(dir_stat::DirStatCache::default()),
                Some(&pool),
            )
            .await
            .expect("the chunk is diffed");
            assert_eq!(pool.installs(), 1, "one dispatch for the chunk");
            assert_eq!(
            peak.load(Ordering::SeqCst),
            limit,
            "requested {requested}: the slow destination's checks ran the dial's limit at once, and no more"
        );
            let needed: Vec<&str> = diffed
                .needed
                .iter()
                .map(|(header, _)| header.relative_path.as_str())
                .collect();
            let expected: Vec<String> = (0..64).map(|at| format!("f{at:02}")).collect();
            assert_eq!(needed, expected, "each verdict at its entry's place");
        }
    }

    /// TRANSFER_RULINGS T2 (a dry run): of the names a dry run would make
    /// where nothing stands, two in one folder that differ only in case —
    /// the Unicode simple case fold, the Kelvin sign and `k` among them — are
    /// noted, the first pair named and the rest counted; names in two
    /// folders, or the same name twice, are not.
    #[test]
    fn a_dry_run_notes_names_that_differ_only_in_case() {
        use crate::claims::EntryName;
        let mut folds = UnseenFolds::default();
        for name in ["d/Report.txt", "e/report.txt", "Report.txt", "Report.txt"] {
            folds.note(EntryName::of(name, None));
        }
        assert_eq!(folds.clash(), None);
        folds.note(EntryName::of("d/report.txt", None));
        assert_eq!(
            folds.clash(),
            Some(UnseenClash {
                first: EntryName::of("d/Report.txt", None),
                second: EntryName::of("d/report.txt", None),
                more: 0,
            })
        );
        folds.note(EntryName::of("d/REPORT.txt", None));
        folds.note(EntryName::of("\u{212a}elvin", None));
        folds.note(EntryName::of("kelvin", None));
        assert_eq!(folds.clash().as_ref().map(|clash| clash.more), Some(2));
        assert_eq!(fold_case("Σίσυφος"), fold_case("σίσυφοσ"));
    }

    /// tr-t2d, found by its own gate: the checkers run side by side, so the
    /// order names are noted in is not the tree's — and the note named its
    /// pair in either order, run by run (the guard with the real binary
    /// failed four runs in ten). What is said is settled by the names: the
    /// pair that comes first by name, the lesser of the two first, whatever
    /// order they were met in.
    #[test]
    fn a_dry_runs_note_is_the_same_whatever_order_the_names_were_met_in() {
        use crate::claims::EntryName;
        let names = [
            "b/x",
            "b/X",
            "report.txt",
            "Report.txt",
            "REPORT.txt",
            "a/k",
            "a/K",
        ];
        let said = |order: &[usize]| {
            let mut folds = UnseenFolds::default();
            for &at in order {
                folds.note(EntryName::of(names[at], None));
            }
            folds.clash()
        };
        let expected = Some(UnseenClash {
            first: EntryName::of("REPORT.txt", None),
            second: EntryName::of("Report.txt", None),
            more: 3,
        });
        assert_eq!(said(&[0, 1, 2, 3, 4, 5, 6]), expected);
        assert_eq!(said(&[6, 5, 4, 3, 2, 1, 0]), expected);
        assert_eq!(said(&[3, 6, 0, 2, 5, 1, 4]), expected);
        assert_eq!(
            said(&[1, 0, 3, 2]).map(|clash| (clash.first.text, clash.second.text)),
            Some(("Report.txt".to_string(), "report.txt".to_string()))
        );
    }

    /// TRANSFER_RULINGS T2 (a later retry): the diff holds each entry a
    /// retry sends to what the run it retries found at its place — whatever
    /// the comparison says: a place found empty, now taken, is refused (in
    /// doubt it stays failed) and the entry is not needed; a place another
    /// name's file held is that clash; an empty place is made by its writer
    /// (`Make`); the entry's own file is written only while it stands
    /// (`File`). Under `--ignore-existing` what stands there is passed over
    /// as in any run — but a place another name's file held is still the
    /// clash. An entry the retry does not list is held to nothing.
    #[test]
    fn a_retrys_diff_holds_each_entry_to_what_its_run_found() {
        use crate::claims::{EntryName, Place, PlaceRule, RetryPlaces};
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in ["came.txt", "theirs.txt", "own.txt", "free.txt"] {
            std::fs::write(tmp.path().join(name), b"stands there").unwrap();
        }
        let own =
            crate::claims::identity_of(&std::fs::metadata(tmp.path().join("own.txt")).unwrap());
        let mut places = RetryPlaces::new();
        places.insert(EntryName::of("came.txt", None), Some(Place::Empty));
        places.insert(
            EntryName::of("theirs.txt", None),
            Some(Place::OtherName(EntryName::of("Theirs.txt", None))),
        );
        places.insert(EntryName::of("own.txt", None), Some(Place::Own(own)));
        places.insert(EntryName::of("gone.txt", None), Some(Place::Empty));
        let places = Arc::new(places);
        let header = |name: &str| FileHeader {
            relative_path: name.into(),
            size: 99,
            mtime_seconds: 1_700_000_000,
            permissions: 0o644,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        };
        for ignore_existing in [false, true] {
            let repair = AttributeRepair {
                enabled: true,
                repaired: AtomicU64::new(0),
                left_listed: false,
                kept: std::sync::Mutex::new(Vec::new()),
                uncompared: std::sync::Mutex::new(Vec::new()),
                phase_probe: LocalPhaseProbe::disabled(),
                claims: Arc::default(),
                clashes: std::sync::Mutex::new(Vec::new()),
                link_clashes: std::sync::Mutex::new(Vec::new()),
                retry_places: Some(Arc::clone(&places)),
                refused: std::sync::Mutex::new(Vec::new()),
                folds: None,
                containment: Default::default(),
            };
            let opts = CompareOptions {
                ignore_existing,
                ..CompareOptions::default()
            };
            let needs = |name: &str| {
                destination_needs(
                    &header(name),
                    tmp.path(),
                    None,
                    &opts,
                    &AtomicBool::new(false),
                    &repair,
                    &dir_stat::DirStatCache::default(),
                )
                .expect("a verdict")
            };
            let came = needs("came.txt");
            let theirs = needs("theirs.txt");
            assert_eq!(theirs, NeedVerdict::Skip, "{ignore_existing}");
            assert_eq!(
                repair.clashes.lock().unwrap().clone(),
                vec![crate::claims::SameFile {
                    name: EntryName::of("theirs.txt", None),
                    other: EntryName::of("Theirs.txt", None),
                }],
                "ignore_existing {ignore_existing}: the clash, not a file passed over"
            );
            assert_eq!(came, NeedVerdict::Skip, "{ignore_existing}");
            let refused: Vec<String> = repair
                .refused
                .lock()
                .unwrap()
                .iter()
                .map(|refused| refused.name.text.clone())
                .collect();
            if ignore_existing {
                assert!(
                    refused.is_empty(),
                    "passed over, as in any run: {refused:?}"
                );
                continue;
            }
            assert_eq!(refused, vec!["came.txt".to_string()]);
            assert!(matches!(needs("gone.txt"), NeedVerdict::Transfer { .. }));
            assert_eq!(
                repair.claims.rule(&EntryName::of("gone.txt", None)),
                Some(PlaceRule::Make)
            );
            assert!(matches!(needs("own.txt"), NeedVerdict::Transfer { .. }));
            #[cfg(unix)]
            assert_eq!(
                repair.claims.rule(&EntryName::of("own.txt", None)),
                own.map(PlaceRule::File)
            );
            assert!(matches!(needs("free.txt"), NeedVerdict::Transfer { .. }));
            assert_eq!(repair.claims.rule(&EntryName::of("free.txt", None)), None);
        }
    }

    /// TREE_FIDELITY D7, D8 (slice 5): a link's comparison, by what stands at
    /// its name, looked at itself: nothing — made; a link holding its target
    /// — accepted, and claimed under its name; one holding another, or a file
    /// — replaced, by which it is; a directory — in the way; a file another
    /// name of this run holds — that clash. Under `--ignore-existing` all that
    /// stands is kept, a directory still in the way. A retry holds the link
    /// to what its run found: a place another name's entry held, still
    /// occupied, is that clash.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_links_comparison_replaces_accepts_or_refuses_by_what_stands() {
        use crate::claims::{EntryName, Place, RetryPlaces};
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::os::unix::fs::symlink("t", root.join("same")).unwrap();
        std::os::unix::fs::symlink("other", root.join("differs")).unwrap();
        std::fs::write(root.join("file"), b"f").unwrap();
        std::fs::create_dir(root.join("dir")).unwrap();
        std::fs::write(root.join("theirs"), b"another name's").unwrap();
        std::fs::write(root.join("retried"), b"another name's, a run ago").unwrap();
        let identity = |name: &str| {
            let found = std::fs::symlink_metadata(root.join(name)).unwrap();
            (found.dev(), found.ino())
        };
        let mut places = RetryPlaces::new();
        places.insert(
            EntryName::of("retried", None),
            Some(Place::OtherName(EntryName::of("RETRIED", None))),
        );
        let places = Arc::new(places);
        for ignore_existing in [false, true] {
            let repair = AttributeRepair {
                enabled: true,
                repaired: AtomicU64::new(0),
                left_listed: false,
                kept: std::sync::Mutex::new(Vec::new()),
                uncompared: std::sync::Mutex::new(Vec::new()),
                phase_probe: LocalPhaseProbe::disabled(),
                claims: Arc::default(),
                clashes: std::sync::Mutex::new(Vec::new()),
                link_clashes: std::sync::Mutex::new(Vec::new()),
                retry_places: Some(Arc::clone(&places)),
                refused: std::sync::Mutex::new(Vec::new()),
                folds: None,
                containment: Default::default(),
            };
            repair
                .claims
                .claim(Some(identity("theirs")), &EntryName::of("THEIRS", None))
                .unwrap();
            let opts = CompareOptions {
                ignore_existing,
                ..CompareOptions::default()
            };
            let needs = |name: &str| {
                destination_needs(
                    &crate::link::header(
                        name.into(),
                        None,
                        b"t".to_vec(),
                        crate::generated::LinkPointsTo::NotKnown,
                    ),
                    root,
                    None,
                    &opts,
                    &AtomicBool::new(false),
                    &repair,
                    &dir_stat::DirStatCache::default(),
                )
                .expect("a verdict")
            };
            let what = format!("ignore_existing {ignore_existing}");
            assert_eq!(needs("absent"), NeedVerdict::MakeLink(None), "{what}");
            assert_eq!(needs("same"), NeedVerdict::Skip, "{what}");
            assert_eq!(
                repair.claims.holder(identity("same")),
                Some(EntryName::of("same", None)),
                "{what}: accepted, and claimed"
            );
            assert_eq!(
                needs("dir"),
                NeedVerdict::InTheWay(InTheWay::Directory),
                "{what}"
            );
            assert_eq!(needs("retried"), NeedVerdict::Skip, "{what}");
            assert_eq!(needs("theirs"), NeedVerdict::Skip, "{what}");
            let (differs, file) = (needs("differs"), needs("file"));
            if ignore_existing {
                assert_eq!((differs, file), (NeedVerdict::Skip, NeedVerdict::Skip));
            } else {
                assert_eq!(
                    (differs, file),
                    (
                        NeedVerdict::MakeLink(Some(crate::link::Replaced {
                            identity: identity("differs"),
                            link: true,
                        })),
                        NeedVerdict::MakeLink(Some(crate::link::Replaced {
                            identity: identity("file"),
                            link: false,
                        })),
                    ),
                    "{what}"
                );
            }
            let clashes: Vec<(EntryName, EntryName)> = repair
                .link_clashes
                .lock()
                .unwrap()
                .iter()
                .map(|clash| (clash.name.clone(), clash.other.clone()))
                .collect();
            assert_eq!(
                clashes,
                vec![
                    (
                        EntryName::of("retried", None),
                        EntryName::of("RETRIED", None)
                    ),
                    (EntryName::of("theirs", None), EntryName::of("THEIRS", None)),
                ],
                "{what}"
            );
        }
    }

    /// TREE_FIDELITY D8 (slice 5): the way a mirror keeps is read beneath the
    /// root held — each look and each link's target in the directory held —
    /// never from the root's path again, which names another directory now:
    /// `report -> middle -> backing` keeps `middle` and `backing`. By the
    /// path, the way read was the other directory's.
    #[cfg(unix)]
    #[test]
    fn the_way_kept_is_read_beneath_the_root_held_never_from_its_path_again() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::os::unix::fs::symlink("middle", dst.join("report")).unwrap();
        std::os::unix::fs::symlink("backing", dst.join("middle")).unwrap();
        std::fs::write(dst.join("backing"), b"delivered").unwrap();
        let held = crate::rooted::SourceRoot::hold(&dst);
        std::fs::rename(&dst, tmp.path().join("held")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::os::unix::fs::symlink("elsewhere", dst.join("report")).unwrap();
        std::os::unix::fs::symlink("backing", dst.join("middle")).unwrap();
        let mut plan = crate::mirror_planner::MirrorDeletionPlan {
            files: vec![dst.join("middle"), dst.join("backing")],
            dirs: Vec::new(),
            kept_links: vec![dst.join("report")],
        };
        keep_the_way(
            &mut plan,
            &dst,
            None,
            Some(&held),
            &crate::claims::DestinationClaims::new(),
            true,
        );
        assert!(plan.files.is_empty(), "the way kept: {plan:?}");
    }

    #[cfg(not(windows))]
    #[test]
    fn unsupported_windows_metadata_is_rejected_before_resume_grant() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let partial = tmp.path().join("partial.bin");
        std::fs::write(&partial, b"existing partial").expect("write partial");
        let before = std::fs::read(&partial).expect("read partial");
        let header = FileHeader {
            relative_path: "partial.bin".into(),
            size: before.len() as u64 + 10,
            mtime_seconds: 0,
            permissions: 0,
            checksum: Vec::new(),
            windows_metadata: Some(crate::generated::WindowsFileMetadata {
                file_attributes: 0x20,
                named_streams: Vec::new(),
            }),
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        };

        let error = destination_needs(
            &header,
            tmp.path(),
            None,
            &CompareOptions::default(),
            &AtomicBool::new(false),
            &AttributeRepair {
                enabled: true,
                repaired: AtomicU64::new(0),
                left_listed: false,
                kept: std::sync::Mutex::new(Vec::new()),
                uncompared: std::sync::Mutex::new(Vec::new()),
                phase_probe: LocalPhaseProbe::disabled(),
                claims: Arc::default(),
                clashes: std::sync::Mutex::new(Vec::new()),
                link_clashes: std::sync::Mutex::new(Vec::new()),
                retry_places: None,
                refused: std::sync::Mutex::new(Vec::new()),
                folds: None,
                containment: Default::default(),
            },
            &dir_stat::DirStatCache::default(),
        )
        .expect_err("a non-Windows destination must reject strict metadata preservation");
        assert!(format!("{error:#}").contains("--drop-windows-metadata"));
        assert_eq!(
            std::fs::read(&partial).expect("read unchanged partial"),
            before,
            "preflight refusal must leave a resume-capable partial untouched"
        );
    }

    /// TRANSFER_RULINGS T3: metadata preparation carries what the file's
    /// comparing came to through untouched — the plan the record then takes.
    /// (It replaced `in_stream_resume_reuses_destination_hash_allocation_during_prepare`:
    /// no hash list rides the payload any more.)
    #[tokio::test]
    async fn in_stream_resume_preparation_carries_the_comparing_through() {
        use crate::remote::transfer::resume_diff::{ResumePlan, ResumeSend};
        let tmp = tempfile::tempdir().expect("tempdir");
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(tmp.path().join("unused-source-root")));
        let plan = ResumePlan::skipped("source: the plan's own reason".into());
        let (header, carried) =
            match prepare_in_stream_resume(&source, tar_test_header("resume.bin".into()), plan)
                .await
                .expect("prepare resume payload")
            {
                InStreamResumePrepared::Ready(h, p) => (h, p),
                InStreamResumePrepared::Skipped(f) => panic!("unexpected skip: {}", f.reason),
            };
        assert_eq!(header.relative_path, "resume.bin");
        match carried.take() {
            Some(ResumeSend::Skipped(reason)) => {
                assert_eq!(reason, "source: the plan's own reason")
            }
            _ => panic!("the plan is carried through as it was"),
        }
        assert!(carried.take().is_none(), "and taken once");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn session_open_policy_rejects_strict_then_strips_explicitly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).expect("source directory");
        std::fs::create_dir_all(&dst).expect("destination directory");
        std::fs::write(src.join("file.bin"), b"complete source bytes").expect("source file");
        std::fs::write(dst.join("file.bin"), b"partial").expect("partial destination");

        let before = std::fs::read(dst.join("file.bin")).expect("read partial");
        let (strict_source, strict_destination) =
            run_windows_metadata_policy_session(&src, &dst, false).await;
        assert!(strict_source.is_err());
        let strict_error = strict_destination.expect_err("strict destination rejects metadata");
        assert!(format!("{strict_error:#}").contains("--drop-windows-metadata"));
        assert_eq!(
            std::fs::read(dst.join("file.bin")).expect("read untouched partial"),
            before
        );

        let (lossy_source, lossy_destination) =
            run_windows_metadata_policy_session(&src, &dst, true).await;
        lossy_source.expect("explicit lossy source succeeds");
        lossy_destination.expect("explicit lossy destination succeeds");
        assert_eq!(
            std::fs::read(dst.join("file.bin")).expect("read transferred file"),
            b"complete source bytes"
        );
    }

    fn resize_request(
        op: DataPlaneResizeOp,
        epoch: u32,
        target_stream_count: u32,
    ) -> DataPlaneResize {
        DataPlaneResize {
            op: op as i32,
            epoch,
            target_stream_count,
            sub_token: if op == DataPlaneResizeOp::Add {
                vec![7; crate::remote::transfer::SUB_TOKEN_LEN]
            } else {
                Vec::new()
            },
        }
    }

    fn pending_resize(
        op: DataPlaneResizeOp,
        epoch: u32,
        target_streams: u32,
    ) -> data_plane::PendingResize {
        data_plane::PendingResize {
            epoch,
            target_streams,
            op,
            sub_token: (op == DataPlaneResizeOp::Add)
                .then(|| vec![9; crate::remote::transfer::SUB_TOKEN_LEN]),
        }
    }

    #[test]
    fn source_resize_ack_state_replays_exact_and_rejects_inconsistent_frames() {
        let settled = DataPlaneResizeAck {
            epoch: 1,
            effective_stream_count: 5,
            accepted: true,
        };
        let mut replay = SourceResizeState {
            proposals: None,
            pending: None,
            last_ack: Some(settled),
            membership_test_gate: None,
        };
        assert!(replay
            .take_pending_for_ack(&settled)
            .expect("exact duplicate replays")
            .is_none());
        let changed_duplicate = DataPlaneResizeAck {
            effective_stream_count: 4,
            ..settled
        };
        assert!(replay.take_pending_for_ack(&changed_duplicate).is_err());

        let mut pending = SourceResizeState {
            proposals: None,
            pending: Some(pending_resize(DataPlaneResizeOp::Add, 2, 6)),
            last_ack: None,
            membership_test_gate: None,
        };
        let future = DataPlaneResizeAck {
            epoch: 3,
            effective_stream_count: 6,
            accepted: true,
        };
        assert!(pending.take_pending_for_ack(&future).is_err());
        assert_eq!(pending.pending.as_ref().map(|resize| resize.epoch), Some(2));
        let accepted = DataPlaneResizeAck {
            epoch: 2,
            effective_stream_count: 6,
            accepted: true,
        };
        let taken = pending
            .take_pending_for_ack(&accepted)
            .expect("matching epoch")
            .expect("pending resize returned");
        assert_eq!(taken.epoch, 2);
        assert!(pending.pending.is_none());
    }

    #[test]
    fn source_resize_ack_effective_count_matches_acceptance() {
        let pending = pending_resize(DataPlaneResizeOp::Add, 1, 5);
        let accepted = DataPlaneResizeAck {
            epoch: 1,
            effective_stream_count: 5,
            accepted: true,
        };
        assert!(validate_source_resize_ack(&pending, 4, &accepted).is_ok());
        assert!(validate_source_resize_ack(
            &pending,
            4,
            &DataPlaneResizeAck {
                effective_stream_count: 4,
                ..accepted
            }
        )
        .is_err());

        let refused = DataPlaneResizeAck {
            epoch: 1,
            effective_stream_count: 4,
            accepted: false,
        };
        assert!(validate_source_resize_ack(&pending, 4, &refused).is_ok());
        assert!(validate_source_resize_ack(
            &pending,
            4,
            &DataPlaneResizeAck {
                effective_stream_count: 5,
                ..refused
            }
        )
        .is_err());
    }

    #[test]
    fn epoch0_grant_must_equal_receiver_bounded_floor() {
        assert_eq!(data_plane::validate_epoch0_streams(4, None).unwrap(), 4);
        assert!(data_plane::validate_epoch0_streams(1, None).is_err());

        let limited = CapacityProfile {
            max_streams: 2,
            ..Default::default()
        };
        assert_eq!(
            data_plane::validate_epoch0_streams(2, Some(&limited)).unwrap(),
            2
        );
        assert!(data_plane::validate_epoch0_streams(4, Some(&limited)).is_err());

        let unknown = CapacityProfile {
            max_streams: 0,
            ..Default::default()
        };
        assert_eq!(
            data_plane::validate_epoch0_streams(4, Some(&unknown)).unwrap(),
            4
        );
    }

    #[test]
    fn destination_resize_state_applies_add_remove_and_replays_exact_duplicate() {
        let mut state = DestinationResizeState::new(4, 17);
        let add = resize_request(DataPlaneResizeOp::Add, 1, 5);
        assert_eq!(
            state.classify(&add).expect("valid ADD"),
            DestinationResizeDecision::Apply(DataPlaneResizeOp::Add)
        );
        let add_ack = state.settle(add.clone(), true);
        assert_eq!(add_ack.effective_stream_count, 5);
        assert_eq!(state.live_streams, 5);

        assert_eq!(
            state.classify(&add).expect("exact duplicate replays"),
            DestinationResizeDecision::Replay(add_ack)
        );
        assert_eq!(state.live_streams, 5, "duplicate has no second effect");
        assert_eq!(state.settled_epoch, 1);

        let remove = resize_request(DataPlaneResizeOp::Remove, 2, 4);
        assert_eq!(
            state.classify(&remove).expect("valid REMOVE"),
            DestinationResizeDecision::Apply(DataPlaneResizeOp::Remove)
        );
        let remove_ack = state.settle(remove.clone(), true);
        assert_eq!(remove_ack.effective_stream_count, 4);
        assert_eq!(state.live_streams, 4);
        assert_eq!(
            state.classify(&remove).expect("REMOVE duplicate replays"),
            DestinationResizeDecision::Replay(remove_ack)
        );
        assert_eq!(state.live_streams, 4, "REMOVE duplicate retires nothing");
    }

    #[test]
    fn destination_resize_state_rejects_inconsistent_epochs_targets_ops_and_tokens() {
        let mut settled = DestinationResizeState::new(4, 17);
        let first = resize_request(DataPlaneResizeOp::Add, 1, 5);
        settled.settle(first.clone(), true);

        let mut changed_duplicate = first;
        changed_duplicate.sub_token[0] ^= 1;
        assert!(settled.classify(&changed_duplicate).is_err());
        assert!(settled
            .classify(&resize_request(DataPlaneResizeOp::Remove, 0, 4))
            .is_err());

        let fresh = DestinationResizeState::new(4, 17);
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Add, 0, 5))
            .is_err());
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Add, 2, 5))
            .is_err());
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Add, 1, 4))
            .is_err());
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Add, 1, 6))
            .is_err());
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Remove, 1, 2))
            .is_err());
        assert!(fresh
            .classify(&resize_request(DataPlaneResizeOp::Remove, 1, 4))
            .is_err());

        let mut bad_add_token = resize_request(DataPlaneResizeOp::Add, 1, 5);
        bad_add_token.sub_token.pop();
        assert!(fresh.classify(&bad_add_token).is_err());
        let mut long_add_token = resize_request(DataPlaneResizeOp::Add, 1, 5);
        long_add_token.sub_token.push(1);
        assert!(fresh.classify(&long_add_token).is_err());
        let mut bad_remove_token = resize_request(DataPlaneResizeOp::Remove, 1, 3);
        bad_remove_token.sub_token.push(1);
        assert!(fresh.classify(&bad_remove_token).is_err());
        let mut unspecified = resize_request(DataPlaneResizeOp::Add, 1, 5);
        unspecified.op = DataPlaneResizeOp::Unspecified as i32;
        assert!(fresh.classify(&unspecified).is_err());
        let mut bad_op = resize_request(DataPlaneResizeOp::Add, 1, 5);
        bad_op.op = 99;
        assert!(fresh.classify(&bad_op).is_err());
    }

    #[test]
    fn destination_resize_refusal_consumes_epoch_and_is_terminal() {
        let mut ceiling = DestinationResizeState::new(4, 4);
        let above = resize_request(DataPlaneResizeOp::Add, 1, 5);
        assert_eq!(
            ceiling.classify(&above).expect("bound is a refusal"),
            DestinationResizeDecision::Refuse
        );
        let refused = ceiling.settle(above.clone(), false);
        assert_eq!(refused.effective_stream_count, 4);
        assert!(!refused.accepted);
        assert_eq!(
            ceiling.classify(&above).expect("refusal duplicate replays"),
            DestinationResizeDecision::Replay(refused)
        );
        assert!(ceiling
            .classify(&resize_request(DataPlaneResizeOp::Remove, 2, 3))
            .is_err());

        let floor = DestinationResizeState::new(1, 17);
        assert_eq!(
            floor
                .classify(&resize_request(DataPlaneResizeOp::Remove, 1, 0))
                .expect("floor is a refusal"),
            DestinationResizeDecision::Refuse
        );
    }

    struct PayloadGate {
        permits: tokio::sync::Semaphore,
        entered: std::sync::atomic::AtomicUsize,
        changed: tokio::sync::Notify,
    }

    impl PayloadGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                permits: tokio::sync::Semaphore::new(0),
                entered: std::sync::atomic::AtomicUsize::new(0),
                changed: tokio::sync::Notify::new(),
            })
        }

        async fn wait_for_entered(&self, minimum: usize) {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.entered.load(Ordering::SeqCst) >= minimum {
                    return;
                }
                changed.await;
            }
        }

        fn release(&self, count: usize) {
            self.permits.add_permits(count);
        }
    }

    struct GatedTransferSource {
        inner: FsTransferSource,
        gate: Arc<PayloadGate>,
    }

    #[async_trait::async_trait]
    impl TransferSource for GatedTransferSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.gate.entered.fetch_add(1, Ordering::SeqCst);
            self.gate.changed.notify_waiters();
            let permit = self
                .gate
                .permits
                .acquire()
                .await
                .map_err(|_| eyre::eyre!("payload test gate closed"))?;
            permit.forget();
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// Holds manifest delivery after the first entry so a resize ACK can be
    /// paused mid-settlement, then makes the next header ready while that ACK
    /// is still being processed.
    struct ResizeDuringScanSource {
        inner: FsTransferSource,
        gate: Arc<DialTerminalTestGate>,
    }

    #[async_trait::async_trait]
    impl TransferSource for ResizeDuringScanSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(64);
            let gate = Arc::clone(&self.gate);
            let forwarder = tokio::spawn(async move {
                let mut forwarded = 0usize;
                while let Some(header) = inner_rx.recv().await {
                    if tx.send(header).await.is_err() {
                        return;
                    }
                    forwarded += 1;
                    if forwarded == 1 {
                        gate.hold().await;
                    }
                }
            });
            scan.add_auxiliary(forwarder);
            (rx, scan)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    struct PrepareFaultSource {
        inner: FsTransferSource,
        fault_gate: Arc<DialTerminalTestGate>,
    }

    #[async_trait::async_trait]
    impl TransferSource for PrepareFaultSource {
        fn scan(
            &self,
            _filter: Option<crate::fs_enum::FileFilter>,
            _unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (_tx, rx) = mpsc::channel(1);
            let fault_gate = Arc::clone(&self.fault_gate);
            let task = tokio::spawn(async move {
                fault_gate.hold().await;
                Err(eyre::eyre!("injected TCP source fault"))
            });
            (rx, SourceScan::new(task))
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            Err(eyre::eyre!("injected TCP source fault"))
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    struct ResizeCaptureTx {
        inner: Box<dyn FrameTx>,
        frames: Arc<StdMutex<Vec<DataPlaneResize>>>,
    }

    #[async_trait::async_trait]
    impl FrameTx for ResizeCaptureTx {
        async fn send(&mut self, frame: TransferFrame) -> Result<()> {
            if let Some(Frame::Resize(resize)) = frame.frame.as_ref() {
                self.frames
                    .lock()
                    .expect("resize capture lock poisoned")
                    .push(resize.clone());
            }
            self.inner.send(frame).await
        }
    }

    struct ResizeAckGate {
        entered: AtomicBool,
        changed: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
        acks: StdMutex<Vec<DataPlaneResizeAck>>,
    }

    impl ResizeAckGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: AtomicBool::new(false),
                changed: tokio::sync::Notify::new(),
                release: tokio::sync::Semaphore::new(0),
                acks: StdMutex::new(Vec::new()),
            })
        }

        async fn wait_until_entered(&self) {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.entered.load(Ordering::Acquire) {
                    return;
                }
                changed.await;
            }
        }

        fn release(&self) {
            self.release.add_permits(1);
        }
    }

    struct ResizeAckGateTx {
        inner: Box<dyn FrameTx>,
        gate: Arc<ResizeAckGate>,
    }

    #[async_trait::async_trait]
    impl FrameTx for ResizeAckGateTx {
        async fn send(&mut self, frame: TransferFrame) -> Result<()> {
            if let Some(Frame::ResizeAck(ack)) = frame.frame.as_ref() {
                self.gate.acks.lock().unwrap().push(*ack);
                self.gate.entered.store(true, Ordering::Release);
                self.gate.changed.notify_waiters();
                self.gate
                    .release
                    .acquire()
                    .await
                    .map_err(|_| eyre::eyre!("resize ACK test gate closed"))?
                    .forget();
            }
            self.inner.send(frame).await
        }
    }

    struct CancelOnResizeAckTx {
        inner: Box<dyn FrameTx>,
        fired: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl FrameTx for CancelOnResizeAckTx {
        async fn send(&mut self, frame: TransferFrame) -> Result<()> {
            if matches!(frame.frame.as_ref(), Some(Frame::ResizeAck(_))) {
                self.fired.store(true, Ordering::Release);
                return self
                    .inner
                    .send(super::frame(Frame::Error(SessionError {
                        code: session_error::Code::Cancelled as i32,
                        message: "injected cancellation during resize".into(),
                        relative_path: None,
                        ..Default::default()
                    })))
                    .await;
            }
            self.inner.send(frame).await
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct WireResizeStep {
        epoch: u32,
        op: DataPlaneResizeOp,
        target: u32,
        token_len: usize,
    }

    struct DialTraceRun {
        steps: Vec<WireResizeStep>,
        add_tokens: Vec<Vec<u8>>,
        final_streams: usize,
        summary: TransferSummary,
        needed_paths: Vec<String>,
        events: Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>,
    }

    async fn submit_dial_sample(
        samples: &mpsc::UnboundedSender<DialTestSample>,
        delta_bytes: u64,
        blocked_ratio: f64,
    ) -> DialTestObservation {
        let (reply, observation) = tokio::sync::oneshot::channel();
        samples
            .send(DialTestSample {
                delta_bytes,
                blocked_ratio,
                reply,
            })
            .expect("test tuner remains alive");
        tokio::time::timeout(std::time::Duration::from_secs(10), observation)
            .await
            .expect("dial sample timed out")
            .expect("test tuner dropped the sample reply")
    }

    async fn run_dial_trace(
        initiator_role: TransferRole,
        receiver_capacity: CapacityProfile,
        target_streams: usize,
        delta_bytes: u64,
        blocked_ratio: f64,
        hold_samples: usize,
    ) -> DialTraceRun {
        run_dial_trace_with_fixture(
            initiator_role,
            receiver_capacity,
            target_streams,
            delta_bytes,
            blocked_ratio,
            hold_samples,
            31,
            129 * 1024,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_dial_trace_with_fixture(
        initiator_role: TransferRole,
        receiver_capacity: CapacityProfile,
        target_streams: usize,
        delta_bytes: u64,
        blocked_ratio: f64,
        hold_samples: usize,
        file_count: usize,
        file_bytes: usize,
    ) -> DialTraceRun {
        run_dial_trace_script_with_fixture(
            initiator_role,
            receiver_capacity,
            &[(target_streams, delta_bytes, blocked_ratio, hold_samples)],
            false,
            file_count,
            file_bytes,
        )
        .await
    }

    async fn run_dial_trace_script_with_fixture(
        initiator_role: TransferRole,
        receiver_capacity: CapacityProfile,
        phases: &[(usize, u64, f64, usize)],
        trace_enabled: bool,
        file_count: usize,
        file_bytes: usize,
    ) -> DialTraceRun {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("source dir");
        std::fs::create_dir_all(&dst_root).expect("destination dir");
        let content = vec![0x5a; file_bytes];
        for i in 0..file_count {
            std::fs::write(src_root.join(format!("f{i:02}.bin")), &content).expect("write fixture");
        }

        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: false,
            ..Default::default()
        };
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => panic!("test must select an initiator role"),
        };

        let (sample_tx, sample_rx) = mpsc::unbounded_channel();
        let captured_events: Arc<
            StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>,
        > = Arc::default();
        let phase_trace = if trace_enabled {
            let captured = Arc::clone(&captured_events);
            SessionPhaseTrace::capture("dial-guard", move |event| {
                captured
                    .lock()
                    .expect("dial phase capture lock poisoned")
                    .push(event);
            })
        } else {
            SessionPhaseTrace::disabled()
        };
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
            instruments: SourceInstruments {
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                session_phase_trace: phase_trace.clone(),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: Some(receiver_capacity),
            instruments: DestinationInstruments {
                session_phase_trace: phase_trace,
                ..Default::default()
            },
            local_apply: None,
        };

        let gate = PayloadGate::new();
        let source: Arc<dyn TransferSource> = Arc::new(GatedTransferSource {
            inner: FsTransferSource::new(src_root.clone()),
            gate: Arc::clone(&gate),
        });
        let captured: Arc<StdMutex<Vec<DataPlaneResize>>> = Arc::default();
        let (source_transport, dest_transport) = loopback_pair();
        let (source_tx, source_rx) = source_transport.split();
        let source_transport = FrameTransport::new(
            Box::new(ResizeCaptureTx {
                inner: source_tx,
                frames: Arc::clone(&captured),
            }),
            source_rx,
        )
        .with_local_addr(loopback());

        let destination_root = dst_root.clone();
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(
                    dest_cfg,
                    dest_transport,
                    DestinationTarget::Fixed(destination_root)
                ),
            )
        });

        tokio::time::timeout(std::time::Duration::from_secs(10), gate.wait_for_entered(1))
            .await
            .expect("payload demand never reached the gated source");

        let mut live = crate::dial::receiver_initial_streams(Some(&receiver_capacity));
        for &(target_streams, delta_bytes, blocked_ratio, hold_samples) in phases {
            let mut attempts = 0usize;
            while live != target_streams {
                attempts += 1;
                assert!(attempts <= 256, "dial trace did not reach {target_streams}");
                let observed = submit_dial_sample(&sample_tx, delta_bytes, blocked_ratio).await;
                if let Some(proposal) = observed.proposal {
                    assert_eq!(proposal.epoch, observed.settled_epoch);
                    assert_eq!(proposal.target_streams, observed.live_streams);
                }
                live = observed.live_streams;
            }
            for _ in 0..hold_samples {
                let observed = submit_dial_sample(&sample_tx, delta_bytes, blocked_ratio).await;
                assert_eq!(observed.proposal, None, "bound/hold sample resized");
                assert_eq!(observed.live_streams, target_streams);
                assert_eq!(
                    observed.settled_epoch,
                    captured.lock().unwrap().len() as u32
                );
            }
        }

        gate.release(file_count + 8);
        let (source_result, destination_result) =
            tokio::time::timeout(std::time::Duration::from_secs(30), session)
                .await
                .expect("dial trace session timed out")
                .expect("dial trace session task panicked");
        let source_summary = source_result.expect("source session succeeds");
        let destination = destination_result.expect("destination session succeeds");
        assert_eq!(source_summary, destination.summary);
        assert_eq!(source_summary.files_transferred, file_count as u64);
        assert!(!source_summary.in_stream_carrier_used);
        let final_streams = destination
            .data_plane_streams
            .expect("data plane ran, final logical count recorded");
        assert_eq!(
            final_streams,
            phases
                .last()
                .expect("dial trace needs at least one phase")
                .0
        );
        let mut needed_paths = destination.needed_paths;
        needed_paths.sort();
        for i in 0..file_count {
            assert_eq!(
                std::fs::read(dst_root.join(format!("f{i:02}.bin"))).expect("read destination"),
                content
            );
        }

        let frames = captured.lock().expect("resize capture lock poisoned");
        let add_tokens = frames
            .iter()
            .filter(|resize| resize.op == DataPlaneResizeOp::Add as i32)
            .map(|resize| resize.sub_token.clone())
            .collect();
        let steps = frames
            .iter()
            .map(|resize| WireResizeStep {
                epoch: resize.epoch,
                op: DataPlaneResizeOp::try_from(resize.op).expect("known resize op"),
                target: resize.target_stream_count,
                token_len: resize.sub_token.len(),
            })
            .collect();
        drop(frames);
        let events = captured_events
            .lock()
            .expect("dial phase capture lock poisoned")
            .clone();
        DialTraceRun {
            steps,
            add_tokens,
            final_streams,
            summary: source_summary,
            needed_paths,
            events,
        }
    }

    fn constrained_profile(max_streams: u32) -> CapacityProfile {
        CapacityProfile {
            max_streams,
            max_chunk_bytes: crate::buffer::DATA_PLANE_BUFFER_FLOOR as u64,
            max_inflight_bytes: crate::buffer::DATA_PLANE_BUFFER_FLOOR as u64,
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_dial_clean_trace_grows_both_layouts_through_seventeen() {
        let mut expected = Vec::new();
        for (offset, target) in (5u32..=17).enumerate() {
            expected.push(WireResizeStep {
                epoch: offset as u32 + 1,
                op: DataPlaneResizeOp::Add,
                target,
                token_len: crate::remote::transfer::SUB_TOKEN_LEN,
            });
        }
        let source_initiator = run_dial_trace(
            TransferRole::Source,
            constrained_profile(17),
            17,
            1024,
            0.0,
            8,
        )
        .await;
        let destination_initiator = run_dial_trace(
            TransferRole::Destination,
            constrained_profile(17),
            17,
            1024,
            0.0,
            8,
        )
        .await;
        assert_eq!(source_initiator.steps, expected);
        assert_eq!(destination_initiator.steps, expected);
        assert_eq!(source_initiator.summary, destination_initiator.summary);
        assert_eq!(
            source_initiator.needed_paths,
            destination_initiator.needed_paths
        );
        for run in [&source_initiator, &destination_initiator] {
            assert_eq!(run.add_tokens.len(), 13);
            assert!(run
                .add_tokens
                .iter()
                .all(|token| token.len() == crate::remote::transfer::SUB_TOKEN_LEN));
            let distinct: HashSet<_> = run.add_tokens.iter().collect();
            assert_eq!(
                distinct.len(),
                run.add_tokens.len(),
                "ADD tokens must be fresh"
            );
        }
        assert_eq!(source_initiator.final_streams, 17);
        assert_eq!(destination_initiator.final_streams, 17);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_dial_blocked_trace_shrinks_both_layouts_to_one() {
        let expected = vec![
            WireResizeStep {
                epoch: 1,
                op: DataPlaneResizeOp::Remove,
                target: 3,
                token_len: 0,
            },
            WireResizeStep {
                epoch: 2,
                op: DataPlaneResizeOp::Remove,
                target: 2,
                token_len: 0,
            },
            WireResizeStep {
                epoch: 3,
                op: DataPlaneResizeOp::Remove,
                target: 1,
                token_len: 0,
            },
        ];
        let mut runs = Vec::new();
        for role in [TransferRole::Source, TransferRole::Destination] {
            let run = run_dial_trace(role, constrained_profile(17), 1, 1024, 1.0, 8).await;
            assert_eq!(run.steps, expected, "initiator role {role:?}");
            assert_eq!(run.final_streams, 1);
            runs.push(run);
        }
        assert_eq!(runs[0].summary, runs[1].summary);
        assert_eq!(runs[0].needed_paths, runs[1].needed_paths);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_dial_idle_and_hysteresis_traces_hold_both_layouts() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            let idle = run_dial_trace(role, constrained_profile(17), 4, 0, 0.0, 12).await;
            assert!(idle.steps.is_empty(), "idle resized for {role:?}");
            let hysteresis = run_dial_trace(role, constrained_profile(17), 4, 1024, 0.15, 12).await;
            assert!(
                hysteresis.steps.is_empty(),
                "hysteresis resized for {role:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workload_shape_has_no_resize_authority_in_either_layout() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            let run =
                run_dial_trace_with_fixture(role, constrained_profile(17), 4, 0, 0.0, 8, 10_000, 1)
                    .await;
            assert!(run.steps.is_empty(), "workload shape resized for {role:?}");
            assert_eq!(run.final_streams, 4);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn receiver_bounds_seed_both_layouts_identically() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            let bounded = run_dial_trace(role, constrained_profile(2), 2, 1024, 0.0, 8).await;
            assert!(bounded.steps.is_empty());
            assert_eq!(bounded.final_streams, 2);

            let unknown = run_dial_trace(role, constrained_profile(0), 17, 1024, 0.0, 0).await;
            assert_eq!(unknown.steps.len(), 13);
            assert_eq!(unknown.final_streams, 17);
        }
    }

    async fn wait_for_captured_phase(
        events: &Arc<StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>>,
        endpoint_role: SessionPhaseRole,
        name: &'static str,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if events
                    .lock()
                    .expect("phase event capture lock poisoned")
                    .iter()
                    .any(|event| event.endpoint_role == endpoint_role && event.event == name)
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {endpoint_role:?}/{name}"));
    }

    async fn run_unsent_terminal_resize(
        initiator_role: TransferRole,
        blocked_ratio: f64,
        pause_before_handoff: bool,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("source dir");
        std::fs::create_dir_all(&dst_root).expect("destination dir");

        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: false,
            ..Default::default()
        };
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };

        let events: Arc<StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>> =
            Arc::default();
        let captured_events = Arc::clone(&events);
        let phase_trace = SessionPhaseTrace::capture("terminal-resize", move |event| {
            captured_events.lock().unwrap().push(event);
        });
        let gate = DialTerminalTestGate::new();
        let proposal_gate = pause_before_handoff.then(DialTerminalTestGate::new);
        let (sample_tx, sample_rx) = mpsc::unbounded_channel();
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
            instruments: SourceInstruments {
                session_phase_trace: phase_trace.clone(),
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                dial_terminal_test_gate: Some(Arc::clone(&gate)),
                dial_proposal_test_gate: proposal_gate.clone(),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: Some(constrained_profile(17)),
            instruments: DestinationInstruments {
                session_phase_trace: phase_trace,
                ..Default::default()
            },
            local_apply: None,
        };
        let resize_frames: Arc<StdMutex<Vec<DataPlaneResize>>> = Arc::default();
        let (source_transport, dest_transport) = loopback_pair();
        let (source_tx, source_rx) = source_transport.split();
        let source_transport = FrameTransport::new(
            Box::new(ResizeCaptureTx {
                inner: source_tx,
                frames: Arc::clone(&resize_frames),
            }),
            source_rx,
        )
        .with_local_addr(loopback());
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root));
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(dest_cfg, dest_transport, DestinationTarget::Fixed(dst_root)),
            )
        });

        gate.wait_until_entered().await;
        wait_for_captured_phase(&events, SessionPhaseRole::Source, "need_complete_received").await;
        for _ in 0..3 {
            let observed = submit_dial_sample(&sample_tx, 1024, blocked_ratio).await;
            assert_eq!(observed.proposal, None);
            assert_eq!(observed.live_streams, 4);
        }
        let (reply, pending_reply) = tokio::sync::oneshot::channel();
        sample_tx
            .send(DialTestSample {
                delta_bytes: 1024,
                blocked_ratio,
                reply,
            })
            .expect("test tuner remains alive");
        wait_for_captured_phase(&events, SessionPhaseRole::Source, "dial_pending").await;
        if let Some(proposal_gate) = &proposal_gate {
            proposal_gate.wait_until_entered().await;
        }
        gate.release();

        let (source_result, destination_result) =
            tokio::time::timeout(std::time::Duration::from_secs(30), session)
                .await
                .expect("terminal resize session timed out")
                .expect("terminal resize session task panicked");
        let source_summary = source_result.expect("source succeeds");
        let destination = destination_result.expect("destination succeeds");
        assert_eq!(source_summary, destination.summary);
        assert_eq!(source_summary.files_transferred, 0);
        assert_eq!(destination.data_plane_streams, Some(4));
        assert!(resize_frames.lock().unwrap().is_empty());
        assert!(
            pending_reply.await.is_err(),
            "terminal shutdown stops the injected tuner instead of accepting its proposal"
        );
        let events = events.lock().unwrap();
        let settlement: Vec<_> = events
            .iter()
            .filter(|event| {
                event.endpoint_role == SessionPhaseRole::Source && event.event == "dial_settlement"
            })
            .collect();
        assert_eq!(settlement.len(), 1);
        assert_eq!(settlement[0].accepted, Some(false));
        assert_eq!(settlement[0].live_streams, Some(4));
        assert_eq!(settlement[0].peak_streams, Some(4));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn need_complete_refuses_ready_unsent_add_and_remove_in_both_layouts() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            run_unsent_terminal_resize(role, 0.0, false).await;
            run_unsent_terminal_resize(role, 1.0, false).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn terminal_shutdown_refuses_resize_claimed_before_driver_handoff() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            run_unsent_terminal_resize(role, 0.0, true).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn manifest_progress_cannot_cancel_an_accepted_resize_settlement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("source dir");
        std::fs::create_dir_all(&dst_root).expect("destination dir");
        std::fs::write(src_root.join("a.bin"), b"a").expect("first fixture");
        std::fs::write(src_root.join("b.bin"), b"b").expect("second fixture");

        let scan_gate = DialTerminalTestGate::new();
        let membership_gate = DialTerminalTestGate::new();
        let (sample_tx, sample_rx) = mpsc::unbounded_channel();
        let source: Arc<dyn TransferSource> = Arc::new(ResizeDuringScanSource {
            inner: FsTransferSource::new(src_root),
            gate: Arc::clone(&scan_gate),
        });
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::Responder,
            plan_options: PlanOptions::default(),
            data_plane_host: None,
            instruments: SourceInstruments {
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                dial_membership_test_gate: Some(Arc::clone(&membership_gate)),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(SessionOpen {
                initiator_role: TransferRole::Destination as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            }),
            data_plane_host: Some("127.0.0.1".to_string()),
            receiver_capacity: Some(constrained_profile(17)),
            instruments: Default::default(),
            local_apply: None,
        };
        let (source_transport, destination_transport) = loopback_pair();
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(
                    dest_cfg,
                    destination_transport,
                    DestinationTarget::Fixed(dst_root)
                ),
            )
        });

        scan_gate.wait_until_entered().await;
        for _ in 0..3 {
            let observed = submit_dial_sample(&sample_tx, 1024, 0.0).await;
            assert_eq!(observed.proposal, None);
        }
        let (reply, _pending_reply) = tokio::sync::oneshot::channel();
        sample_tx
            .send(DialTestSample {
                delta_bytes: 1024,
                blocked_ratio: 0.0,
                reply,
            })
            .expect("test tuner remains alive");
        membership_gate.wait_until_entered().await;

        // Make the next header ready while membership is already 5 but the
        // dial still says 4. The manifest scan must not cancel the selected
        // ACK-processing branch at this point.
        scan_gate.release();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        membership_gate.release();

        let (source_result, destination_result) =
            tokio::time::timeout(std::time::Duration::from_secs(10), session)
                .await
                .expect("resize-during-scan session timed out")
                .expect("resize-during-scan task panicked");
        let source_summary = source_result.expect("source succeeds");
        let destination = destination_result.expect("destination succeeds");
        assert_eq!(source_summary, destination.summary);
        assert_eq!(source_summary.files_transferred, 2);
        assert_eq!(destination.data_plane_streams, Some(5));
    }

    async fn run_accepted_terminal_resize(initiator_role: TransferRole, op: DataPlaneResizeOp) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("source dir");
        std::fs::create_dir_all(&dst_root).expect("destination dir");
        let content = vec![0x6b; 129 * 1024];
        for index in 0..16 {
            std::fs::write(src_root.join(format!("payload-{index:02}.bin")), &content)
                .expect("write fixture");
        }

        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: false,
            ..Default::default()
        };
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };
        let events: Arc<StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>> =
            Arc::default();
        let captured_events = Arc::clone(&events);
        let phase_trace = SessionPhaseTrace::capture("accepted-terminal", move |event| {
            captured_events.lock().unwrap().push(event);
        });
        let (sample_tx, sample_rx) = mpsc::unbounded_channel();
        let payload_gate = PayloadGate::new();
        let source: Arc<dyn TransferSource> = Arc::new(GatedTransferSource {
            inner: FsTransferSource::new(src_root),
            gate: Arc::clone(&payload_gate),
        });
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
            instruments: SourceInstruments {
                session_phase_trace: phase_trace.clone(),
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: Some(constrained_profile(17)),
            instruments: DestinationInstruments {
                session_phase_trace: phase_trace,
                ..Default::default()
            },
            local_apply: None,
        };

        let source_resizes: Arc<StdMutex<Vec<DataPlaneResize>>> = Arc::default();
        let ack_gate = ResizeAckGate::new();
        let (source_transport, destination_transport) = loopback_pair();
        let (source_tx, source_rx) = source_transport.split();
        let source_transport = FrameTransport::new(
            Box::new(ResizeCaptureTx {
                inner: source_tx,
                frames: Arc::clone(&source_resizes),
            }),
            source_rx,
        )
        .with_local_addr(loopback());
        let (destination_tx, destination_rx) = destination_transport.split();
        let destination_transport = FrameTransport::new(
            Box::new(ResizeAckGateTx {
                inner: destination_tx,
                gate: Arc::clone(&ack_gate),
            }),
            destination_rx,
        )
        .with_local_addr(loopback());
        let destination_root = dst_root.clone();
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(
                    dest_cfg,
                    destination_transport,
                    DestinationTarget::Fixed(destination_root)
                ),
            )
        });

        // Four workers are held in prepare and the one-slot queue is full,
        // so the SOURCE remains in its event-servicing queue loop while the
        // deterministic resize is proposed.
        payload_gate.wait_for_entered(4).await;
        let blocked_ratio = if op == DataPlaneResizeOp::Add {
            0.0
        } else {
            1.0
        };
        for _ in 0..3 {
            let observed = submit_dial_sample(&sample_tx, 1024, blocked_ratio).await;
            assert_eq!(observed.proposal, None);
        }
        let (reply, _pending_reply) = tokio::sync::oneshot::channel();
        sample_tx
            .send(DialTestSample {
                delta_bytes: 1024,
                blocked_ratio,
                reply,
            })
            .expect("test tuner remains alive");
        ack_gate.wait_until_entered().await;
        payload_gate.release(64);
        wait_for_captured_phase(&events, SessionPhaseRole::Source, "membership_sealed").await;
        ack_gate.release();
        wait_for_captured_phase(&events, SessionPhaseRole::Source, "dial_settlement").await;

        let (source_result, destination_result) =
            tokio::time::timeout(std::time::Duration::from_secs(30), session)
                .await
                .expect("accepted terminal resize session timed out")
                .expect("accepted terminal resize session task panicked");
        let source_summary = source_result.expect("source succeeds");
        let destination = destination_result.expect("destination succeeds");
        assert_eq!(source_summary, destination.summary);
        assert_eq!(source_summary.files_transferred, 16);
        let expected_final = if op == DataPlaneResizeOp::Add { 5 } else { 3 };
        let expected_peak = if op == DataPlaneResizeOp::Add { 5 } else { 4 };
        assert_eq!(destination.data_plane_streams, Some(expected_final));
        for index in 0..16 {
            assert_eq!(
                std::fs::read(dst_root.join(format!("payload-{index:02}.bin"))).unwrap(),
                content
            );
        }
        let resizes = source_resizes.lock().unwrap();
        assert_eq!(resizes.len(), 1);
        assert_eq!(DataPlaneResizeOp::try_from(resizes[0].op).unwrap(), op);
        assert_eq!(resizes[0].target_stream_count as usize, expected_final);
        let acks = ack_gate.acks.lock().unwrap();
        assert_eq!(acks.len(), 1);
        assert!(acks[0].accepted);
        assert_eq!(acks[0].effective_stream_count as usize, expected_final);
        let events = events.lock().unwrap();
        for endpoint_role in [SessionPhaseRole::Source, SessionPhaseRole::Destination] {
            let complete = events
                .iter()
                .find(|event| {
                    event.endpoint_role == endpoint_role && event.event == "data_plane_complete"
                })
                .expect("data-plane completion observed");
            assert_eq!(complete.live_streams, Some(expected_final as u32));
            assert_eq!(complete.peak_streams, Some(expected_peak as u32));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn accepted_add_and_remove_settle_after_need_complete_in_both_layouts() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            run_accepted_terminal_resize(role, DataPlaneResizeOp::Add).await;
            run_accepted_terminal_resize(role, DataPlaneResizeOp::Remove).await;
        }
    }

    fn assert_destination_receive_tasks_stopped(
        events: &[crate::remote::transfer::session_phase::SessionPhaseEvent],
    ) {
        let attached: HashSet<_> = events
            .iter()
            .filter(|event| {
                event.endpoint_role == SessionPhaseRole::Destination
                    && event.event == "socket_trace_attached"
            })
            .map(|event| (event.epoch, event.socket))
            .collect();
        let stopped: HashSet<_> = events
            .iter()
            .filter(|event| {
                event.endpoint_role == SessionPhaseRole::Destination
                    && event.event == "receive_task_stopped"
            })
            .map(|event| (event.epoch, event.socket))
            .collect();
        assert!(!attached.is_empty(), "TCP receive workers were started");
        assert_eq!(
            stopped, attached,
            "every receive task stopped before return"
        );
    }

    fn assert_data_plane_abort_accounting(
        events: &[crate::remote::transfer::session_phase::SessionPhaseEvent],
        source_streams: u32,
        destination_streams: u32,
    ) {
        for endpoint_role in [SessionPhaseRole::Source, SessionPhaseRole::Destination] {
            let aborted: Vec<_> = events
                .iter()
                .filter(|event| {
                    event.endpoint_role == endpoint_role && event.event == "data_plane_aborted"
                })
                .collect();
            assert_eq!(aborted.len(), 1, "one abort record for {endpoint_role:?}");
            let streams = match endpoint_role {
                SessionPhaseRole::Source => source_streams,
                SessionPhaseRole::Destination => destination_streams,
            };
            assert_eq!(aborted[0].live_streams, Some(streams));
            assert_eq!(aborted[0].peak_streams, Some(streams));
            assert_eq!(aborted[0].receiver_ceiling, Some(17));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tcp_source_fault_joins_data_plane_tasks_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("fault.bin"), vec![0x41; 129 * 1024]).unwrap();

            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
                TransferRole::Source => (
                    SessionEndpoint::initiator(open),
                    SessionEndpoint::Responder,
                    Some("127.0.0.1".to_string()),
                    None,
                ),
                TransferRole::Destination => (
                    SessionEndpoint::Responder,
                    SessionEndpoint::initiator(open),
                    None,
                    Some("127.0.0.1".to_string()),
                ),
                TransferRole::Unspecified => unreachable!(),
            };
            let events: Arc<
                StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>,
            > = Arc::default();
            let captured = Arc::clone(&events);
            let phase_trace = SessionPhaseTrace::capture("source-fault", move |event| {
                captured.lock().unwrap().push(event);
            });
            let source_cfg = SourceSessionConfig {
                hello: HelloConfig::default(),
                endpoint: source_endpoint,
                plan_options: PlanOptions::default(),
                data_plane_host: source_host,
                instruments: SourceInstruments {
                    session_phase_trace: phase_trace.clone(),
                    ..Default::default()
                },
            };
            let dest_cfg = DestinationSessionConfig {
                hello: HelloConfig::default(),
                endpoint: dest_endpoint,
                data_plane_host: dest_host,
                receiver_capacity: Some(constrained_profile(17)),
                instruments: DestinationInstruments {
                    session_phase_trace: phase_trace,
                    ..Default::default()
                },
                local_apply: None,
            };
            let fault_gate = DialTerminalTestGate::new();
            let source: Arc<dyn TransferSource> = Arc::new(PrepareFaultSource {
                inner: FsTransferSource::new(src_root),
                fault_gate: Arc::clone(&fault_gate),
            });
            let (source_transport, destination_transport) = loopback_pair();
            let session = tokio::spawn(async move {
                tokio::join!(
                    run_source(source_cfg, source_transport, source),
                    run_destination(
                        dest_cfg,
                        destination_transport,
                        DestinationTarget::Fixed(dst_root)
                    ),
                )
            });
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                fault_gate.wait_until_entered(),
            )
            .await
            .expect("source fault reached its deterministic gate");
            wait_for_captured_phase(
                &events,
                SessionPhaseRole::Destination,
                "socket_trace_attached",
            )
            .await;
            fault_gate.release();
            let (source_result, destination_result) =
                tokio::time::timeout(std::time::Duration::from_secs(30), session)
                    .await
                    .expect("source-fault session timed out")
                    .expect("source-fault session task panicked");
            let source_error = source_result.expect_err("source fault must fail SOURCE");
            let destination_error =
                destination_result.expect_err("source fault must fail DESTINATION");
            assert!(
                format!("{source_error:#}").contains("injected TCP source fault"),
                "source returned: {source_error:#}"
            );
            assert!(
                format!("{destination_error:#}").contains("injected TCP source fault"),
                "destination returned: {destination_error:#}"
            );
            let events = events.lock().unwrap();
            assert_data_plane_abort_accounting(&events, 4, 4);
            assert!(!events.iter().any(|event| event.event == "summary_sent"));
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tcp_cancellation_during_add_joins_tasks_without_false_settlement() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            let content = vec![0x33; 129 * 1024];
            for index in 0..16 {
                std::fs::write(src_root.join(format!("cancel-{index:02}.bin")), &content).unwrap();
            }

            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
                TransferRole::Source => (
                    SessionEndpoint::initiator(open),
                    SessionEndpoint::Responder,
                    Some("127.0.0.1".to_string()),
                    None,
                ),
                TransferRole::Destination => (
                    SessionEndpoint::Responder,
                    SessionEndpoint::initiator(open),
                    None,
                    Some("127.0.0.1".to_string()),
                ),
                TransferRole::Unspecified => unreachable!(),
            };
            let events: Arc<
                StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>,
            > = Arc::default();
            let captured = Arc::clone(&events);
            let phase_trace = SessionPhaseTrace::capture("cancel-resize", move |event| {
                captured.lock().unwrap().push(event);
            });
            let payload_gate = PayloadGate::new();
            let source: Arc<dyn TransferSource> = Arc::new(GatedTransferSource {
                inner: FsTransferSource::new(src_root),
                gate: Arc::clone(&payload_gate),
            });
            let (sample_tx, sample_rx) = mpsc::unbounded_channel();
            let source_cfg = SourceSessionConfig {
                hello: HelloConfig::default(),
                endpoint: source_endpoint,
                plan_options: PlanOptions::default(),
                data_plane_host: source_host,
                instruments: SourceInstruments {
                    session_phase_trace: phase_trace.clone(),
                    dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                    ..Default::default()
                },
            };
            let dest_cfg = DestinationSessionConfig {
                hello: HelloConfig::default(),
                endpoint: dest_endpoint,
                data_plane_host: dest_host,
                receiver_capacity: Some(constrained_profile(17)),
                instruments: DestinationInstruments {
                    session_phase_trace: phase_trace,
                    ..Default::default()
                },
                local_apply: None,
            };
            let resize_frames: Arc<StdMutex<Vec<DataPlaneResize>>> = Arc::default();
            let cancellation_fired = Arc::new(AtomicBool::new(false));
            let (source_transport, destination_transport) = loopback_pair();
            let (source_tx, source_rx) = source_transport.split();
            let source_transport = FrameTransport::new(
                Box::new(ResizeCaptureTx {
                    inner: source_tx,
                    frames: Arc::clone(&resize_frames),
                }),
                source_rx,
            )
            .with_local_addr(loopback());
            let (destination_tx, destination_rx) = destination_transport.split();
            let destination_transport = FrameTransport::new(
                Box::new(CancelOnResizeAckTx {
                    inner: destination_tx,
                    fired: Arc::clone(&cancellation_fired),
                }),
                destination_rx,
            )
            .with_local_addr(loopback());
            let session = tokio::spawn(async move {
                tokio::join!(
                    run_source(source_cfg, source_transport, source),
                    run_destination(
                        dest_cfg,
                        destination_transport,
                        DestinationTarget::Fixed(dst_root)
                    ),
                )
            });

            payload_gate.wait_for_entered(4).await;
            for _ in 0..3 {
                assert_eq!(
                    submit_dial_sample(&sample_tx, 1024, 0.0).await.proposal,
                    None
                );
            }
            let (reply, _pending_reply) = tokio::sync::oneshot::channel();
            sample_tx
                .send(DialTestSample {
                    delta_bytes: 1024,
                    blocked_ratio: 0.0,
                    reply,
                })
                .expect("test tuner remains alive");

            let (source_result, destination_result) =
                tokio::time::timeout(std::time::Duration::from_secs(30), session)
                    .await
                    .expect("cancelled resize session timed out")
                    .expect("cancelled resize session task panicked");
            let source_error = source_result.expect_err("cancel must fail SOURCE");
            let _ = destination_result.expect_err("cancel must fail DESTINATION");
            assert!(cancellation_fired.load(Ordering::Acquire));
            assert!(
                format!("{source_error:#}").contains("injected cancellation during resize"),
                "source returned: {source_error:#}"
            );
            assert_eq!(resize_frames.lock().unwrap().len(), 1);
            let events = events.lock().unwrap();
            assert!(events.iter().any(|event| {
                event.endpoint_role == SessionPhaseRole::Source && event.event == "dial_pending"
            }));
            assert_data_plane_abort_accounting(&events, 4, 5);
            assert!(
                !events.iter().any(|event| {
                    event.endpoint_role == SessionPhaseRole::Source
                        && event.event == "dial_settlement"
                }),
                "faulted accepted transport must not be rewritten as a refusal"
            );
            assert!(!events.iter().any(|event| event.event == "summary_sent"));
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    fn dial_event_semantics(
        events: &[crate::remote::transfer::session_phase::SessionPhaseEvent],
    ) -> Vec<(
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
        Option<u32>,
        Option<u32>,
        Option<u32>,
        Option<bool>,
    )> {
        events
            .iter()
            .filter(|event| {
                event.endpoint_role == SessionPhaseRole::Source && event.event.starts_with("dial_")
            })
            .map(|event| {
                (
                    event.event,
                    event.action,
                    event.reason,
                    event.epoch,
                    event.target_streams,
                    event.live_streams,
                    event.accepted,
                )
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn short_sessions_emit_one_terminal_sample_without_a_periodic_sample() {
        let phases = [(4, 0, 0.0, 0)];
        for role in [TransferRole::Source, TransferRole::Destination] {
            for file_bytes in [0, 17] {
                let run = run_dial_trace_script_with_fixture(
                    role,
                    constrained_profile(4),
                    &phases,
                    true,
                    1,
                    file_bytes,
                )
                .await;
                assert!(
                    !run.events.iter().any(|event| event.event == "dial_sample"),
                    "injected sampler emitted without an input for {role:?}/{file_bytes}"
                );
                let terminal: Vec<_> = run
                    .events
                    .iter()
                    .filter(|event| {
                        event.endpoint_role == SessionPhaseRole::Source
                            && event.event == "dial_terminal_sample"
                    })
                    .collect();
                assert_eq!(terminal.len(), 1, "one terminal sample for {role:?}");
                let terminal = terminal[0];
                assert_eq!(terminal.terminal_payload_bytes, Some(file_bytes as u64));
                assert!(terminal.terminal_blocked_ns.is_some());
                assert_eq!(terminal.terminal_streams, Some(4));
                assert_eq!(terminal.live_streams, Some(4));
                assert_eq!(terminal.peak_streams, Some(4));
                assert_eq!(terminal.receiver_ceiling, Some(4));
                assert_eq!(terminal.sample_bytes, None);
                assert_eq!(terminal.sample_blocked_ns, None);
                assert_eq!(terminal.sample_streams, None);
                assert!(!run.events.iter().any(|event| {
                    event.endpoint_role == SessionPhaseRole::Destination
                        && event.event == "dial_terminal_sample"
                }));
                let complete = run
                    .events
                    .iter()
                    .find(|event| {
                        event.endpoint_role == SessionPhaseRole::Source
                            && event.event == "data_plane_complete"
                    })
                    .expect("SOURCE completion follows the terminal sample");
                assert!(terminal.producer_seq < complete.producer_seq);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dial_observer_is_inert_and_reports_peak_separately_from_final() {
        let phases = [(7, 1024, 0.0, 0), (1, 1024, 1.0, 0), (3, 1024, 0.0, 0)];
        let mut observed_runs = Vec::new();
        for role in [TransferRole::Source, TransferRole::Destination] {
            let off = run_dial_trace_script_with_fixture(
                role,
                constrained_profile(17),
                &phases,
                false,
                31,
                129 * 1024,
            )
            .await;
            let on = run_dial_trace_script_with_fixture(
                role,
                constrained_profile(17),
                &phases,
                true,
                31,
                129 * 1024,
            )
            .await;

            assert!(off.events.is_empty(), "observer OFF emitted for {role:?}");
            assert_eq!(off.steps, on.steps, "observer changed policy for {role:?}");
            assert_eq!(off.summary, on.summary);
            assert_eq!(off.needed_paths, on.needed_paths);
            assert_eq!(off.final_streams, 3);
            assert_eq!(on.final_streams, 3);
            assert_eq!(on.add_tokens.len(), 5, "4→7 then 1→3 opens five sockets");

            let terminal: Vec<_> = on
                .events
                .iter()
                .filter(|event| {
                    event.endpoint_role == SessionPhaseRole::Source
                        && event.event == "dial_terminal_sample"
                })
                .collect();
            assert_eq!(terminal.len(), 1);
            assert_eq!(
                terminal[0].terminal_payload_bytes,
                Some(31 * 129 * 1024),
                "terminal fold covers all payload-only stream counters"
            );
            assert!(terminal[0].terminal_blocked_ns.is_some());
            assert_eq!(
                terminal[0].terminal_streams,
                Some(9),
                "initial, removed, and later ADD probes all survive"
            );
            assert_eq!(terminal[0].live_streams, Some(3));
            assert_eq!(terminal[0].peak_streams, Some(7));
            assert_eq!(terminal[0].receiver_ceiling, Some(17));
            assert!(!on.events.iter().any(|event| {
                event.endpoint_role == SessionPhaseRole::Destination
                    && event.event == "dial_terminal_sample"
            }));

            let samples: Vec<_> = on
                .events
                .iter()
                .filter(|event| {
                    event.endpoint_role == SessionPhaseRole::Source && event.event == "dial_sample"
                })
                .collect();
            assert!(!samples.is_empty());
            assert!(samples.iter().all(|event| {
                event.reason.is_some()
                    && event.sample_bytes.is_some()
                    && event.sample_blocked_ns.is_some()
                    && event.sample_elapsed_ns.is_some()
                    && event.sample_streams.is_some()
                    && event.sample_valid.is_some()
                    && event.blocked_ratio.is_some()
                    && event.chunk_bytes.is_some()
                    && event.prefetch_count.is_some()
                    && event.tcp_buffer_bytes.is_some()
                    && event.receiver_ceiling == Some(17)
                    && event.peak_streams.is_some()
                    && (crate::dial::blocked_ratio(
                        event.sample_blocked_ns.unwrap(),
                        std::time::Duration::from_nanos(event.sample_elapsed_ns.unwrap()),
                        event.sample_streams.unwrap() as usize,
                    ) - event.blocked_ratio.unwrap())
                    .abs()
                        <= 1e-12
            }));
            assert_eq!(
                on.events
                    .iter()
                    .filter(|event| {
                        event.endpoint_role == SessionPhaseRole::Source
                            && event.event == "dial_pending"
                    })
                    .count(),
                on.steps.len()
            );
            assert_eq!(
                on.events
                    .iter()
                    .filter(|event| {
                        event.endpoint_role == SessionPhaseRole::Source
                            && event.event == "dial_settlement"
                            && event.accepted == Some(true)
                    })
                    .count(),
                on.steps.len()
            );
            for endpoint_role in [SessionPhaseRole::Source, SessionPhaseRole::Destination] {
                let complete: Vec<_> = on
                    .events
                    .iter()
                    .filter(|event| {
                        event.endpoint_role == endpoint_role && event.event == "data_plane_complete"
                    })
                    .collect();
                assert_eq!(complete.len(), 1, "one completion for {endpoint_role:?}");
                assert_eq!(complete[0].live_streams, Some(3));
                assert_eq!(complete[0].peak_streams, Some(7));
                assert_eq!(complete[0].receiver_ceiling, Some(17));
            }

            let dial_json = serde_json::to_string(
                &on.events
                    .iter()
                    .filter(|event| event.event.starts_with("dial_"))
                    .collect::<Vec<_>>(),
            )
            .expect("dial events serialize");
            assert!(!dial_json.contains("f00.bin"));
            assert!(!dial_json.contains("token"));
            observed_runs.push(on);
        }

        assert_eq!(observed_runs[0].steps, observed_runs[1].steps);
        assert_eq!(observed_runs[0].summary, observed_runs[1].summary);
        assert_eq!(
            dial_event_semantics(&observed_runs[0].events),
            dial_event_semantics(&observed_runs[1].events),
            "semantic dial trace must not depend on who initiated"
        );
    }

    /// otp-10c-2 review F4: the mirror delete pass containment-checks
    /// every planned target against the canonical destination root
    /// before any filesystem op. The wiring was unpinned (a mutation
    /// deleting the `contained(...)` call survived the suite): with a
    /// canonical root that does NOT contain the destination, the pass
    /// must refuse before deleting anything — and with the real root
    /// it deletes normally (the control arm, so this can't pass
    /// vacuously).
    #[test]
    fn mirror_delete_pass_containment_check_gates_every_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(dst.join("extraneous.txt"), b"x").unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = elsewhere.canonicalize().unwrap();

        let source_files: HashSet<String> = HashSet::new(); // everything is extraneous
        let filter = crate::fs_enum::FileFilter::default();
        let abort = AtomicBool::new(false);

        // Foreign canonical root → the containment check must refuse
        // the deletion and leave the file alone.
        let err = mirror_delete_pass(
            &dst,
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            Some(&elsewhere),
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect_err("a target outside the canonical root must refuse");
        assert!(
            format!("{err:#}").contains("mirror delete containment"),
            "got: {err:#}"
        );
        assert!(
            dst.join("extraneous.txt").exists(),
            "nothing may be deleted once containment refuses"
        );

        // Control: the real canonical root deletes the extraneous file.
        let real_root = crate::path_safety::canonical_dest_root(&dst).unwrap();
        let deleted = mirror_delete_pass(
            &dst,
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            Some(&real_root),
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect("in-root deletion proceeds");
        assert_eq!(deleted, (1, 0));
        assert!(!dst.join("extraneous.txt").exists());
    }

    /// TREE_FIDELITY D10 (slice 2): `mirror`'s deletion removes each entry
    /// relative to the directory that holds it, never through a link. The
    /// pass plans `sub/victim.txt` and `sub` as extraneous; before the
    /// removal, `sub` is exchanged for a link to another tree with a
    /// `victim.txt` of its own. That tree's file stays. Checked by its path
    /// and removed by that path again, it was deleted.
    #[cfg(unix)]
    #[test]
    fn mirror_delete_pass_never_removes_through_a_link_put_on_the_way() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dst.join("sub/victim.txt"), b"planned").unwrap();
        std::fs::write(outside.join("victim.txt"), b"keep").unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst).unwrap();
        let (sub, saved, to) = (dst.join("sub"), dst.join("sub.saved"), outside.clone());
        let _seam = crate::deletion::between_each_in_tests(move |stage, _| {
            if stage == "removing a planned entry"
                && std::fs::symlink_metadata(&sub).is_ok_and(|found| found.is_dir())
            {
                std::fs::rename(&sub, &saved).unwrap();
                std::os::unix::fs::symlink(&to, &sub).unwrap();
            }
        });
        let result = mirror_delete_pass(
            &dst,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &[],
            &crate::fs_enum::FileFilter::default(),
            &[],
            false,
            Some(&canonical),
            &AtomicBool::new(false),
            true,
            &mut |_, _| {},
        );
        assert!(
            std::fs::symlink_metadata(dst.join("sub")).is_ok_and(|sub| sub.is_symlink()),
            "the seam ran"
        );
        assert_eq!(
            std::fs::read(outside.join("victim.txt")).unwrap(),
            b"keep",
            "nothing is deleted through a link: {result:?}"
        );
        assert!(result.is_err(), "{result:?}");
    }

    /// cr-r50-1: a source whose scan also could not read the time of
    /// `filler` — entries that stand nowhere, there to spend the scan
    /// report's budget.
    struct FilledReportSource {
        inner: FsTransferSource,
        filler: Vec<crate::remote::transfer::source::Unreadable>,
    }

    #[async_trait::async_trait]
    impl TransferSource for FilledReportSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            unreadable_paths
                .lock()
                .expect("unreadable list")
                .extend(self.filler.iter().cloned());
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-r50-1: where the scan's report of the entries that failed does not
    /// name every one — past its bound — a mirror deletes nothing, on the
    /// wire as locally: an entry it does not name cannot be shielded. Two
    /// entries' times cannot be read; the report has room for the first
    /// alone. The mirror deleted the second's destination file (and the
    /// extraneous file); it now leaves all three, and still copies.
    #[tokio::test]
    async fn a_mirror_whose_failures_are_not_all_named_deletes_nothing() {
        use crate::remote::transfer::source::{
            time_unreadable_at, Unreadable, UnreadableKind, TIME_UNREADABLE_REASON,
        };
        let reason_len = format!("source: {TIME_UNREADABLE_REASON}").len();
        // `ScanFailureReport`'s measure of one entry named by its text.
        let cost = |path: &str| path.len() + reason_len + 8;
        let budget = crate::remote::transfer::sink::MAX_WIRE_FAILED_PATHS_ENCODED_BYTES;
        // Filler that sorts first and leaves room for `z1.txt` alone.
        let mut room = budget - cost("z1.txt");
        let mut filler = Vec::new();
        while room > 0 {
            let len = if room >= 2 * 4096 { 4096 } else { room };
            let index = filler.len();
            let mut path = format!("a/{index:06}/");
            let pad = len - reason_len - 8 - path.len();
            path.push_str(&"x".repeat(pad));
            assert_eq!(cost(&path), len);
            room -= len;
            filler.push(Unreadable {
                path,
                raw: None,
                reason: TIME_UNREADABLE_REASON.to_string(),
                kind: UnreadableKind::TimeUnread,
            });
        }
        let fillers = filler.len() as u64;

        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root) = (root.join("src"), root.join("dst"));
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            for name in ["z1.txt", "z2.txt"] {
                std::fs::write(src_root.join(name), b"source").unwrap();
                std::fs::write(dst_root.join(name), b"theirs").unwrap();
            }
            std::fs::write(dst_root.join("extra.txt"), b"extraneous").unwrap();
            let _z1 = time_unreadable_at(src_root.join("z1.txt"));
            let _z2 = time_unreadable_at(src_root.join("z2.txt"));

            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                mirror_enabled: true,
                mirror_kind: MirrorMode::All as i32,
                ..Default::default()
            };
            let (source_endpoint, dest_endpoint) = match initiator_role {
                TransferRole::Source => {
                    (SessionEndpoint::initiator(open), SessionEndpoint::Responder)
                }
                _ => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
            };
            let source_cfg = SourceSessionConfig {
                instruments: Default::default(),
                hello: HelloConfig::default(),
                endpoint: source_endpoint,
                plan_options: PlanOptions::default(),
                data_plane_host: None,
            };
            let destination_cfg = DestinationSessionConfig {
                hello: HelloConfig::default(),
                endpoint: dest_endpoint,
                data_plane_host: None,
                receiver_capacity: None,
                instruments: Default::default(),
                local_apply: None,
            };
            let source: Arc<dyn TransferSource> = Arc::new(FilledReportSource {
                inner: FsTransferSource::new(src_root.clone()),
                filler: filler.clone(),
            });
            let (source_transport, destination_transport) = transport::in_process_pair();
            let (source_result, destination_result) = tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(
                    destination_cfg,
                    destination_transport,
                    DestinationTarget::Fixed(dst_root.clone())
                )
            );
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let destination = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"));
            assert_eq!(
                destination.summary.files_failed,
                fillers + 2,
                "{initiator_role:?}: every entry that failed is counted"
            );
            assert_eq!(destination.summary.entries_deleted, 0, "{initiator_role:?}");
            assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
            for name in ["z1.txt", "z2.txt"] {
                assert_eq!(
                    std::fs::read(dst_root.join(name))
                        .unwrap_or_else(|e| panic!("{initiator_role:?}: {name}: {e}")),
                    b"theirs",
                    "{initiator_role:?}: {name}"
                );
            }
            assert!(
                dst_root.join("extra.txt").exists(),
                "{initiator_role:?}: a mirror that cannot name a failure deletes nothing"
            );
        }
    }

    /// One in-stream wire session of `open` from `source` into `dst_root`,
    /// the roles laid out as `open.initiator_role` says.
    async fn run_in_stream_session(
        open: SessionOpen,
        source: Arc<dyn TransferSource>,
        dst_root: &Path,
    ) -> (Result<TransferSummary>, Result<DestinationOutcome>) {
        let (source_endpoint, dest_endpoint) = match open.initiator_role() {
            TransferRole::Source => (SessionEndpoint::initiator(open), SessionEndpoint::Responder),
            _ => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
        };
        let source_cfg = SourceSessionConfig {
            instruments: Default::default(),
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: None,
        };
        let destination_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (source_transport, destination_transport) = transport::in_process_pair();
        tokio::join!(
            run_source(source_cfg, source_transport, source),
            run_destination(
                destination_cfg,
                destination_transport,
                DestinationTarget::Fixed(dst_root.to_path_buf())
            )
        )
    }

    /// TREE_FIDELITY slice 5: a source whose links' targets read as stored
    /// by the other family of system — what a Windows source's would be to a
    /// Unix destination, and the reverse. No source here stores one: the
    /// family of each link entry is told otherwise.
    #[cfg(target_os = "linux")]
    struct OtherFamilySource {
        inner: FsTransferSource,
    }

    #[cfg(target_os = "linux")]
    #[async_trait::async_trait]
    impl TransferSource for OtherFamilySource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(64);
            let task = tokio::spawn(async move {
                while let Some(mut header) = inner_rx.recv().await {
                    if let Some(link) = header.link.as_mut() {
                        link.family = crate::generated::LinkFamily::Windows as i32;
                    }
                    if tx.send(header).await.is_err() {
                        break;
                    }
                }
            });
            scan.add_auxiliary(task);
            (rx, scan)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// A source that says the directory `x` is a link to `real` — its own
    /// entry dropped, a link's put in its place before what is beneath it —
    /// and still sends the file beneath: the manifest a peer could send of a
    /// name that is a link and a directory at once (two names that are one
    /// where the destination folds case come to the same).
    #[cfg(target_os = "linux")]
    struct LinkOverDirectorySource {
        inner: FsTransferSource,
    }

    #[cfg(target_os = "linux")]
    #[async_trait::async_trait]
    impl TransferSource for LinkOverDirectorySource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut inner_rx, mut scan) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(64);
            let task = tokio::spawn(async move {
                let mut said = false;
                while let Some(header) = inner_rx.recv().await {
                    if header.relative_path == "x" {
                        continue;
                    }
                    if !said && header.relative_path.starts_with("x/") {
                        said = true;
                        let link = crate::link::header(
                            "x".into(),
                            None,
                            b"real".to_vec(),
                            crate::generated::LinkPointsTo::Directory,
                        );
                        if tx.send(link).await.is_err() {
                            break;
                        }
                    }
                    if tx.send(header).await.is_err() {
                        break;
                    }
                }
            });
            scan.add_auxiliary(task);
            (rx, scan)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// TREE_FIDELITY D5 (slice 5): nothing in the same run is written through
    /// a link it carries — a link is made only once every payload has landed.
    /// A manifest that names `x` a link to `real` and sends `x/f` too: `x/f`
    /// lands in a directory `x` of its own, `real` is left as it was, and
    /// the link, whose name the file's directory took meanwhile, fails as a
    /// link's — nothing is made over it. Made before the payloads, the link
    /// stood first and the file was written through it into `real`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_link_is_made_only_once_every_payload_has_landed() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root) = (root.join("src"), root.join("dst"));
            std::fs::create_dir_all(src_root.join("x")).unwrap();
            std::fs::write(src_root.join("x/f"), b"file").unwrap();
            std::fs::create_dir_all(dst_root.join("real")).unwrap();
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(LinkOverDirectorySource {
                    inner: FsTransferSource::new(src_root.clone()),
                }),
                &dst_root,
            )
            .await;
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            let x = std::fs::symlink_metadata(dst_root.join("x")).unwrap();
            assert!(
                x.is_dir(),
                "{initiator_role:?}: x is a directory of its own"
            );
            assert_eq!(std::fs::read(dst_root.join("x/f")).unwrap(), b"file");
            assert_eq!(
                std::fs::read_dir(dst_root.join("real")).unwrap().count(),
                0,
                "{initiator_role:?}: nothing written through the link"
            );
            assert_eq!(summary.links_made, 0, "{initiator_role:?}: {summary:?}");
            assert_eq!(summary.files_failed, 1, "{initiator_role:?}: {summary:?}");
            assert_eq!(summary.failures[0].relative_path, "x");
            assert_eq!(
                summary.failures[0].entry_kind,
                crate::generated::ManifestEntryKind::Link as i32
            );
        }
    }

    /// TREE_FIDELITY D6 (slice 5): a link's target stored by the other family
    /// of system is not put together for this destination yet — that entry
    /// fails in a kind of its own (`LinkFailure::OtherFamily`), said as a
    /// link's, what stands at its name left as it is, the rest copied — on
    /// the wire, in both layouts.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_link_of_the_other_family_fails_in_a_kind_of_its_own() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root) = (root.join("src"), root.join("dst"));
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            std::os::unix::fs::symlink("good.txt", src_root.join("win")).unwrap();
            std::fs::write(dst_root.join("win"), b"stands").unwrap();
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(OtherFamilySource {
                    inner: FsTransferSource::new(src_root.clone()),
                }),
                &dst_root,
            )
            .await;
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            assert_eq!(summary.files_failed, 1, "{initiator_role:?}: {summary:?}");
            let failed = &summary.failures[0];
            assert_eq!(failed.relative_path, "win");
            assert_eq!(
                failed.link_failure,
                crate::generated::LinkFailure::OtherFamily as i32,
                "{initiator_role:?}"
            );
            assert_eq!(
                failed.entry_kind,
                crate::generated::ManifestEntryKind::Link as i32
            );
            assert_eq!(
                summary.failed_paths_kind,
                vec![crate::generated::ManifestEntryKind::Link as i32]
            );
            assert_eq!(summary.links_made, 0);
            assert_eq!(std::fs::read(dst_root.join("win")).unwrap(), b"stands");
            assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
        }
    }

    /// TREE_FIDELITY D9, D10 (slice 4): what the source does not carry rides
    /// to the destination by every exact name, in frames bounded each, as
    /// many as it takes — none dropped. Ten thousand FIFOs whose names cannot
    /// ride one frame: several frames, each under the bound, every name
    /// counted, and on a mirror of either scope, every counterpart at the
    /// destination kept and the unrelated entry removed — with the source the
    /// initiator and the responder alike.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_names_not_carried_ride_bounded_frames_every_one() {
        use prost::Message as _;
        use std::os::unix::ffi::OsStrExt as _;
        struct Counting {
            inner: Box<dyn transport::FrameTx>,
            frames: Arc<StdMutex<Vec<usize>>>,
        }
        #[async_trait::async_trait]
        impl transport::FrameTx for Counting {
            async fn send(&mut self, frame: TransferFrame) -> Result<()> {
                if let Some(Frame::ManifestNotCarried(names)) = &frame.frame {
                    self.frames
                        .lock()
                        .unwrap()
                        .push(names.entries.len().max(names.encoded_len()));
                }
                self.inner.send(frame).await
            }
        }
        const HOW_MANY: usize = 10_000;
        let name = |at: usize| format!("{at:05}-{}", "n".repeat(120));
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let src_root = root.join("src");
        std::fs::create_dir_all(src_root.join("p")).unwrap();
        for at in 0..HOW_MANY {
            let path =
                std::ffi::CString::new(src_root.join("p").join(name(at)).as_os_str().as_bytes())
                    .unwrap();
            // SAFETY: a NUL-terminated path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
        }
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            for scope in [MirrorMode::FilteredSubset, MirrorMode::All] {
                let case = format!("{initiator_role:?}, {scope:?}");
                let dst_root = root.join(format!("dst-{}-{}", initiator_role as i32, scope as i32));
                std::fs::create_dir_all(dst_root.join("p")).unwrap();
                for at in 0..HOW_MANY {
                    std::fs::write(dst_root.join("p").join(name(at)), b"kept").unwrap();
                }
                std::fs::write(dst_root.join("p/unrelated"), b"goes").unwrap();
                let open = SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    mirror_enabled: true,
                    mirror_kind: scope as i32,
                    ..Default::default()
                };
                let (source_endpoint, dest_endpoint) = match initiator_role {
                    TransferRole::Source => {
                        (SessionEndpoint::initiator(open), SessionEndpoint::Responder)
                    }
                    _ => (SessionEndpoint::Responder, SessionEndpoint::initiator(open)),
                };
                let source_cfg = SourceSessionConfig {
                    instruments: Default::default(),
                    hello: HelloConfig::default(),
                    endpoint: source_endpoint,
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                };
                let destination_cfg = DestinationSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: dest_endpoint,
                    data_plane_host: None,
                    receiver_capacity: None,
                    instruments: Default::default(),
                    local_apply: None,
                };
                let frames: Arc<StdMutex<Vec<usize>>> = Arc::default();
                let (source_transport, destination_transport) = transport::in_process_pair();
                let (tx, rx) = source_transport.split();
                let source_transport = transport::FrameTransport::new(
                    Box::new(Counting {
                        inner: tx,
                        frames: Arc::clone(&frames),
                    }),
                    rx,
                );
                let source: Arc<dyn TransferSource> =
                    Arc::new(FsTransferSource::new(src_root.clone()));
                let (source_result, destination_result) = tokio::join!(
                    run_source(source_cfg, source_transport, source),
                    run_destination(
                        destination_cfg,
                        destination_transport,
                        DestinationTarget::Fixed(dst_root.clone())
                    )
                );
                source_result.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
                let outcome = destination_result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                let frames = frames.lock().unwrap().clone();
                assert!(frames.len() > 1, "{case}: several frames, {frames:?}");
                assert!(
                    frames
                        .iter()
                        .all(|bytes| *bytes <= crate::not_carried::MAX_NOT_CARRIED_FRAME_BYTES + 64),
                    "{case}: each bounded, {frames:?}"
                );
                let counts =
                    crate::not_carried::NotCarriedCounts::from_wire(&outcome.summary.not_carried);
                assert_eq!(counts.fifo, HOW_MANY as u64, "{case}");
                assert_eq!(
                    std::fs::read_dir(dst_root.join("p")).unwrap().count(),
                    HOW_MANY,
                    "{case}: every counterpart kept"
                );
                assert!(!dst_root.join("p/unrelated").exists(), "{case}");
            }
        }
    }

    /// TRANSFER_RULINGS T3: a run resuming many files holds a bounded
    /// number of them at once — at the source, at most
    /// `MAX_RESUMES_IN_HAND` opened and not yet handed to their records
    /// (each holds a descriptor and a buffer), the rest waiting as they
    /// came; at the destination no descriptor at all between windows (on
    /// Unix). Forty files, each compared past its first window: every one
    /// lands, only what is missing is sent.
    #[tokio::test]
    async fn a_run_resuming_many_files_holds_a_bounded_number_at_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        let bs = MIN_RESUME_BLOCK_SIZE;
        let first = crate::copy::resume_first_window_blocks(bs) as usize;
        let files = MAX_RESUMES_IN_HAND + 8;
        for n in 0..files {
            let data: Vec<u8> = (0..(first + 4) * bs)
                .map(|i| ((i + n) % 251) as u8)
                .collect();
            std::fs::write(src_root.join(format!("f{n}.bin")), &data).unwrap();
            let partial = dst_root.join(format!("f{n}.bin"));
            std::fs::write(&partial, &data[..(first + 2) * bs]).unwrap();
        }
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            in_stream_bytes: true,
            resume: Some(crate::generated::ResumeSettings {
                enabled: true,
                block_size: bs as u32,
            }),
            ..Default::default()
        };
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, destination_result) =
            run_in_stream_session(open, source, &dst_root).await;
        source_result.expect("source");
        let destination = destination_result.expect("destination");
        assert_eq!(destination.summary.files_resumed, files as u64);
        assert_eq!(
            destination.summary.bytes_transferred,
            (files * 2 * bs) as u64,
            "only what is missing is sent"
        );
        for n in 0..files {
            assert_eq!(
                std::fs::read(dst_root.join(format!("f{n}.bin"))).unwrap(),
                std::fs::read(src_root.join(format!("f{n}.bin"))).unwrap()
            );
        }
        let most = MOST_RESUMES_IN_HAND.load(Ordering::SeqCst);
        assert!(
            most > 0 && most <= MAX_RESUMES_IN_HAND,
            "{most} resumed files in hand at once"
        );
    }

    /// TRANSFER_RULINGS T3: what an unfinished resume leaves — the
    /// source's beginning written, the rest of its length a hole — is hashed
    /// to where its data ends and no further: the destination says it holds
    /// those blocks alone, and the rest is sent.
    #[tokio::test]
    async fn a_partial_is_hashed_to_its_first_hole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let bs = MIN_RESUME_BLOCK_SIZE;
        let partial = root.join("r.bin");
        std::fs::write(&partial, vec![7u8; 3 * bs]).unwrap();
        // One byte longer than a source of 40 blocks, as a resume leaves it.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&partial)
            .unwrap()
            .set_len(40 * bs as u64 + 1)
            .unwrap();
        // Whether this filesystem says where the hole is, asked of the file
        // (on Linux, the one system asked).
        #[cfg(target_os = "linux")]
        let says = {
            use std::os::unix::io::AsRawFd as _;
            let file = std::fs::File::open(&partial).unwrap();
            // SAFETY: the descriptor is open for the call.
            let hole = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_HOLE) };
            hole >= 0 && (hole as u64) < 40 * bs as u64
        };
        #[cfg(not(target_os = "linux"))]
        let says = false;
        if !says {
            eprintln!(
                "could not run: holes are asked of Linux alone, or this filesystem keeps none"
            );
            return;
        }
        let window =
            resume_hash_first_window(&root, None, "r.bin", None, Some(0o100644), bs, u64::MAX)
                .await
                .expect("a first window");
        assert_eq!(window.hashes.len(), 3, "to where the data ends");
        assert_eq!(window.blocks_held, 3);
        assert!(window.next.is_none(), "and no more to come");
    }

    /// A hole that data follows — a sparse file, not an unfinished one — is
    /// hashed as any block is: the whole file is held.
    #[tokio::test]
    async fn a_sparse_partial_is_hashed_whole() {
        use std::io::{Seek, SeekFrom, Write};
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let bs = MIN_RESUME_BLOCK_SIZE;
        let partial = root.join("r.bin");
        let mut file = std::fs::File::create(&partial).unwrap();
        file.write_all(&vec![7u8; bs]).unwrap();
        file.seek(SeekFrom::Start(20 * bs as u64)).unwrap();
        file.write_all(&vec![9u8; bs]).unwrap();
        drop(file);
        let window =
            resume_hash_first_window(&root, None, "r.bin", None, Some(0o100644), bs, u64::MAX)
                .await
                .expect("a first window");
        assert_eq!(window.blocks_held, 21);
        assert_eq!(window.hashes.len(), 21);
    }

    /// TRANSFER_RULINGS T3, the destination's half: between two windows of
    /// a partial's hashes nothing of it is held open on Unix — each later
    /// window opens the name again, held to the version the first was of.
    #[tokio::test]
    async fn no_descriptor_is_held_between_windows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let bs = MIN_RESUME_BLOCK_SIZE;
        std::fs::write(root.join("r.bin"), vec![7u8; 4 * bs]).unwrap();
        let window = resume_hash_first_window(&root, None, "r.bin", None, Some(0o100644), bs, 2)
            .await
            .expect("a first window");
        assert_eq!(window.hashes.len(), 2);
        let next = window.next.expect("more to come");
        assert_eq!(
            next.file.is_none(),
            cfg!(unix),
            "held between windows only off Unix"
        );
        let second = resume_hash_next_window(next, 2)
            .await
            .expect("the second window");
        assert_eq!(second.first_block, 2);
        assert_eq!(second.hashes.len(), 2);
        assert!(second.next.is_none(), "and no more");
    }

    /// TRANSFER_RULINGS T3: every window of a resumed file's hashes is of
    /// the file as it was first looked at. One written to after the first
    /// windows were sent — while the last is hashed, so only the look after
    /// that window can see it — has its hashes withdrawn: the source sends every block, the ones it had matched
    /// too, the hold replaces the file it now finds with a fresh partial,
    /// and the result is the source's, byte for byte. Had the source kept
    /// the blocks it matched, the fresh partial would lack them.
    #[tokio::test]
    async fn a_partial_changed_between_windows_is_sent_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        let bs = MIN_RESUME_BLOCK_SIZE;
        let blocks = 64usize;
        let data: Vec<u8> = (0..blocks * bs).map(|i| (i % 253) as u8).collect();
        std::fs::write(src_root.join("f.bin"), &data).unwrap();
        let partial = dst_root.join("f.bin");
        std::fs::write(&partial, &data).unwrap();
        std::fs::set_times(
            &partial,
            std::fs::FileTimes::new()
                .set_modified(crate::wire_metadata::system_time_of(1_600_000_000)),
        )
        .unwrap();
        let first = crate::copy::resume_first_window_blocks(bs) as usize;
        let second = crate::copy::resume_next_window_blocks(first as u64, bs) as usize;
        assert!(first + second < blocks, "a third window, the last");
        let hashed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hashed);
        let hook: BetweenHashedBlocksHook = Arc::new(move |at: &Path| {
            // The first block of the last window: write to the file.
            if counted.fetch_add(1, Ordering::SeqCst) + 1 == first + second + 1 {
                use std::io::{Seek, SeekFrom, Write};
                let mut file = std::fs::OpenOptions::new().write(true).open(at).unwrap();
                file.seek(SeekFrom::Start((blocks as u64 - 2) * bs as u64))
                    .unwrap();
                file.write_all(b"written meanwhile").unwrap();
                file.set_modified(crate::wire_metadata::system_time_of(1_600_000_500))
                    .unwrap();
            }
        });
        BETWEEN_HASHED_BLOCKS_HOOKS
            .lock()
            .unwrap()
            .push((partial.clone(), hook));
        let open = SessionOpen {
            initiator_role: TransferRole::Source as i32,
            in_stream_bytes: true,
            resume: Some(crate::generated::ResumeSettings {
                enabled: true,
                block_size: bs as u32,
            }),
            ..Default::default()
        };
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(src_root.clone()));
        let (source_result, destination_result) =
            run_in_stream_session(open, source, &dst_root).await;
        BETWEEN_HASHED_BLOCKS_HOOKS
            .lock()
            .unwrap()
            .retain(|(at, _)| at != &partial);
        source_result.expect("source");
        let destination = destination_result.expect("destination");
        assert!(
            hashed.load(Ordering::SeqCst) > first + second,
            "the last window was hashed"
        );
        assert_eq!(
            destination.summary.files_resumed, 1,
            "{:?}",
            destination.summary
        );
        assert_eq!(
            destination.summary.bytes_transferred,
            data.len() as u64,
            "every block is sent"
        );
        assert_eq!(std::fs::read(&partial).unwrap(), data);
    }

    /// cr-r50-4, on the wire in both layouts (a push's and a pull's): a
    /// destination file of the source's size whose time cannot be read is
    /// that entry's failure — not asked for, left as it stands, counted
    /// and named with the session's failures — where it was copied over.
    #[tokio::test]
    async fn a_destination_whose_time_cannot_be_read_fails_on_the_wire() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root) = (root.join("src"), root.join("dst"));
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            std::fs::write(src_root.join("untimed.txt"), b"source").unwrap();
            std::fs::write(dst_root.join("untimed.txt"), b"theirs").unwrap();
            let _unread = crate::wire_metadata::time_unreadable_at(dst_root.join("untimed.txt"));
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                mirror_enabled: true,
                mirror_kind: MirrorMode::All as i32,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(FsTransferSource::new(src_root.clone())),
                &dst_root,
            )
            .await;
            let source_summary =
                source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            assert_eq!(source_summary, summary, "{initiator_role:?}");
            assert_eq!(
                (summary.files_transferred, summary.files_failed),
                (1, 1),
                "{initiator_role:?}: {summary:?}"
            );
            assert_eq!(summary.failed_paths, ["untimed.txt"], "{initiator_role:?}");
            assert_eq!(
                summary.failures[0].reason,
                crate::manifest::Uncomparable::DestinationTimeUnread.reason(),
                "{initiator_role:?}"
            );
            assert_eq!(
                std::fs::read(dst_root.join("untimed.txt")).unwrap(),
                b"theirs",
                "{initiator_role:?}: left as it stands, by a mirror too"
            );
            assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
        }
    }

    /// TREE_FIDELITY D2 (slice 2), on the wire in both layouts (a push's and
    /// a pull's): a directory the walk saw, exchanged for a link out of the
    /// source before its files are read, is not followed — nothing outside
    /// is read and sent, though what is outside has the very sizes the
    /// manifest promised. Its files fail, each alone; the rest lands. Read
    /// by a path built again, the bytes outside were sent as the files.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_directory_exchanged_for_a_link_before_its_read_is_not_followed() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root, outside) =
                (root.join("src"), root.join("dst"), root.join("outside"));
            std::fs::create_dir_all(src_root.join("d")).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            std::fs::write(src_root.join("d/small.txt"), b"inside").unwrap();
            std::fs::write(src_root.join("d/big.bin"), vec![b'i'; 3 << 20]).unwrap();
            std::fs::write(outside.join("small.txt"), b"SECRET").unwrap();
            std::fs::write(outside.join("big.bin"), vec![b'S'; 3 << 20]).unwrap();
            let _seam =
                crate::rooted::exchange_for_a_link_before_its_read(&src_root, "d", &outside);
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(FsTransferSource::new(src_root.clone())),
                &dst_root,
            )
            .await;
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            assert!(
                std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{initiator_role:?}: the seam ran"
            );
            for name in ["d/small.txt", "d/big.bin"] {
                if let Ok(bytes) = std::fs::read(dst_root.join(name)) {
                    assert!(
                        !bytes.contains(&b'S'),
                        "{initiator_role:?}: {name}: what lies outside the source was sent"
                    );
                }
            }
            assert_eq!(
                std::fs::read(dst_root.join("good.txt")).unwrap(),
                b"good",
                "{initiator_role:?}"
            );
            assert_eq!(summary.files_failed, 2, "{initiator_role:?}: {summary:?}");
            assert_eq!(
                summary.files_transferred, 1,
                "{initiator_role:?}: {summary:?}"
            );
        }
    }

    /// A source `src` holding `good.txt`, `d/f.txt` and `d/in/g.txt`; and
    /// outside it a tree holding names only it has (`secret.txt`,
    /// `in/secret-in.txt`) and `aside/`, where a directory moved aside goes.
    #[cfg(unix)]
    fn a_walked_tree() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root, outside, aside) = (
            root.join("src"),
            root.join("dst"),
            root.join("outside"),
            root.join("aside"),
        );
        std::fs::create_dir_all(src_root.join("d/in")).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::create_dir_all(outside.join("in")).unwrap();
        std::fs::create_dir_all(&aside).unwrap();
        std::fs::write(src_root.join("good.txt"), b"good").unwrap();
        std::fs::write(src_root.join("d/f.txt"), b"inside").unwrap();
        std::fs::write(src_root.join("d/in/g.txt"), b"in").unwrap();
        std::fs::write(outside.join("f.txt"), b"OUTSIDE!!").unwrap();
        std::fs::write(outside.join("secret.txt"), b"SECRET").unwrap();
        std::fs::write(outside.join("in/g.txt"), b"OUTSIDE").unwrap();
        std::fs::write(outside.join("in/secret-in.txt"), b"SECRET").unwrap();
        (tmp, src_root, dst_root, outside, aside)
    }

    /// No name only the tree outside has was listed: none was sent, none
    /// was tried and failed.
    #[cfg(unix)]
    fn nothing_outside_was_listed(summary: &TransferSummary, dst_root: &Path, case: &str) {
        for path in &summary.failed_paths {
            assert!(
                !path.contains("secret"),
                "{case}: {path} was listed: {summary:?}"
            );
        }
        // TREE_FIDELITY D2 (slice 5): a directory that is a link when the walk
        // reaches it is carried as the link it then is — its target, never
        // what lies beneath it. The destination holds that link (what is read
        // through it is the outside tree itself, nothing of it copied).
        if std::fs::symlink_metadata(dst_root.join("d")).is_ok_and(|d| d.is_symlink()) {
            assert_eq!(summary.links_made, 1, "{case}: {summary:?}");
            return;
        }
        for name in ["d/secret.txt", "d/in/secret-in.txt"] {
            assert!(
                std::fs::symlink_metadata(dst_root.join(name)).is_err(),
                "{case}: {name}, of the tree outside, arrived"
            );
        }
    }

    /// TREE_FIDELITY D2 (slice 2), on the wire in both layouts (a push's and
    /// a pull's): a source directory exchanged for a link out of the source
    /// WHILE THE TREE IS WALKED — after its parent was listed, before it is
    /// entered — is a link when the walk reaches it: nothing beneath what it
    /// points to is listed, so nothing of it is sent or even tried; the rest
    /// lands, exit 0. The control, nothing exchanged, sends every file.
    /// Walked by path, the outside tree's names entered the manifest and
    /// each failed at its read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_directory_exchanged_for_a_link_while_it_is_walked_is_not_walked_through() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            for exchanged in [false, true] {
                let (_tmp, src_root, dst_root, outside, aside) = a_walked_tree();
                let _seam = exchanged.then(|| {
                    crate::enumeration::walk_by_descriptor_tests::exchange_for_a_link_before_it_is_entered(
                        &src_root,
                        "d",
                        &aside.join("d"),
                        &outside,
                    )
                });
                let open = SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    ..Default::default()
                };
                let (source_result, destination_result) = run_in_stream_session(
                    open,
                    Arc::new(FsTransferSource::new(src_root.clone())),
                    &dst_root,
                )
                .await;
                let case = format!("{initiator_role:?}, exchanged {exchanged}");
                source_result.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
                let summary = destination_result
                    .unwrap_or_else(|e| panic!("{case}: destination: {e:#}"))
                    .summary;
                assert_eq!(
                    std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
                    exchanged,
                    "{case}: the seam ran"
                );
                nothing_outside_was_listed(&summary, &dst_root, &case);
                assert_eq!(summary.files_failed, 0, "{case}: {summary:?}");
                assert_eq!(
                    summary.files_transferred,
                    if exchanged { 1 } else { 3 },
                    "{case}: {summary:?}"
                );
                assert_eq!(std::fs::read(dst_root.join("good.txt")).unwrap(), b"good");
                if !exchanged {
                    assert_eq!(std::fs::read(dst_root.join("d/in/g.txt")).unwrap(), b"in");
                }
            }
        }
    }

    /// The same at an inner component, in both layouts: the walk is in `d`
    /// when `d` is exchanged for a link out, before it enters `d/in`. The
    /// walk lists what it holds — `d/in/g.txt` as it is inside — and
    /// nothing of what the link leads to; the files it listed beneath `d`
    /// are then refused at their read (`tf-2a`), each alone. Walked by
    /// path, `d/in` was entered through the link and the outside tree's
    /// `secret-in.txt` was listed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_directory_above_exchanged_for_a_link_while_it_is_walked_is_not_walked_through(
    ) {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let (_tmp, src_root, dst_root, outside, aside) = a_walked_tree();
            let _seam = crate::enumeration::walk_by_descriptor_tests::exchange_above_for_a_link(
                &src_root,
                "d/in",
                "d",
                &aside.join("d"),
                &outside,
            );
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(FsTransferSource::new(src_root.clone())),
                &dst_root,
            )
            .await;
            let case = format!("{initiator_role:?}");
            source_result.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{case}: destination: {e:#}"))
                .summary;
            assert!(
                std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
                "{case}: the seam ran"
            );
            nothing_outside_was_listed(&summary, &dst_root, &case);
            let mut failed = summary.failed_paths.clone();
            failed.sort();
            assert_eq!(failed, ["d/f.txt", "d/in/g.txt"], "{case}: {summary:?}");
            assert_eq!(summary.files_transferred, 1, "{case}: {summary:?}");
        }
    }

    /// TREE_FIDELITY D2 and D12 (slice 2): a SERVED source — its root held
    /// by its resolver, as a daemon's is ([`ResolvedEndpoint::source_root`])
    /// — is walked beneath that root by descriptor: a directory exchanged
    /// for a link out of it while it is walked is not walked through, and
    /// nothing of what the link leads to is listed or sent. The control,
    /// nothing exchanged, sends every file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_source_exchanged_while_it_is_walked_is_not_walked_through() {
        for exchanged in [false, true] {
            let (_tmp, src_root, dst_root, outside, aside) = a_walked_tree();
            let base = src_root.parent().unwrap().to_path_buf();
            let resolver: Box<OpenResolver> = {
                let (src_root, base) = (src_root.clone(), base.clone());
                Box::new(move |_open: &SessionOpen| {
                    let (src_root, base) = (src_root.clone(), base.clone());
                    Box::pin(async move {
                        let held = crate::rooted::SourceRoot::reach_within(&src_root, &base)
                            .expect("held")
                            .expect("there");
                        Ok(ResolvedEndpoint {
                            root: src_root,
                            read_only: false,
                            source_root: Some(Arc::new(held)),
                            destination_root: None,
                        })
                    })
                })
            };
            let _seam = exchanged.then(|| {
                crate::enumeration::walk_by_descriptor_tests::exchange_for_a_link_before_it_is_entered(
                    &src_root,
                    "d",
                    &aside.join("d"),
                    &outside,
                )
            });
            let open = SessionOpen {
                initiator_role: TransferRole::Destination as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (initiator_transport, responder_transport) = transport::in_process_pair();
            let responder = run_responder(
                HelloConfig::default(),
                responder_transport,
                SourceResponderTarget::Resolve(resolver),
                DestinationTarget::Fixed(dst_root.clone()),
                ResponderInstruments::default(),
                ResponderPolicy::default(),
            );
            let cfg = DestinationSessionConfig {
                hello: HelloConfig::default(),
                endpoint: SessionEndpoint::initiator(open),
                data_plane_host: None,
                receiver_capacity: None,
                instruments: Default::default(),
                local_apply: None,
            };
            let (initiator, responder) = tokio::join!(
                run_destination(
                    cfg,
                    initiator_transport,
                    DestinationTarget::Fixed(dst_root.clone())
                ),
                responder
            );
            let case = format!("exchanged {exchanged}");
            let summary = initiator
                .unwrap_or_else(|e| panic!("{case}: destination: {e:#}"))
                .summary;
            responder.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
            assert_eq!(
                std::fs::symlink_metadata(src_root.join("d")).is_ok_and(|d| d.is_symlink()),
                exchanged,
                "{case}: the seam ran"
            );
            nothing_outside_was_listed(&summary, &dst_root, &case);
            assert_eq!(summary.files_failed, 0, "{case}: {summary:?}");
            assert_eq!(
                summary.files_transferred,
                if exchanged { 1 } else { 3 },
                "{case}: {summary:?}"
            );
        }
    }

    /// TREE_FIDELITY slice 2 (dest-link-out-ends-run's known gap), on the
    /// wire in both layouts: a destination directory the comparison found
    /// and granted, exchanged for a link out of the destination before the
    /// writers reach its files — a member of a batch of small files and a
    /// file streamed alone — fails each of those entries alone; nothing is
    /// written outside, and the rest lands. The writers' own checks ended
    /// the whole session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_put_at_an_entrys_place_after_the_comparison_fails_that_entry_alone() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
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
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(FsTransferSource::new(src_root.clone())),
                &dst_root,
            )
            .await;
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            assert!(
                std::fs::symlink_metadata(dst_root.join("a")).is_ok_and(|a| a.is_symlink()),
                "{initiator_role:?}: the seam ran"
            );
            assert_eq!(
                std::fs::read_dir(&outside).unwrap().count(),
                0,
                "{initiator_role:?}: nothing is written outside the destination"
            );
            assert_eq!(
                std::fs::read(dst_root.join("good.txt")).unwrap(),
                b"good",
                "{initiator_role:?}"
            );
            assert_eq!(
                (summary.files_transferred, summary.files_failed),
                (1, 2),
                "{initiator_role:?}: {summary:?}"
            );
            let mut failed = summary.failed_paths.clone();
            failed.sort();
            assert_eq!(failed, ["a/big.bin", "a/small.txt"], "{initiator_role:?}");
        }
    }

    /// TREE_FIDELITY D5 (slice 2), on the wire in both layouts and each way a
    /// destination reaches a place: a destination directory exchanged for a
    /// link out of the destination AFTER the writers checked its entries —
    /// between each writer's check and its open — fails each of those
    /// entries alone: nothing is written outside, nor in the directory
    /// moved aside, and the rest lands. Off Linux the open went by the name,
    /// and the link was followed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_put_on_the_way_after_the_writers_check_is_never_written_through() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            for &(way, off) in crate::copy::EACH_WAY {
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (src_root, dst_root, outside) = (
                    root.join(format!("src-{}", way.len())),
                    root.join(format!("dst-{}", way.len())),
                    root.join(format!("outside-{}", way.len())),
                );
                std::fs::create_dir_all(src_root.join("a")).unwrap();
                std::fs::create_dir_all(dst_root.join("a")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("good.txt"), b"good").unwrap();
                std::fs::write(src_root.join("a/small.txt"), b"small").unwrap();
                std::fs::write(src_root.join("a/big.bin"), vec![b'b'; 3 << 20]).unwrap();
                let _seam = crate::copy::exchange_for_a_link_before_the_write_opens(
                    &dst_root, "a", &outside,
                );
                let open = SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    ..Default::default()
                };
                let (source_result, destination_result) = run_in_stream_session(
                    open,
                    Arc::new(FsTransferSource::new(src_root.clone())),
                    &dst_root,
                )
                .await;
                source_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?}, {way}: source: {e:#}"));
                let summary = destination_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?}, {way}: destination: {e:#}"))
                    .summary;
                assert!(
                    std::fs::symlink_metadata(dst_root.join("a")).is_ok_and(|a| a.is_symlink()),
                    "{initiator_role:?}, {way}: the seam ran"
                );
                assert_eq!(
                    std::fs::read_dir(&outside).unwrap().count(),
                    0,
                    "{initiator_role:?}, {way}: nothing is written outside the destination"
                );
                assert_eq!(
                    std::fs::read_dir(dst_root.join("a.saved")).unwrap().count(),
                    0,
                    "{initiator_role:?}, {way}: nor in the directory moved aside"
                );
                assert_eq!(
                    std::fs::read(dst_root.join("good.txt")).unwrap(),
                    b"good",
                    "{initiator_role:?}, {way}"
                );
                assert_eq!(
                    (summary.files_transferred, summary.files_failed),
                    (1, 2),
                    "{initiator_role:?}, {way}: {summary:?}"
                );
            }
        }
    }

    /// diff-resolve-uncached, what a cached verdict may believe: on the wire
    /// in both layouts and each way a destination reaches a place, a place
    /// the comparison proved through the session's containment cache, then
    /// changed before its writer checks it — (a) a directory on the way
    /// exchanged for a link out, which the writer's own look at the way
    /// sees; (b) the directory a symlink inside the root points to,
    /// exchanged for a link out, while the symlink's own text stays — a
    /// change the proof does not see: the writer answers from the proof the
    /// comparison made, and its making beneath the root it holds refuses. Either way each entry there fails alone,
    /// nothing is written outside nor in the directory moved aside, and the
    /// rest lands.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_place_changed_after_the_comparison_proved_it_fails_that_entry_alone() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            for &(way, off) in crate::copy::EACH_WAY {
                for believed in [false, true] {
                    let case = format!("{initiator_role:?}, {way}, believed {believed}");
                    let tag = format!("{}-{believed}", way.len());
                    let _switched = crate::copy::kernel_walk_switched(&root, off);
                    let (src_root, dst_root, outside) = (
                        root.join(format!("src-{tag}")),
                        root.join(format!("dst-{tag}")),
                        root.join(format!("outside-{tag}")),
                    );
                    std::fs::create_dir_all(src_root.join("a")).unwrap();
                    std::fs::create_dir_all(dst_root.join("v1")).unwrap();
                    std::fs::create_dir_all(&outside).unwrap();
                    std::fs::write(src_root.join("good.txt"), b"good").unwrap();
                    std::fs::write(src_root.join("a/small.txt"), b"small").unwrap();
                    // A file of its own record, whose writer resolves its
                    // place through the session's cache; the small one rides
                    // a batch, whose writer walks each member's place.
                    std::fs::write(src_root.join("a/big.bin"), vec![b'b'; 3 << 20]).unwrap();
                    // The destination's `a`: a directory, or a symlink inside
                    // the root to one.
                    let moved = if believed {
                        std::os::unix::fs::symlink("v1", dst_root.join("a")).unwrap();
                        "v1"
                    } else {
                        std::fs::create_dir_all(dst_root.join("a")).unwrap();
                        "a"
                    };
                    let (at, saved, to) = (
                        dst_root.join(moved),
                        dst_root.join(format!("{moved}.saved")),
                        outside.clone(),
                    );
                    let once = std::sync::Once::new();
                    crate::remote::transfer::sink::BEFORE_A_WRITER_CHECKS
                        .lock()
                        .unwrap()
                        .push((
                            dst_root.join("a"),
                            Arc::new(move |_: &Path| {
                                once.call_once(|| {
                                    std::fs::rename(&at, &saved).expect("move it aside");
                                    std::os::unix::fs::symlink(&to, &at)
                                        .expect("a link in its place");
                                });
                            }),
                        ));
                    struct Cleared(PathBuf);
                    impl Drop for Cleared {
                        fn drop(&mut self) {
                            if let Ok(mut hooks) =
                                crate::remote::transfer::sink::BEFORE_A_WRITER_CHECKS.lock()
                            {
                                hooks.retain(|(under, _)| under != &self.0);
                            }
                        }
                    }
                    let _seam = Cleared(dst_root.join("a"));
                    let open = SessionOpen {
                        initiator_role: initiator_role as i32,
                        compare_mode: ComparisonMode::SizeMtime as i32,
                        in_stream_bytes: true,
                        ..Default::default()
                    };
                    let (source_result, destination_result) = run_in_stream_session(
                        open,
                        Arc::new(FsTransferSource::new(src_root.clone())),
                        &dst_root,
                    )
                    .await;
                    source_result.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
                    let summary = destination_result
                        .unwrap_or_else(|e| panic!("{case}: destination: {e:#}"))
                        .summary;
                    assert!(
                        dst_root.join(format!("{moved}.saved")).is_dir(),
                        "{case}: the seam ran"
                    );
                    assert_eq!(
                        std::fs::read_dir(&outside).unwrap().count(),
                        0,
                        "{case}: nothing is written outside the destination"
                    );
                    assert_eq!(
                        std::fs::read_dir(dst_root.join(format!("{moved}.saved")))
                            .unwrap()
                            .count(),
                        0,
                        "{case}: nor in the directory moved aside"
                    );
                    assert_eq!(
                        std::fs::read(dst_root.join("good.txt")).unwrap(),
                        b"good",
                        "{case}"
                    );
                    let mut failed = summary.failed_paths.clone();
                    failed.sort();
                    assert_eq!(
                        failed,
                        ["a/big.bin", "a/small.txt"],
                        "{case}: those entries alone: {summary:?}"
                    );
                    if believed {
                        // The record's writer answered from the proof the
                        // comparison made — the one cache — and what refused
                        // it is the root held, not a walk of its own.
                        let big = summary
                            .failures
                            .iter()
                            .find(|failure| failure.relative_path == "a/big.bin")
                            .expect("its failure");
                        assert!(
                            !big.reason.starts_with("`a` at the destination is a link"),
                            "{case}: {}",
                            big.reason
                        );
                    }
                }
            }
        }
    }

    /// TREE_FIDELITY slice 2, the same under `--resume`, on the wire in both
    /// layouts: a partial the comparison hashed, whose directory is then
    /// exchanged for a link out of the destination before its partial is
    /// held, fails alone — no block is written, nothing outside is touched —
    /// and the rest lands. The writers' own checks ended the session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_put_at_a_resumed_entrys_place_after_the_comparison_fails_that_entry_alone() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().canonicalize().expect("canonical tempdir");
            let (src_root, dst_root, outside) =
                (root.join("src"), root.join("dst"), root.join("outside"));
            std::fs::create_dir_all(src_root.join("a")).unwrap();
            std::fs::create_dir_all(dst_root.join("a")).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(src_root.join("good.txt"), b"good").unwrap();
            let mut body = vec![b'b'; 3 << 20];
            body[(2 << 20) + 5] = b'c';
            std::fs::write(src_root.join("a/big.bin"), &body).unwrap();
            // A partial: its first two blocks the source's.
            std::fs::write(dst_root.join("a/big.bin"), vec![b'b'; 2 << 20]).unwrap();
            std::fs::write(outside.join("big.bin"), vec![b'S'; 3 << 20]).unwrap();
            let _seam = crate::remote::transfer::sink::a_link_put_in_place_before_the_writer_checks(
                &dst_root, "a", &outside,
            );
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: true,
                resume: Some(crate::generated::ResumeSettings {
                    enabled: true,
                    block_size: 1 << 20,
                }),
                ..Default::default()
            };
            let (source_result, destination_result) = run_in_stream_session(
                open,
                Arc::new(FsTransferSource::new(src_root.clone())),
                &dst_root,
            )
            .await;
            source_result.unwrap_or_else(|e| panic!("{initiator_role:?}: source: {e:#}"));
            let summary = destination_result
                .unwrap_or_else(|e| panic!("{initiator_role:?}: destination: {e:#}"))
                .summary;
            assert!(
                std::fs::symlink_metadata(dst_root.join("a")).is_ok_and(|a| a.is_symlink()),
                "{initiator_role:?}: the seam ran"
            );
            assert_eq!(
                std::fs::read(outside.join("big.bin")).unwrap(),
                vec![b'S'; 3 << 20],
                "{initiator_role:?}: nothing outside is touched"
            );
            assert_eq!(
                std::fs::read(dst_root.join("good.txt")).unwrap(),
                b"good",
                "{initiator_role:?}"
            );
            assert_eq!(
                summary.failed_paths,
                ["a/big.bin"],
                "{initiator_role:?}: {summary:?}"
            );
            assert_eq!(summary.files_failed, 1, "{initiator_role:?}: {summary:?}");
        }
    }

    /// cr-r50-5, on the wire in both layouts (the source end applies the
    /// filter the open carries): only an entry the run selects fails over
    /// a time that cannot be read — an unselected `.bin` failed a run of
    /// `*.txt` — and a selected one still does.
    #[tokio::test]
    async fn only_a_selected_entry_fails_over_its_time_on_the_wire() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            for (include, failed) in [("*.txt", 0u64), ("*.bin", 1)] {
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let (src_root, dst_root) = (root.join("src"), root.join("dst"));
                std::fs::create_dir_all(&src_root).unwrap();
                std::fs::create_dir_all(&dst_root).unwrap();
                std::fs::write(src_root.join("note.txt"), b"selected").unwrap();
                std::fs::write(src_root.join("blob.bin"), b"left out").unwrap();
                let _unread =
                    crate::remote::transfer::source::time_unreadable_at(src_root.join("blob.bin"));
                let open = SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    filter: Some(FilterSpec {
                        include: vec![include.to_string()],
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let (source_result, destination_result) = run_in_stream_session(
                    open,
                    Arc::new(FsTransferSource::new(src_root.clone())),
                    &dst_root,
                )
                .await;
                source_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?} {include}: source: {e:#}"));
                let summary = destination_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?} {include}: destination: {e:#}"))
                    .summary;
                assert_eq!(
                    summary.files_failed, failed,
                    "{initiator_role:?} {include}: {summary:?}"
                );
                assert_eq!(
                    summary.files_transferred,
                    1 - failed,
                    "{initiator_role:?} {include}"
                );
            }
        }
    }

    /// unselected-vanished-blocks: a file gone between the walk and its open
    /// fails a session only when the session's filter selects it — the
    /// source asks the filter carried on the open, in either layout.
    #[tokio::test]
    async fn only_a_selected_entry_that_vanished_fails_on_the_wire() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            for (include, failed) in [("*.txt", 0u64), ("*.bin", 1)] {
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let (src_root, dst_root) = (root.join("src"), root.join("dst"));
                std::fs::create_dir_all(&src_root).unwrap();
                std::fs::create_dir_all(&dst_root).unwrap();
                std::fs::write(src_root.join("note.txt"), b"selected").unwrap();
                std::fs::write(src_root.join("blob.bin"), b"left out").unwrap();
                let _gone =
                    crate::remote::transfer::source::gone_at_scan_open(src_root.join("blob.bin"));
                let open = SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    filter: Some(FilterSpec {
                        include: vec![include.to_string()],
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let (source_result, destination_result) = run_in_stream_session(
                    open,
                    Arc::new(FsTransferSource::new(src_root.clone())),
                    &dst_root,
                )
                .await;
                source_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?} {include}: source: {e:#}"));
                let summary = destination_result
                    .unwrap_or_else(|e| panic!("{initiator_role:?} {include}: destination: {e:#}"))
                    .summary;
                assert_eq!(
                    summary.files_failed, failed,
                    "{initiator_role:?} {include}: {summary:?}"
                );
                assert_eq!(
                    summary.files_transferred,
                    1 - failed,
                    "{initiator_role:?} {include}"
                );
            }
        }
    }

    /// otp-11b: plan-only mode (the local carrier's dry-run) counts
    /// the full plan without deleting anything.
    #[test]
    fn mirror_delete_pass_plan_only_counts_without_deleting() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("stale-dir")).expect("mkdir");
        std::fs::write(tmp.path().join("stale-dir/f.txt"), b"x").expect("write");
        std::fs::write(tmp.path().join("stale.txt"), b"x").expect("write");
        let source_files: HashSet<String> = HashSet::new();
        let filter = crate::fs_enum::FileFilter::default();
        let abort = AtomicBool::new(false);
        let counts = mirror_delete_pass(
            tmp.path(),
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            None,
            &abort,
            false,
            &mut |_, _| {},
        )
        .expect("plan-only pass");
        assert_eq!(counts, (2, 1));
        assert!(tmp.path().join("stale.txt").exists());
        assert!(tmp.path().join("stale-dir/f.txt").exists());
    }

    /// otp-11b: the split counters — files and dirs accounted
    /// separately across nesting (the local summary's split).
    #[test]
    fn mirror_delete_pass_splits_file_and_dir_counts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join("d1/d2")).expect("mkdir");
        std::fs::write(tmp.path().join("d1/a.txt"), b"x").expect("write");
        std::fs::write(tmp.path().join("d1/d2/b.txt"), b"x").expect("write");
        let source_files: HashSet<String> = HashSet::new();
        let filter = crate::fs_enum::FileFilter::default();
        let abort = AtomicBool::new(false);
        let counts = mirror_delete_pass(
            tmp.path(),
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            None,
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect("pass");
        assert_eq!(counts, (2, 2));
        assert!(!tmp.path().join("d1").exists());
    }

    /// cr-g3fix4-2: the mirror delete pass — the one place every
    /// destination's deletions are planned, the local carrier's and a
    /// destination daemon's alike — scopes the destination walk with the
    /// destination's own spelling: an excluded `./cache`, `a/b` and `name`
    /// keep `Cache/`, `A/B/` and `x/NAME/` out of the deletion scope where
    /// the destination ignores case, while the extraneous `stale.txt` is
    /// still deleted. Before, the source-spelled patterns named none of
    /// them and all three were deleted. Skipped with a message where the
    /// filesystem is case-sensitive.
    #[test]
    fn mirror_delete_pass_keeps_an_excluded_entry_stored_in_another_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        for rel in [
            "Cache/saved.txt",
            "A/B/saved.txt",
            "x/NAME/saved.txt",
            "stale.txt",
        ] {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        std::fs::write(dst.join("case-probe"), b"").unwrap();
        let insensitive = dst.join("CASE-PROBE").exists();
        std::fs::remove_file(dst.join("case-probe")).unwrap();
        if !insensitive {
            eprintln!("skipping: {} is case-sensitive", dst.display());
            return;
        }
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = ["./cache", "a/b", "name"].map(String::from).to_vec();
        let abort = AtomicBool::new(false);
        mirror_delete_pass(
            &dst,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            true,
            None,
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect("pass");
        for rel in ["Cache/saved.txt", "A/B/saved.txt", "x/NAME/saved.txt"] {
            assert!(dst.join(rel).exists(), "{rel} is excluded and must survive");
        }
        assert!(
            !dst.join("stale.txt").exists(),
            "the extraneous file is deleted"
        );
    }

    /// cr-g3fix5-1: the mirror delete pass keeps an excluded any-depth
    /// name the destination stores in a spelling only its filesystem pairs
    /// with the exclude — final sigma `ς` for `σ`, NFD `café` for an NFC
    /// `café`, `É` for `é` — with the directory holding it, while the
    /// extraneous `stale.txt` is deleted. Before, the source-spelled name
    /// (globset's case-insensitive mode folds ASCII only) named none of
    /// them and each was deleted with `x`. Each pair is skipped with a
    /// message where the filesystem does not pair it.
    #[test]
    fn mirror_delete_pass_keeps_an_excluded_name_stored_in_a_unicode_equivalent_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let mut excludes = Vec::new();
        let mut saved = Vec::new();
        for (typed, stored) in [
            ("σ", "ς"),
            ("caf\u{e9}", "cafe\u{301}"),
            ("\u{e9}", "\u{c9}"),
        ] {
            std::fs::write(dst.join(stored), b"").unwrap();
            let paired = std::fs::symlink_metadata(dst.join(typed)).is_ok();
            std::fs::remove_file(dst.join(stored)).unwrap();
            if !paired {
                eprintln!("skipping {typed:?}: the filesystem does not pair it with {stored:?}");
                continue;
            }
            excludes.push(typed.to_string());
            saved.push(format!("x/{stored}/saved.txt"));
        }
        if saved.is_empty() {
            return;
        }
        for rel in saved.iter().map(String::as_str).chain(["stale.txt"]) {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = excludes;
        let abort = AtomicBool::new(false);
        let counts = mirror_delete_pass(
            &dst,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            true,
            None,
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect("pass");
        for rel in &saved {
            assert!(dst.join(rel).exists(), "{rel} is excluded and must survive");
        }
        assert!(
            !dst.join("stale.txt").exists(),
            "the extraneous file is deleted"
        );
        assert_eq!(counts, (1, 0), "stale.txt alone is deleted");
    }

    /// cr-g3fix5-1: a directory holding an excluded entry is never planned
    /// for deletion, nor is a directory above it, though the source has
    /// neither (the source walk prunes the excluded entry, so its parent
    /// sends no file, and the session manifest lists files only). Before,
    /// `x` and `y/z` were planned and survived only because removing a
    /// directory that is not empty fails (tolerated under a filter), while
    /// a dry run counted them as deleted. An extraneous directory beside
    /// them is still deleted. Exact spellings, so it runs (and can fail) on
    /// every OS.
    #[test]
    fn mirror_delete_pass_keeps_a_directory_holding_an_excluded_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dst");
        for rel in ["x/cache/saved.txt", "y/z/cache/saved.txt", "gone/stale.txt"] {
            let path = dst.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"s").unwrap();
        }
        let mut filter = crate::fs_enum::FileFilter::default();
        filter.exclude_files = vec!["cache".to_string()];
        let abort = AtomicBool::new(false);
        let pass = |execute: bool| {
            mirror_delete_pass(
                &dst,
                &HashSet::new(),
                &[],
                &HashSet::new(),
                &[],
                &filter,
                &[],
                true,
                None,
                &abort,
                execute,
                &mut |_, _| {},
            )
            .expect("pass")
        };
        assert_eq!(
            pass(false),
            (1, 1),
            "the dry run counts gone/stale.txt and gone/ only"
        );
        assert_eq!(pass(true), (1, 1));
        for rel in ["x/cache/saved.txt", "y/z/cache/saved.txt"] {
            assert!(dst.join(rel).exists(), "{rel} is excluded and must survive");
        }
        assert!(
            !dst.join("gone").exists(),
            "the extraneous directory is deleted"
        );
    }

    /// cr-g3fix5-2: the mirror delete pass keeps the destination's own
    /// spelling of a literal component after a glob component — `**/cache`
    /// and `*/cache` keep `x/Cache/saved.txt`, `*/cache` keeps
    /// `a/b/CACHE/saved.txt` (its `*` spans `a/b`) — with the directories
    /// holding it, while the extraneous `stale.txt` is deleted. Before, the
    /// respelling stopped at the first glob component and each was
    /// deleted. Skipped with a message where the filesystem is
    /// case-sensitive.
    #[test]
    fn mirror_delete_pass_keeps_a_destination_spelling_after_a_glob_component() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("case-probe"), b"").unwrap();
        let insensitive = tmp.path().join("CASE-PROBE").exists();
        std::fs::remove_file(tmp.path().join("case-probe")).unwrap();
        if !insensitive {
            eprintln!("skipping: {} is case-sensitive", tmp.path().display());
            return;
        }
        for (case, pattern, saved) in [
            ("double_star", "**/cache", "x/Cache/saved.txt"),
            ("star", "*/cache", "x/Cache/saved.txt"),
            ("star_spanning", "*/cache", "a/b/CACHE/saved.txt"),
        ] {
            let dst = tmp.path().join(case);
            for rel in [saved, "stale.txt"] {
                let path = dst.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"s").unwrap();
            }
            let mut filter = crate::fs_enum::FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            let abort = AtomicBool::new(false);
            let counts = mirror_delete_pass(
                &dst,
                &HashSet::new(),
                &[],
                &HashSet::new(),
                &[],
                &filter,
                &[],
                true,
                None,
                &abort,
                true,
                &mut |_, _| {},
            )
            .expect("pass");
            assert!(
                dst.join(saved).exists(),
                "{pattern}: {saved} is excluded and must survive"
            );
            assert!(
                !dst.join("stale.txt").exists(),
                "{pattern}: the extraneous file is deleted"
            );
            assert_eq!(counts, (1, 0), "{pattern}: stale.txt alone is deleted");
        }
    }

    /// cr-g3fix6-2: the mirror delete pass keeps the destination's entry
    /// for a path the source's walk pruned, in the spelling the
    /// destination's filesystem pairs with the source's — `aCache` for
    /// `acache` on NTFS, `aSS` for `aß`
    /// under `--exclude '*ß'`, `s` for `ſ` under `??`, NFC `É` for NFD `é`
    /// under `???` — with the directory holding it, though the exclude's
    /// text as written names none of them (`?` counts bytes, and `ß` is
    /// two letters in uppercase). The dry run without the pruned path is
    /// the reported deletion: it counts `saved.txt` with its directories.
    /// Each case runs only where the filesystem pairs the spellings (NTFS
    /// pairs the ASCII case; APFS pairs all four; Linux ext4 none).
    #[test]
    fn mirror_delete_pass_keeps_the_destinations_entry_for_a_pruned_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ran = 0;
        for (case, pattern, typed, stored) in [
            ("ascii case", "*cache", "acache", "aCache"),
            ("sharp s", "*\u{df}", "a\u{df}", "aSS"),
            ("long s", "??", "\u{17f}", "s"),
            ("nfd", "???", "e\u{301}", "\u{c9}"),
        ] {
            let dst = tmp.path().join(case.replace(' ', "_"));
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(dst.join(stored), b"").unwrap();
            let paired = std::fs::symlink_metadata(dst.join(typed)).is_ok();
            std::fs::remove_file(dst.join(stored)).unwrap();
            if !paired {
                eprintln!(
                    "skipping {case}: the filesystem does not pair {typed:?} with {stored:?}"
                );
                continue;
            }
            ran += 1;
            let saved = format!("x/{stored}/saved.txt");
            for rel in [saved.as_str(), "stale.txt"] {
                let path = dst.join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"s").unwrap();
            }
            let mut filter = crate::fs_enum::FileFilter::default();
            filter.exclude_files = vec![pattern.to_string()];
            let pruned = [format!("x/{typed}")];
            let abort = AtomicBool::new(false);
            let pass = |pruned: &[String], execute: bool| {
                mirror_delete_pass(
                    &dst,
                    &HashSet::new(),
                    &[],
                    &HashSet::new(),
                    &[],
                    &filter,
                    pruned,
                    true,
                    None,
                    &abort,
                    execute,
                    &mut |_, _| {},
                )
                .expect("pass")
            };
            assert_eq!(
                pass(&[], false),
                (2, 2),
                "{case}: as written, {pattern} names none of {saved}, x/{stored}, x"
            );
            assert_eq!(
                pass(&pruned, true),
                (1, 0),
                "{case}: stale.txt alone is deleted"
            );
            assert!(dst.join(&saved).exists(), "{case}: {saved} must survive");
            assert!(
                !dst.join("stale.txt").exists(),
                "{case}: stale.txt is deleted"
            );
        }
        if cfg!(windows) {
            assert!(ran > 0, "Windows pairing guard skipped every case");
        } else if ran == 0 {
            eprintln!("skipping: no case pairs on this filesystem");
        }
    }

    /// cr-g3fix6-2: what a source's walk pruned rides as many
    /// `ManifestPruned` frames as it needs, each far below tonic's 4 MiB
    /// frame decode limit, in order and whole; a path longer than one
    /// frame's budget rides alone; nothing pruned sends no frame. Pure.
    #[test]
    fn pruned_paths_ride_frames_bounded_far_below_the_frame_limit() {
        use prost::Message;
        let paths: Vec<String> = (0..40_000).map(|i| format!("{i:0>96}")).collect();
        let frames = pruned_frames(paths.clone());
        assert!(
            frames.len() >= 4,
            "{} frames for ~4 MB of paths",
            frames.len()
        );
        for frame in &frames {
            let encoded = TransferFrame {
                frame: Some(Frame::ManifestPruned(ManifestPruned {
                    paths: frame.clone(),
                })),
            }
            .encoded_len();
            assert!(
                encoded <= MAX_PRUNED_FRAME_BYTES + 16,
                "a frame of {encoded} bytes"
            );
        }
        assert_eq!(frames.concat(), paths, "in order and whole");
        let long = "x".repeat(MAX_PRUNED_FRAME_BYTES + 1);
        let frames = pruned_frames(vec!["a".into(), long.clone(), "b".into()]);
        assert_eq!(
            frames,
            vec![vec!["a".to_string()], vec![long], vec!["b".to_string()]]
        );
        assert!(pruned_frames(Vec::new()).is_empty());
    }

    #[test]
    fn build_id_has_version_and_git_components() {
        let id = session_build_id();
        let (version, git) = id.split_once('+').expect("build id must be version+git");
        assert_eq!(version, env!("CARGO_PKG_VERSION"));
        assert!(!git.is_empty(), "git component must be non-empty");
    }

    /// retry-not-on-refused: a peer whose stream ended with no word from
    /// it is retried; a refusal it said is not.
    #[test]
    fn a_peer_gone_without_a_word_is_an_early_end() {
        let gone = eyre::Report::new(SessionFault::closed("peer closed mid-session"));
        assert!(crate::remote::retry::is_retryable(&gone));
        let said = eyre::Report::new(SessionFault::read_only("module is read-only"));
        assert!(!crate::remote::retry::is_retryable(&said));
    }

    /// review otp-10a F5: converting a driver error into a
    /// `SessionFault` stringifies the chain, which would strip the
    /// `io::ErrorKind` the retry classifier keys on — the fault must
    /// carry it. A chain with no I/O source stays kind-less (fatal to
    /// the classifier, as before).
    #[test]
    fn fault_from_report_captures_the_underlying_io_kind() {
        let io_report = eyre::Report::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "peer reset",
        ))
        .wrap_err("sending payload record");
        let fault = fault_from_report(io_report);
        assert_eq!(fault.io_kind, Some(std::io::ErrorKind::ConnectionReset));

        let plain = fault_from_report(eyre::eyre!("path escapes module root"));
        assert_eq!(plain.io_kind, None);

        // An already-typed fault passes through untouched.
        let typed = fault_from_report(eyre::Report::new(SessionFault::internal("x")));
        assert_eq!(typed.io_kind, None);
    }

    /// otp-4b-3: a data-plane break during the drain prefers the peer's
    /// framed reason. When the receive half has forwarded a
    /// `SessionError{CANCELLED}` on the control lane, `prefer_peer_fault`
    /// returns THAT fault, not the raw data-plane transport error — the
    /// non-timeout half of the mid-transfer-cancel guard (the e2e in
    /// `blit-daemon` guards the still-pending-drain half).
    #[tokio::test]
    async fn prefer_peer_fault_prefers_a_framed_fault() {
        let (tx, mut rx) = mpsc::unbounded_channel::<SourceEvent>();
        // The peer framed CANCELLED on the control lane before we ask.
        tx.send(SourceEvent::Fault(SessionFault {
            code: session_error::Code::Cancelled,
            message: "transfer cancelled via CancelJob".into(),
            local_build_id: String::new(),
            peer_build_id: String::new(),
            peer_notified: true,
            relative_path: None,
            io_kind: None,
            so_far: None,
        }))
        .expect("send fault");

        let dp_err = eyre::Report::new(SessionFault::refusal(
            session_error::Code::DataPlaneFailed,
            "Broken pipe (os error 32)",
        ));
        let chosen = prefer_peer_fault(&mut rx, dp_err).await;
        let fault = chosen
            .downcast_ref::<SessionFault>()
            .expect("a SessionFault");
        assert_eq!(
            fault.code,
            session_error::Code::Cancelled,
            "the framed CANCELLED must win over the data-plane break"
        );
    }

    /// otp-4b-3 pass-2 F1: on the `queue()` error path (payload phase) a
    /// legitimate `Need` may be queued ahead of the peer's `CANCELLED`.
    /// `prefer_peer_fault` must SKIP it and still surface CANCELLED — not
    /// mistake the in-flight need for a protocol violation (the strict
    /// finish()-drain `recv_peer_fault` would).
    #[tokio::test]
    async fn prefer_peer_fault_skips_inflight_needs_to_reach_the_fault() {
        let (tx, mut rx) = mpsc::unbounded_channel::<SourceEvent>();
        // A still-in-flight need queued before the abort frame.
        tx.send(SourceEvent::Need(FileHeader {
            relative_path: "still-needed.bin".into(),
            ..Default::default()
        }))
        .expect("send need");
        tx.send(SourceEvent::Fault(SessionFault {
            code: session_error::Code::Cancelled,
            message: "transfer cancelled via CancelJob".into(),
            local_build_id: String::new(),
            peer_build_id: String::new(),
            peer_notified: true,
            relative_path: None,
            io_kind: None,
            so_far: None,
        }))
        .expect("send fault");

        let dp_err = eyre::Report::new(SessionFault::refusal(
            session_error::Code::DataPlaneFailed,
            "pipeline closed",
        ));
        let chosen = prefer_peer_fault(&mut rx, dp_err).await;
        let fault = chosen
            .downcast_ref::<SessionFault>()
            .expect("a SessionFault");
        assert_eq!(
            fault.code,
            session_error::Code::Cancelled,
            "an in-flight need must be skipped, not surfaced as a violation"
        );
    }

    /// cr-r46-3: a data-plane break as each end sees it — the peer closed
    /// the connection (the symptom of its own abort), or this end gave the
    /// connection up itself (its stall limit) — as an io error, the
    /// structured evidence the preference reads.
    fn io_break(kind: std::io::ErrorKind) -> eyre::Report {
        eyre::Report::new(std::io::Error::new(kind, "data-plane break")).wrap_err("receiving")
    }

    fn is_io_break(report: &eyre::Report, kind: std::io::ErrorKind) -> bool {
        report
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
            .is_some_and(|io| io.kind() == kind)
    }

    /// cr-r46-3: a receive worker that found the source's connection closed
    /// is seeing the symptom of the source's own abort, which frames its
    /// reason right after closing its sockets. The destination waits for
    /// it, passing over the frames still in flight ahead of it, and ends
    /// with the source's fault.
    #[tokio::test(start_paused = true)]
    async fn prefer_peer_error_waits_for_the_sources_reason_when_it_closed_the_connection() {
        let (mut source, mut destination) = loopback_pair();
        let aborting = tokio::spawn(async move {
            source
                .send(frame(Frame::ManifestEntry(FileHeader {
                    relative_path: "still-in-flight.bin".into(),
                    ..Default::default()
                })))
                .await
                .unwrap();
            tokio::time::sleep(TRANSFER_STALL_TIMEOUT / 2).await;
            source
                .send(error_frame(&SessionFault::refusal(
                    session_error::Code::Cancelled,
                    "transfer cancelled via CancelJob",
                )))
                .await
                .unwrap();
            source
        });
        let chosen = prefer_peer_error(
            &mut destination,
            io_break(std::io::ErrorKind::UnexpectedEof),
            TRANSFER_STALL_TIMEOUT,
        )
        .await;
        let fault = chosen
            .downcast_ref::<SessionFault>()
            .expect("the source's fault");
        assert_eq!(fault.code, session_error::Code::Cancelled);
        assert!(fault.peer_notified, "the source framed it itself");
        drop(aborting.await.unwrap());
    }

    /// cr-r46-3: the worker's own error is the outcome when the source
    /// frames nothing — it said `SourceDone` (it did not abort), closed
    /// the stream, or stayed silent for the whole window (the window bounds
    /// the wait, so the session still ends).
    #[tokio::test(start_paused = true)]
    async fn prefer_peer_error_keeps_the_workers_error_when_the_source_frames_none() {
        use std::io::ErrorKind::UnexpectedEof;

        let (mut source, mut destination) = loopback_pair();
        source
            .send(frame(Frame::SourceDone(SourceDone {})))
            .await
            .unwrap();
        let chosen = prefer_peer_error(
            &mut destination,
            io_break(UnexpectedEof),
            TRANSFER_STALL_TIMEOUT,
        )
        .await;
        assert!(
            is_io_break(&chosen, UnexpectedEof),
            "after SourceDone: {chosen:#}"
        );

        let (source, mut destination) = loopback_pair();
        drop(source);
        let chosen = prefer_peer_error(
            &mut destination,
            io_break(UnexpectedEof),
            TRANSFER_STALL_TIMEOUT,
        )
        .await;
        assert!(
            is_io_break(&chosen, UnexpectedEof),
            "after the close: {chosen:#}"
        );

        let (_silent, mut destination) = loopback_pair();
        let started = tokio::time::Instant::now();
        let chosen = tokio::time::timeout(
            TRANSFER_STALL_TIMEOUT * 4,
            prefer_peer_error(
                &mut destination,
                io_break(UnexpectedEof),
                TRANSFER_STALL_TIMEOUT,
            ),
        )
        .await
        .expect("the window bounds the wait for a silent source");
        assert!(
            is_io_break(&chosen, UnexpectedEof),
            "after the window: {chosen:#}"
        );
        assert_eq!(started.elapsed(), TRANSFER_STALL_TIMEOUT);
    }

    /// cr-r46-3: a break of the destination's own — its stall limit, given
    /// a wedged source — waits for nothing: the session ends at the limit,
    /// not a window later. A reason the source has already framed is still
    /// preferred.
    #[tokio::test(start_paused = true)]
    async fn prefer_peer_error_reports_its_own_break_at_once() {
        use std::io::ErrorKind::TimedOut;

        let (_silent, mut destination) = loopback_pair();
        let started = tokio::time::Instant::now();
        let chosen =
            prefer_peer_error(&mut destination, io_break(TimedOut), TRANSFER_STALL_TIMEOUT).await;
        assert!(is_io_break(&chosen, TimedOut), "{chosen:#}");
        assert_eq!(started.elapsed(), std::time::Duration::ZERO, "no window");

        let (mut source, mut destination) = loopback_pair();
        source
            .send(error_frame(&SessionFault::refusal(
                session_error::Code::Cancelled,
                "transfer cancelled via CancelJob",
            )))
            .await
            .unwrap();
        let chosen =
            prefer_peer_error(&mut destination, io_break(TimedOut), TRANSFER_STALL_TIMEOUT).await;
        let fault = chosen
            .downcast_ref::<SessionFault>()
            .expect("the reason already framed");
        assert_eq!(fault.code, session_error::Code::Cancelled);
    }

    /// cr-r46-3: the source's side of the same rule. A break that says the
    /// destination closed the connection still waits for its reason; a
    /// break of the source's own (a payload it could not prepare, a write
    /// that stalled) is reported at once — the destination, which now
    /// notices the socket the source gave up, is waiting for THAT reason.
    #[tokio::test(start_paused = true)]
    async fn prefer_peer_fault_waits_only_when_the_destination_closed_the_connection() {
        use std::io::ErrorKind::{BrokenPipe, TimedOut};

        let (_events_tx, mut events) = mpsc::unbounded_channel::<SourceEvent>();
        let started = tokio::time::Instant::now();
        let chosen = prefer_peer_fault(&mut events, io_break(TimedOut)).await;
        assert!(is_io_break(&chosen, TimedOut), "{chosen:#}");
        assert_eq!(started.elapsed(), std::time::Duration::ZERO, "no window");

        let own = eyre::Report::new(SessionFault::refusal(
            session_error::Code::DataPlaneFailed,
            "data-plane send pipeline failed: preparing payload: unreadable",
        ));
        let chosen = prefer_peer_fault(&mut events, own).await;
        assert_eq!(started.elapsed(), std::time::Duration::ZERO, "no window");
        assert!(
            chosen.downcast_ref::<SessionFault>().is_some(),
            "{chosen:#}"
        );

        let started = tokio::time::Instant::now();
        let chosen = prefer_peer_fault(&mut events, io_break(BrokenPipe)).await;
        assert!(is_io_break(&chosen, BrokenPipe), "{chosen:#}");
        assert_eq!(started.elapsed(), TRANSFER_STALL_TIMEOUT, "the window");
    }

    /// otp-7b-2 (D-2026-07-09-1 Q2 rider): the end-of-operation summary
    /// names the affected file and suggests a re-run; a fault with no
    /// file identity yields no summary block (nothing to converge on).
    /// The path survives the wire round trip (`SessionError.relative_path`)
    /// so BOTH ends can report it, and a `FaultedPath` marker in an eyre
    /// chain is lifted into the fault by `fault_from_report`.
    #[test]
    fn fault_summary_names_the_file_and_survives_the_wire() {
        let fault = SessionFault::internal("'big.bin' hit EOF with 42 bytes still promised")
            .with_path("big.bin");
        let summary = fault
            .end_of_operation_summary()
            .expect("a fault naming a file yields a summary");
        assert!(summary.contains("big.bin"), "summary names the file");
        assert!(
            summary.contains("re-run"),
            "summary suggests a re-run to converge"
        );
        assert_eq!(
            SessionFault::internal("no file involved").end_of_operation_summary(),
            None,
            "no file identity, no summary block"
        );
        // resume-push-cut-leaves-no-partial (a pull): what it says of the
        // file holds whatever became of its incomplete copy — it claims
        // none was kept, or not.
        for resume in [true, false] {
            let said = fault
                .end_of_operation_summary_for(resume)
                .expect("a summary");
            assert!(!said.contains("preserved"), "{said}");
            assert_eq!(
                said.contains("--resume sends only what is still missing"),
                resume,
                "{said}"
            );
            assert_eq!(said.contains("copy it again"), !resume, "{said}");
        }
        assert!(!summary.contains("preserved"), "{summary}");

        // Wire round trip: the path rides SessionError.relative_path.
        let restored = SessionFault::from_wire(fault.to_wire());
        assert_eq!(restored.relative_path.as_deref(), Some("big.bin"));
        let no_path = SessionFault::from_wire(SessionFault::internal("x").to_wire());
        assert_eq!(no_path.relative_path, None, "absent wire path is None");
        // review 7b-2 G1: "" is the single-file-root identity — it must
        // survive the wire (explicit presence) and render non-blank.
        let root_file = SessionFault::from_wire(
            SessionFault::internal("root file fault")
                .with_path("")
                .to_wire(),
        );
        assert_eq!(
            root_file.relative_path.as_deref(),
            Some(""),
            "the empty single-file-root identity survives the wire"
        );
        assert!(
            root_file
                .end_of_operation_summary()
                .expect("a summary exists for the root-file identity")
                .contains("<the transfer root file>"),
            "the root-file identity renders non-blank"
        );

        // eyre-chain lift: a FaultedPath marker anywhere in a non-fault
        // report becomes the fault's structured identity.
        let report =
            eyre::eyre!("underlying io error").wrap_err(FaultedPath("dir/partial.bin".to_string()));
        let lifted = fault_from_report(report);
        assert_eq!(lifted.relative_path.as_deref(), Some("dir/partial.bin"));
        // ...and a report already carrying a SessionFault keeps that
        // fault verbatim (tag_path never wraps one).
        let fault_report = tag_path(
            eyre::Report::new(SessionFault::protocol_violation("v").with_path("kept.bin")),
            "other.bin",
        );
        let kept = fault_from_report(fault_report);
        assert_eq!(kept.relative_path.as_deref(), Some("kept.bin"));
    }

    /// otp-7a review F1: the hash-count cap decision — a partial at
    /// exactly the cap hashes; one block past it degrades to the empty
    /// full-transfer fallback. Pure-function test because the boundary
    /// fixture would otherwise be MAX_RESUME_BLOCK_HASHES × 64 KiB = 4 GiB.
    #[test]
    fn resume_hash_list_cap_boundary() {
        let bs = MIN_RESUME_BLOCK_SIZE;
        let at_cap = MAX_RESUME_BLOCK_HASHES * bs as u64;
        assert!(resume_hash_list_fits(0, bs), "empty partial fits");
        assert!(resume_hash_list_fits(at_cap, bs), "exactly the cap fits");
        assert!(
            !resume_hash_list_fits(at_cap + 1, bs),
            "one byte past the cap degrades to the full-transfer fallback"
        );
    }

    #[test]
    fn fault_round_trips_the_wire_shape() {
        let fault = SessionFault {
            code: session_error::Code::BuildMismatch,
            message: "boom".into(),
            local_build_id: "1.0+aaa".into(),
            peer_build_id: "1.0+bbb".into(),
            peer_notified: false,
            relative_path: None,
            io_kind: None,
            so_far: None,
        };
        let wire = fault.to_wire();
        let back = SessionFault::from_wire(wire);
        assert_eq!(back.code, session_error::Code::BuildMismatch);
        assert_eq!(back.message, "boom");
        // from_wire swaps perspective: the sender's local is our peer.
        assert_eq!(back.peer_build_id, "1.0+aaa");
        assert_eq!(back.local_build_id, "1.0+bbb");
        assert!(back.peer_notified);
    }

    /// review otp-9b F2: the mirror pass runs on the blocking pool, where
    /// a dropped session future cannot reach it — the drop-guard's abort
    /// flag must stop it before the next filesystem op. With the flag
    /// pre-set the pass deletes NOTHING, even with a genuinely
    /// extraneous entry present.
    #[test]
    fn mirror_delete_pass_aborts_on_the_cancellation_flag() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("extraneous.bin"), b"x").expect("write");
        let source_files: HashSet<String> = HashSet::new(); // everything extraneous
        let filter = crate::fs_enum::FileFilter::default();

        let abort = AtomicBool::new(true);
        let result = mirror_delete_pass(
            tmp.path(),
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            None,
            &abort,
            true,
            &mut |_, _| {},
        );
        assert!(result.is_err(), "an aborted pass reports the abort");
        assert!(
            tmp.path().join("extraneous.bin").exists(),
            "an aborted pass must not delete"
        );

        // Un-aborted control: the same fixture deletes the entry.
        let abort = AtomicBool::new(false);
        let deleted = mirror_delete_pass(
            tmp.path(),
            &source_files,
            &[],
            &HashSet::new(),
            &[],
            &filter,
            &[],
            false,
            None,
            &abort,
            true,
            &mut |_, _| {},
        )
        .expect("pass succeeds");
        assert_eq!(deleted, (1, 0));
        assert!(!tmp.path().join("extraneous.bin").exists());
    }

    fn tar_test_header(path: String) -> FileHeader {
        FileHeader {
            relative_path: path,
            size: 1,
            mtime_seconds: 1_600_000_000,
            permissions: 0o644,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    /// review otp-8 F2: an oversized shard splits into consecutive
    /// shards, each with its encoded member list under the bound; order
    /// and file set are preserved and non-shard payloads pass through.
    #[test]
    fn tar_shard_headers_split_under_the_in_stream_bound() {
        let headers: Vec<FileHeader> = (0..40)
            .map(|i| tar_test_header(format!("{i:0>100}")))
            .collect();
        let expected: Vec<String> = headers.iter().map(|h| h.relative_path.clone()).collect();

        let out = bound_in_stream_tar_headers(
            vec![
                TransferPayload::TarShard {
                    headers: headers.clone(),
                },
                TransferPayload::File(tar_test_header("plain.bin".into())),
            ],
            512,
        );
        let shards: Vec<&Vec<FileHeader>> = out
            .iter()
            .filter_map(|p| match p {
                TransferPayload::TarShard { headers } => Some(headers),
                _ => None,
            })
            .collect();
        assert!(shards.len() > 1, "an oversized shard must split");
        let mut flat: Vec<String> = Vec::new();
        for shard in &shards {
            let encoded: usize = shard.iter().map(in_stream_tar_header_cost).sum();
            assert!(
                encoded <= 512,
                "each split shard's encoded members fit the bound (got {encoded})"
            );
            flat.extend(shard.iter().map(|h| h.relative_path.clone()));
        }
        assert_eq!(flat, expected, "order and file set preserved");
        assert!(
            matches!(out.last(), Some(TransferPayload::File(h)) if h.relative_path == "plain.bin"),
            "non-shard payloads pass through in order"
        );

        // Under the real bound the same shard stays whole.
        let out = bound_in_stream_tar_headers(
            vec![TransferPayload::TarShard { headers }],
            MAX_IN_STREAM_TAR_HEADER_BYTES,
        );
        assert_eq!(out.len(), 1, "a small shard passes through whole");

        // A single header over the tar bound falls back to the individual
        // file carrier instead of emitting an oversized one-member shard.
        let out = bound_in_stream_tar_headers(
            vec![TransferPayload::TarShard {
                headers: vec![tar_test_header("x".repeat(600))],
            }],
            512,
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], TransferPayload::File(_)));
    }

    #[test]
    fn tar_shard_bound_includes_declared_windows_stream_content() {
        use prost::Message;

        let mut header = tar_test_header("metadata.bin".into());
        header.windows_metadata = Some(crate::generated::WindowsFileMetadata {
            file_attributes: 0x20,
            named_streams: vec![crate::generated::WindowsNamedStream {
                name: "meta".into(),
                size: 300,
                checksum: vec![0; blake3::OUT_LEN],
                content: Vec::new(),
            }],
        });
        assert!(
            header.encoded_len() + 5 < 256,
            "manifest-only encoding must fit the synthetic bound"
        );

        let out = bound_in_stream_tar_headers(
            vec![TransferPayload::TarShard {
                headers: vec![header],
            }],
            256,
        );
        assert!(
            matches!(out.as_slice(), [TransferPayload::File(_)]),
            "declared stream content must prevent an oversized tar header"
        );
    }

    /// review otp-8 F2, the wiring guard: `send_payload_records` itself
    /// must emit multiple `TarShardHeader` frames — each under the
    /// in-stream bound — when the planner hands it ONE shard whose
    /// header list would exceed it. 4096 one-byte files (the planner's
    /// per-shard count ceiling, forced into a single shard) with
    /// ~600-byte relative paths encode past the 2 MiB bound. Reverting
    /// the `bound_in_stream_tar_headers` call makes this fail on a
    /// single oversized frame.
    #[tokio::test]
    async fn in_stream_send_splits_oversized_tar_header_frames() {
        use prost::Message;
        use std::sync::Mutex as StdMutex2;

        struct CaptureTx(Arc<StdMutex2<Vec<TransferFrame>>>);
        #[async_trait::async_trait]
        impl FrameTx for CaptureTx {
            async fn send(&mut self, frame: TransferFrame) -> Result<()> {
                self.0.lock().expect("capture lock").push(frame);
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let deep = format!("{}/{}", "a".repeat(200), "b".repeat(200));
        std::fs::create_dir_all(tmp.path().join(&deep)).expect("deep dir");
        let mut batch: Vec<FileHeader> = Vec::with_capacity(4096);
        for i in 0..4096 {
            let rel = format!("{deep}/{:0>190}", i);
            std::fs::write(tmp.path().join(&rel), b"x").expect("write file");
            batch.push(tar_test_header(rel));
        }
        let encoded_total: usize = batch.iter().map(|h| h.encoded_len() + 5).sum();
        assert!(
            encoded_total > MAX_IN_STREAM_TAR_HEADER_BYTES,
            "fixture must exceed the bound to exercise the split (got {encoded_total})"
        );

        let frames: Arc<StdMutex2<Vec<TransferFrame>>> = Arc::default();
        let mut tx: Box<dyn FrameTx> = Box::new(CaptureTx(Arc::clone(&frames)));
        let source: Arc<dyn TransferSource> = Arc::new(
            crate::remote::transfer::source::FsTransferSource::new(tmp.path().to_path_buf()),
        );
        let plan_options = PlanOptions {
            force_tar: true,
            small_count_target: Some(4096),
            ..PlanOptions::default()
        };
        let mut read_buf = vec![0u8; IN_STREAM_CHUNK];
        send_payload_records(
            &mut tx,
            &source,
            plan_options,
            batch,
            &mut read_buf,
            None,
            None,
        )
        .await
        .expect("in-stream send succeeds");

        let frames = frames.lock().expect("capture lock");
        let shard_headers: Vec<&TarShardHeader> = frames
            .iter()
            .filter_map(|f| match &f.frame {
                Some(Frame::TarShardHeader(h)) => Some(h),
                _ => None,
            })
            .collect();
        assert!(
            shard_headers.len() > 1,
            "the oversized planner shard must split into multiple header frames"
        );
        let mut total_files = 0usize;
        for header in &shard_headers {
            assert!(
                header.encoded_len() <= MAX_IN_STREAM_TAR_HEADER_BYTES + 16,
                "every TarShardHeader frame stays under the in-stream bound (got {})",
                header.encoded_len()
            );
            total_files += header.files.len();
        }
        assert_eq!(total_files, 4096, "no file lost or duplicated by the split");
    }

    // ----- D-2026-11-27-1 (`checksum-idle-stall`): the data-plane stall
    // limit counts only while bytes are owed. Real sockets in both
    // connection layouts; the limit is shortened (the rule is the
    // production one) so the guards cross it in a few seconds. -----

    const SHORT_STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// A source whose walk pauses after `after` entries — as a long hash
    /// of the next file would — and then finishes.
    struct PausingScanSource {
        inner: FsTransferSource,
        after: u64,
        pause: std::time::Duration,
    }

    #[async_trait::async_trait]
    impl TransferSource for PausingScanSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut walked, mut walk) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(16);
            let (after, pause) = (self.after, self.pause);
            let task = tokio::spawn(async move {
                let mut sent = 0u64;
                while let Some(header) = walked.recv().await {
                    if tx.send(header).await.is_err() {
                        break;
                    }
                    sent += 1;
                    if sent == after {
                        tokio::time::sleep(pause).await;
                    }
                }
                drop(walked);
                walk.finish().await?;
                Ok(sent)
            });
            (rx, SourceScan::new(task))
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// The destination's control sends, with its first `NeedBatch` held
    /// back for `hold` — a destination slow to send its requests.
    struct HoldFirstNeedBatch {
        inner: Box<dyn transport::FrameTx>,
        hold: Option<std::time::Duration>,
    }

    #[async_trait::async_trait]
    impl transport::FrameTx for HoldFirstNeedBatch {
        async fn send(&mut self, frame: TransferFrame) -> Result<()> {
            if matches!(frame.frame, Some(Frame::NeedBatch(_))) {
                if let Some(hold) = self.hold.take() {
                    tokio::time::sleep(hold).await;
                }
            }
            self.inner.send(frame).await
        }
    }

    /// Run one TCP session in `open`'s layout with the destination's
    /// receive stall limit at [`SHORT_STALL_LIMIT`]. `hold_after_manifest`
    /// keeps the source at work after its ManifestComplete for that long
    /// once the destination's receive workers are up. The live dial is
    /// kept quiet (a sample source that never yields) so no resize races
    /// the hold. `hold_first_need_batch` keeps the destination's first
    /// `NeedBatch` from leaving for that long.
    async fn run_short_stall_session(
        open: SessionOpen,
        source: Arc<dyn TransferSource>,
        dst_root: PathBuf,
        hold_after_manifest: Option<std::time::Duration>,
        hold_first_need_batch: Option<std::time::Duration>,
    ) -> (
        Result<TransferSummary>,
        Result<DestinationOutcome>,
        Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>,
    ) {
        run_stall_session(
            open,
            source,
            dst_root,
            StallSessionHooks {
                hold_after_manifest,
                destination_tx: hold_first_need_batch.map(|hold| -> WrapTx {
                    Box::new(move |inner| {
                        Box::new(HoldFirstNeedBatch {
                            inner,
                            hold: Some(hold),
                        })
                    })
                }),
                ..Default::default()
            },
        )
        .await
    }

    /// Wraps one end's control sends.
    type WrapTx =
        Box<dyn FnOnce(Box<dyn transport::FrameTx>) -> Box<dyn transport::FrameTx> + Send>;

    /// What a guard does to a session [`run_stall_session`] runs.
    #[derive(Default)]
    struct StallSessionHooks {
        /// As [`run_short_stall_session`]'s.
        hold_after_manifest: Option<std::time::Duration>,
        /// Wraps the destination's control sends.
        destination_tx: Option<WrapTx>,
        /// Wraps the source's control sends.
        source_tx: Option<WrapTx>,
        /// How long the whole session may take; a minute when unset. A
        /// guard for a wait that hangs fails here, by this bound.
        within: Option<std::time::Duration>,
    }

    /// [`run_short_stall_session`], with the hooks a guard needs.
    async fn run_stall_session(
        open: SessionOpen,
        source: Arc<dyn TransferSource>,
        dst_root: PathBuf,
        hooks: StallSessionHooks,
    ) -> (
        Result<TransferSummary>,
        Result<DestinationOutcome>,
        Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>,
    ) {
        let StallSessionHooks {
            hold_after_manifest,
            destination_tx,
            source_tx,
            within,
        } = hooks;
        let initiator_role = open.initiator_role();
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };
        let events: Arc<StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>> =
            Arc::default();
        let captured = Arc::clone(&events);
        let phase_trace = SessionPhaseTrace::capture("owed-bytes", move |event| {
            captured.lock().unwrap().push(event);
        });
        let gate = hold_after_manifest.map(|_| DialTerminalTestGate::new());
        let (quiet_samples, sample_rx) = mpsc::unbounded_channel();
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
            instruments: SourceInstruments {
                session_phase_trace: phase_trace.clone(),
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                dial_terminal_test_gate: gate.clone(),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: Some(constrained_profile(17)),
            instruments: DestinationInstruments {
                session_phase_trace: phase_trace,
                stall_limit: Some(SHORT_STALL_LIMIT),
                ..Default::default()
            },
            local_apply: None,
        };
        let wrap = |transport: transport::FrameTransport, wrap: Option<WrapTx>| match wrap {
            Some(wrap) => {
                let (tx, rx) = transport.split();
                transport::FrameTransport::new(wrap(tx), rx).with_local_addr(loopback())
            }
            None => transport,
        };
        let (source_transport, dest_transport) = loopback_pair();
        let source_transport = wrap(source_transport, source_tx);
        let dest_transport = wrap(dest_transport, destination_tx);
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(dest_cfg, dest_transport, DestinationTarget::Fixed(dst_root)),
            )
        });
        if let (Some(gate), Some(hold)) = (&gate, hold_after_manifest) {
            gate.wait_until_entered().await;
            wait_for_captured_phase(
                &events,
                SessionPhaseRole::Destination,
                "socket_trace_attached",
            )
            .await;
            tokio::time::sleep(hold).await;
            gate.release();
        }
        let within = within.unwrap_or(std::time::Duration::from_secs(60));
        let (source_result, destination_result) = tokio::time::timeout(within, session)
            .await
            .unwrap_or_else(|_| panic!("session timed out: it did not end within {within:?}"))
            .expect("session task panicked");
        drop(quiet_samples);
        let events = events.lock().unwrap().clone();
        (source_result, destination_result, events)
    }

    /// A control send held for ever: the `skip + 1`-th frame `holds` picks
    /// never leaves — as a send to a peer that has stopped reading — while
    /// every other frame, before and after, does. `held` is told when the
    /// hold begins.
    struct HoldFrameTx {
        inner: Box<dyn transport::FrameTx>,
        holds: fn(&Option<Frame>) -> bool,
        skip: usize,
        done: bool,
        held: Arc<tokio::sync::Notify>,
    }

    impl HoldFrameTx {
        fn wrap(
            holds: fn(&Option<Frame>) -> bool,
            skip: usize,
            held: &Arc<tokio::sync::Notify>,
        ) -> WrapTx {
            let held = Arc::clone(held);
            Box::new(move |inner| {
                Box::new(HoldFrameTx {
                    inner,
                    holds,
                    skip,
                    done: false,
                    held,
                })
            })
        }
    }

    #[async_trait::async_trait]
    impl transport::FrameTx for HoldFrameTx {
        async fn send(&mut self, frame: TransferFrame) -> Result<()> {
            if !self.done && (self.holds)(&frame.frame) {
                if self.skip == 0 {
                    self.done = true;
                    self.held.notify_one();
                    std::future::pending::<()>().await;
                }
                self.skip -= 1;
            }
            self.inner.send(frame).await
        }
    }

    /// `checksum-idle-stall`, end to end: a `--checksum` copy of a tree
    /// that is already in step, whose source is still at work after its
    /// manifest (held after ManifestComplete) for three stall limits.
    /// Nothing is owed on the data plane, so no receive worker gives its
    /// socket up, and the session ends well when the source closes the
    /// data plane — under either initiator.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_session_owing_nothing_outlasts_the_stall_limit_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            for root in [&src_root, &dst_root] {
                std::fs::create_dir_all(root).unwrap();
                for index in 0..3 {
                    let path = root.join(format!("same-{index}.bin"));
                    std::fs::write(&path, vec![index as u8; 64 * 1024]).unwrap();
                    std::fs::set_times(
                        &path,
                        std::fs::FileTimes::new()
                            .set_modified(crate::wire_metadata::system_time_of(1_000)),
                    )
                    .unwrap();
                }
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::Checksum as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let (source_result, destination_result, events) = run_short_stall_session(
                open,
                Arc::new(FsTransferSource::new(src_root)),
                dst_root,
                Some(SHORT_STALL_LIMIT * 3),
                None,
            )
            .await;
            let source_summary = source_result
                .unwrap_or_else(|e| panic!("source failed under {initiator_role:?}: {e:#}"));
            let destination = destination_result
                .unwrap_or_else(|e| panic!("destination failed under {initiator_role:?}: {e:#}"));
            assert_eq!(source_summary, destination.summary);
            assert_eq!(source_summary.files_transferred, 0, "nothing was needed");
            assert_eq!(source_summary.files_failed, 0);
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    /// A mirror holds every payload until its ManifestComplete (contract
    /// §TCP scan/transfer overlap). A first chunk of needs granted while
    /// the source is still walking — paused for three stall limits — is
    /// therefore not yet owed: no receive worker gives its socket up, and
    /// every file lands once the manifest completes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn needs_held_until_manifest_complete_are_not_owed_in_both_layouts() {
        const FILES: u64 = DEST_DIFF_CHUNK as u64 + 2;
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            for index in 0..FILES {
                std::fs::write(
                    src_root.join(format!("f{index:03}.txt")),
                    format!("{index}"),
                )
                .unwrap();
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                mirror_enabled: true,
                mirror_kind: MirrorMode::All as i32,
                ..Default::default()
            };
            let source = Arc::new(PausingScanSource {
                inner: FsTransferSource::new(src_root.clone()),
                // The destination diffs (and grants) in chunks of this
                // many entries, so the first chunk is granted mid-walk.
                after: DEST_DIFF_CHUNK as u64,
                pause: SHORT_STALL_LIMIT * 3,
            });
            let (source_result, destination_result, events) =
                run_short_stall_session(open, source, dst_root.clone(), None, None).await;
            let source_summary = source_result
                .unwrap_or_else(|e| panic!("source failed under {initiator_role:?}: {e:#}"));
            let destination = destination_result
                .unwrap_or_else(|e| panic!("destination failed under {initiator_role:?}: {e:#}"));
            assert_eq!(source_summary, destination.summary);
            assert_eq!(source_summary.files_transferred, FILES);
            assert_eq!(source_summary.files_failed, 0);
            for index in 0..FILES {
                assert_eq!(
                    std::fs::read_to_string(dst_root.join(format!("f{index:03}.txt"))).unwrap(),
                    format!("{index}")
                );
            }
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    /// TREE_FIDELITY D12 (slice 2): a served SOURCE reads beneath the root its
    /// resolver reached and held ([`ResolvedEndpoint::source_root`]), never
    /// beneath what the resolved path names later. The resolver holds the
    /// root, and before the session reads, another directory — the same
    /// names, the same sizes, other bytes — is put at its path. What arrives
    /// is what the held root holds. Made again from the path, the other
    /// directory's bytes arrived.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_source_reads_beneath_the_root_its_resolver_held() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (src_root, dst_root) = (root.join("src"), root.join("dst"));
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
        let resolver: Box<OpenResolver> = {
            let (src_root, root) = (src_root.clone(), root.clone());
            Box::new(move |_open: &SessionOpen| {
                let (src_root, root) = (src_root.clone(), root.clone());
                Box::pin(async move {
                    let held = crate::rooted::SourceRoot::reach_within(&src_root, &root)
                        .expect("held")
                        .expect("there");
                    std::fs::rename(&src_root, root.join("src.held")).unwrap();
                    std::fs::create_dir_all(&src_root).unwrap();
                    std::fs::write(src_root.join("f.txt"), b"SECRET").unwrap();
                    Ok(ResolvedEndpoint {
                        root: src_root,
                        read_only: false,
                        source_root: Some(Arc::new(held)),
                        destination_root: None,
                    })
                })
            })
        };
        let open = SessionOpen {
            initiator_role: TransferRole::Destination as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            in_stream_bytes: true,
            ..Default::default()
        };
        let (initiator_transport, responder_transport) = transport::in_process_pair();
        let responder = run_responder(
            HelloConfig::default(),
            responder_transport,
            SourceResponderTarget::Resolve(resolver),
            DestinationTarget::Fixed(dst_root.clone()),
            ResponderInstruments::default(),
            ResponderPolicy::default(),
        );
        let cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: SessionEndpoint::initiator(open),
            data_plane_host: None,
            receiver_capacity: None,
            instruments: Default::default(),
            local_apply: None,
        };
        let (initiator, responder) = tokio::join!(
            run_destination(
                cfg,
                initiator_transport,
                DestinationTarget::Fixed(dst_root.clone())
            ),
            responder
        );
        let outcome = initiator.expect("destination initiator succeeds");
        responder.expect("source responder succeeds");
        assert_eq!(
            outcome.summary.files_transferred, 1,
            "{:?}",
            outcome.summary
        );
        assert_eq!(std::fs::read(dst_root.join("f.txt")).unwrap(), b"inside");
    }

    /// TREE_FIDELITY D12 (slice 2): a served DESTINATION writes beneath the
    /// root its resolver reached and held
    /// ([`ResolvedEndpoint::destination_root`]), never beneath what the
    /// resolved path names later — each way a destination reaches a place,
    /// for a root that is there and for one two names of which are not there
    /// yet. After the resolver holds it, that part is moved aside and its
    /// path given either a link out of the module — nothing is written
    /// outside, and each entry fails alone — or another directory, into
    /// which nothing is written. (The writers' checks, which judge by the
    /// path, then refuse what the held place received: entries fail, or the
    /// session ends as for a root gone.) Held from the path again when the
    /// destination was made, the files went through the link out of the
    /// module, and into the other directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_destination_writes_beneath_the_root_its_resolver_held() {
        for &(way, off) in crate::copy::EACH_WAY {
            for (missing, a_link) in [(false, false), (true, false), (false, true), (true, true)] {
                let case = format!("{way}, missing {missing}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (src_root, module, outside) =
                    (root.join("src"), root.join("module"), root.join("outside"));
                std::fs::create_dir_all(src_root.join("sub")).unwrap();
                std::fs::create_dir_all(module.join("dst")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                std::fs::write(src_root.join("sub/g.txt"), b"below").unwrap();
                let dst_root = if missing {
                    module.join("dst/new/deeper")
                } else {
                    module.join("dst")
                };
                let resolver: Box<OpenResolver> = {
                    let (dst_root, module, outside) =
                        (dst_root.clone(), module.clone(), outside.clone());
                    Box::new(move |_open: &SessionOpen| {
                        let (dst_root, module, outside) =
                            (dst_root.clone(), module.clone(), outside.clone());
                        Box::pin(async move {
                            let held = crate::copy::Within::reach_within(&dst_root, &module)
                                .expect("held");
                            std::fs::rename(module.join("dst"), module.join("dst.held")).unwrap();
                            if a_link {
                                std::os::unix::fs::symlink(&outside, module.join("dst")).unwrap();
                            } else {
                                std::fs::create_dir(module.join("dst")).unwrap();
                            }
                            Ok(ResolvedEndpoint {
                                root: dst_root,
                                read_only: false,
                                source_root: None,
                                destination_root: Some(Arc::new(held)),
                            })
                        })
                    })
                };
                let open = SessionOpen {
                    initiator_role: TransferRole::Source as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    ..Default::default()
                };
                let (initiator_transport, responder_transport) = transport::in_process_pair();
                let responder = run_responder(
                    HelloConfig::default(),
                    responder_transport,
                    SourceResponderTarget::Fixed(Arc::new(FsTransferSource::new(PathBuf::new()))),
                    DestinationTarget::Resolve(resolver),
                    ResponderInstruments::default(),
                    ResponderPolicy::default(),
                );
                let cfg = SourceSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: SessionEndpoint::initiator(open),
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                    instruments: SourceInstruments::default(),
                };
                let (initiator, responder) = tokio::join!(
                    run_source(
                        cfg,
                        initiator_transport,
                        Arc::new(FsTransferSource::new(src_root.clone())),
                    ),
                    responder
                );
                let _ = responder;
                assert_eq!(
                    std::fs::read_dir(&outside).unwrap().count(),
                    0,
                    "{case}: nothing is written outside the module"
                );
                if a_link {
                    let summary = initiator.unwrap_or_else(|e| panic!("{case}: source: {e:#}"));
                    // TREE_FIDELITY slice 3: the two files, and the directory
                    // `sub` the source carries — each failed as itself; and
                    // where the root's own part is not there yet, the root's
                    // entry too, whose place leads out.
                    let expected = if missing { 4 } else { 3 };
                    assert_eq!(summary.files_failed, expected, "{case}: {summary:?}");
                    continue;
                }
                assert_eq!(
                    std::fs::read_dir(module.join("dst")).unwrap().count(),
                    0,
                    "{case}: nothing in the directory put at its path: {initiator:?}"
                );
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): what is put at a destination root's path
    /// once the run holds that root — a link to `outside`, or another
    /// directory — each with a `victim.txt` of its own, `mirror`'s to delete
    /// if its pass were made of it; the root held, which has one too, is
    /// moved aside to `<root>.held`.
    #[cfg(unix)]
    fn give_the_roots_path_away(dst_root: &Path, outside: &Path, a_link: bool) {
        let mut held = dst_root.as_os_str().to_owned();
        held.push(".held");
        std::fs::write(dst_root.join("victim.txt"), b"keep").unwrap();
        std::fs::rename(dst_root, held).expect("move the root aside");
        std::fs::write(outside.join("victim.txt"), b"keep").unwrap();
        if a_link {
            std::os::unix::fs::symlink(outside, dst_root).expect("a link in its place");
        } else {
            std::fs::create_dir(dst_root).expect("another directory in its place");
            std::fs::write(dst_root.join("victim.txt"), b"keep").unwrap();
        }
    }

    /// TREE_FIDELITY D10 (slice 2): [`give_the_roots_path_away`], just before
    /// the first file is opened to be written beneath `dst_root` — once the
    /// run holds its root and before its delete pass.
    #[cfg(unix)]
    fn give_the_roots_path_away_at_the_first_write(
        dst_root: &Path,
        outside: &Path,
        a_link: bool,
    ) -> impl Drop {
        struct Cleared(PathBuf);
        impl Drop for Cleared {
            fn drop(&mut self) {
                if let Ok(mut hooks) = crate::copy::BEFORE_A_WRITE_OPENS.lock() {
                    hooks.retain(|(under, _)| under != &self.0);
                }
            }
        }
        let (at, to) = (dst_root.to_path_buf(), outside.to_path_buf());
        let once = std::sync::Once::new();
        crate::copy::BEFORE_A_WRITE_OPENS
            .lock()
            .expect("write seams")
            .push((
                dst_root.to_path_buf(),
                Arc::new(move |_: &Path| {
                    once.call_once(|| give_the_roots_path_away(&at, &to, a_link));
                }),
            ));
        Cleared(dst_root.to_path_buf())
    }

    /// What a `mirror` session did to the `victim.txt`s
    /// [`give_the_roots_path_away`] put out of its reach, and the one in the
    /// root held: each still there with its bytes — a plan made by the path
    /// is not applied to the root held either.
    #[cfg(unix)]
    fn assert_no_victim_was_deleted(case: &str, dst_root: &Path, outside: &Path, a_link: bool) {
        let held = PathBuf::from(format!("{}.held", dst_root.display()));
        assert!(held.is_dir(), "{case}: the seam ran");
        assert_eq!(
            std::fs::read(held.join("victim.txt")).ok().as_deref(),
            Some(&b"keep"[..]),
            "{case}: nothing is deleted in the root held by a plan made of another"
        );
        assert_eq!(
            std::fs::read(outside.join("victim.txt")).ok().as_deref(),
            Some(&b"keep"[..]),
            "{case}: nothing outside the destination is deleted"
        );
        if !a_link {
            assert_eq!(
                std::fs::read(dst_root.join("victim.txt")).ok().as_deref(),
                Some(&b"keep"[..]),
                "{case}: nothing is deleted in the directory put at its path"
            );
        }
    }

    /// TREE_FIDELITY D10 (slice 2): `mirror`'s delete pass on a served
    /// destination starts from the root its resolver HELD, never from the
    /// root's path looked up again — each way a destination reaches a place.
    /// After the resolver holds the root, its path is given a link out of
    /// the module, or another directory, each holding a file the source does
    /// not have: neither is deleted, nor anything else — the pass refuses a
    /// root whose path names something else. Reached again by its canonical
    /// path, the pass planned what the path named and deleted it: through
    /// the link, OUTSIDE the module, and in the other directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_served_mirror_deletes_nothing_in_what_took_its_roots_path() {
        for &(way, off) in crate::copy::EACH_WAY {
            for a_link in [false, true] {
                let case = format!("{way}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (src_root, module, outside) =
                    (root.join("src"), root.join("module"), root.join("outside"));
                std::fs::create_dir_all(&src_root).unwrap();
                std::fs::create_dir_all(module.join("dst")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                let dst_root = module.join("dst");
                let resolver: Box<OpenResolver> = {
                    let (dst_root, module, outside) =
                        (dst_root.clone(), module.clone(), outside.clone());
                    Box::new(move |_open: &SessionOpen| {
                        let (dst_root, module, outside) =
                            (dst_root.clone(), module.clone(), outside.clone());
                        Box::pin(async move {
                            let held = crate::copy::Within::reach_within(&dst_root, &module)
                                .expect("held");
                            give_the_roots_path_away(&dst_root, &outside, a_link);
                            Ok(ResolvedEndpoint {
                                root: dst_root,
                                read_only: false,
                                source_root: None,
                                destination_root: Some(Arc::new(held)),
                            })
                        })
                    })
                };
                let open = SessionOpen {
                    initiator_role: TransferRole::Source as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    mirror_enabled: true,
                    mirror_kind: MirrorMode::All as i32,
                    ..Default::default()
                };
                let (initiator_transport, responder_transport) = transport::in_process_pair();
                let responder = run_responder(
                    HelloConfig::default(),
                    responder_transport,
                    SourceResponderTarget::Fixed(Arc::new(FsTransferSource::new(PathBuf::new()))),
                    DestinationTarget::Resolve(resolver),
                    ResponderInstruments::default(),
                    ResponderPolicy::default(),
                );
                let cfg = SourceSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: SessionEndpoint::initiator(open),
                    plan_options: PlanOptions::default(),
                    data_plane_host: None,
                    instruments: SourceInstruments::default(),
                };
                let _ = tokio::join!(
                    run_source(
                        cfg,
                        initiator_transport,
                        Arc::new(FsTransferSource::new(src_root.clone())),
                    ),
                    responder
                );
                assert_no_victim_was_deleted(&case, &dst_root, &outside, a_link);
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): the same where the destination holds its
    /// root as the session begins (a pull's, and a push's to a responder of
    /// a fixed root) — both initiator roles, each way: the root's path given
    /// a link out, or another directory, as the first file is written; the
    /// delete pass deletes nothing in either. Reached again by its canonical
    /// path, the pass deleted the other directory's file (a link out was
    /// refused by the check of its path, and still is).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_mirror_deletes_nothing_in_what_took_the_path_of_the_root_it_held() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            for &(way, off) in crate::copy::EACH_WAY {
                for a_link in [false, true] {
                    let case = format!("{initiator_role:?}, {way}, a link {a_link}");
                    let tmp = tempfile::tempdir().expect("tempdir");
                    let root = tmp.path().canonicalize().expect("canonical tempdir");
                    let _switched = crate::copy::kernel_walk_switched(&root, off);
                    let (src_root, dst_root, outside) =
                        (root.join("src"), root.join("dst"), root.join("outside"));
                    std::fs::create_dir_all(&src_root).unwrap();
                    std::fs::create_dir_all(&dst_root).unwrap();
                    std::fs::create_dir_all(&outside).unwrap();
                    std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                    let _seam =
                        give_the_roots_path_away_at_the_first_write(&dst_root, &outside, a_link);
                    let open = SessionOpen {
                        initiator_role: initiator_role as i32,
                        compare_mode: ComparisonMode::SizeMtime as i32,
                        in_stream_bytes: true,
                        mirror_enabled: true,
                        mirror_kind: MirrorMode::All as i32,
                        ..Default::default()
                    };
                    let _ = run_in_stream_session(
                        open,
                        Arc::new(FsTransferSource::new(src_root.clone())),
                        &dst_root,
                    )
                    .await;
                    assert_no_victim_was_deleted(&case, &dst_root, &outside, a_link);
                }
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): and a local `mirror`, whose destination
    /// is held as the run begins — each way: the root's path given a link
    /// out, or another directory, as the first file is written; the delete
    /// pass deletes nothing in either. Reached again by its canonical path,
    /// the pass deleted the other directory's file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_local_mirror_deletes_nothing_in_what_took_the_path_of_its_root() {
        for &(way, off) in crate::copy::EACH_WAY {
            for a_link in [false, true] {
                let case = format!("{way}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (src_root, dst_root, outside) =
                    (root.join("src"), root.join("dst"), root.join("outside"));
                std::fs::create_dir_all(&src_root).unwrap();
                std::fs::create_dir_all(&dst_root).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                let _seam =
                    give_the_roots_path_away_at_the_first_write(&dst_root, &outside, a_link);
                let outcome = local::run_local_session(
                    &src_root,
                    &dst_root,
                    local::LocalMirrorOptions {
                        mirror: true,
                        perf_history: false,
                        ..local::LocalMirrorOptions::default()
                    },
                )
                .await;
                assert_no_victim_was_deleted(&case, &dst_root, &outside, a_link);
                // And the run says so: it ends as an error, never as a
                // mirror that was made.
                assert!(outcome.is_err(), "{case}: ended as a mirror made");
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): a pass whose plan was made of the root
    /// held removes beneath THAT root even when its path is given to another
    /// directory as the removals begin: the root's `victim.txt` goes, and the
    /// other directory's stays. Removed from the root found again by its
    /// path, the other directory's was deleted.
    #[cfg(unix)]
    #[test]
    fn a_mirror_pass_removes_beneath_the_root_it_holds_not_its_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (dst_root, held_at) = (root.join("dst"), root.join("dst.held"));
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::write(dst_root.join("victim.txt"), b"planned").unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst_root).unwrap();
        let within = crate::copy::Within::hold(canonical.clone());
        let (at, saved) = (dst_root.clone(), held_at.clone());
        let _seam = crate::deletion::between_each_in_tests(move |stage, _| {
            if stage == "removing a planned entry" && !saved.exists() {
                std::fs::rename(&at, &saved).unwrap();
                std::fs::create_dir(&at).unwrap();
                std::fs::write(at.join("victim.txt"), b"keep").unwrap();
            }
        });
        let deleted = mirror_delete_pass_keeping(
            &dst_root,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &[],
            &crate::fs_enum::FileFilter::default(),
            &[],
            &crate::not_carried::Protection::default(),
            false,
            Some(&canonical),
            Some(&within),
            &AtomicBool::new(false),
            true,
            &mut |_, _| {},
            &crate::claims::DestinationClaims::new(),
        )
        .expect("the pass runs");
        assert!(held_at.is_dir(), "the seam ran");
        assert_eq!(deleted, (1, 0));
        assert!(
            !held_at.join("victim.txt").exists(),
            "removed in the root held"
        );
        assert_eq!(
            std::fs::read(dst_root.join("victim.txt")).unwrap(),
            b"keep",
            "nothing is deleted in the directory put at its path"
        );
    }

    /// TREE_FIDELITY D10 (slice 2): `dst_root`'s path given away — the root
    /// held moved aside to `<root>.held`, and a link to `outside` or another
    /// directory put at the path, each holding an `intruder.txt` (and the
    /// other directory a `sub/intruder.txt`) that no plan of the root held
    /// names.
    #[cfg(unix)]
    fn give_the_path_away_after_the_check(dst_root: &Path, outside: &Path, a_link: bool) {
        let mut held = dst_root.as_os_str().to_owned();
        held.push(".held");
        std::fs::rename(dst_root, held).expect("move the root aside");
        std::fs::write(outside.join("intruder.txt"), b"outside").unwrap();
        if a_link {
            std::os::unix::fs::symlink(outside, dst_root).expect("a link in its place");
        } else {
            std::fs::create_dir_all(dst_root.join("sub")).expect("another directory");
            std::fs::write(dst_root.join("intruder.txt"), b"other").unwrap();
            std::fs::write(dst_root.join("sub/intruder.txt"), b"other").unwrap();
        }
    }

    /// What a `mirror` pass made of the root it held, its path given away
    /// after the check ([`give_the_path_away_after_the_check`]): the root
    /// held lost its own extraneous `extra.txt` and kept `kept` — the plan
    /// was of THAT directory — and nothing in the directory put at its path,
    /// nor outside, was deleted.
    #[cfg(unix)]
    fn assert_the_plan_was_of_the_root_held(
        case: &str,
        dst_root: &Path,
        outside: &Path,
        a_link: bool,
        kept: &str,
    ) {
        let held = PathBuf::from(format!("{}.held", dst_root.display()));
        assert!(held.is_dir(), "{case}: the seam ran");
        assert!(
            !held.join("extra.txt").exists(),
            "{case}: the root held's own extraneous file is deleted — the plan was of it"
        );
        assert!(held.join(kept).exists(), "{case}: {kept} is kept");
        assert_eq!(
            std::fs::read(outside.join("intruder.txt")).ok().as_deref(),
            Some(&b"outside"[..]),
            "{case}: nothing outside the destination is deleted"
        );
        if !a_link {
            for name in ["intruder.txt", "sub/intruder.txt"] {
                assert_eq!(
                    std::fs::read(dst_root.join(name)).ok().as_deref(),
                    Some(&b"other"[..]),
                    "{case}: nothing in the directory put at its path is planned or deleted"
                );
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): a pass whose root is found to be the one
    /// held, its path then given away BEFORE ITS PLAN IS WALKED — to another
    /// directory, and to a link out — makes its plan of the root held: it
    /// walks beneath the very directory its removals start from. The root
    /// held loses its extraneous files and directory and keeps what the
    /// source has; nothing in what took the path is planned or deleted, nor
    /// anything outside. Walked from the path again, the plan was of the
    /// other directory (or of what the link led to), and the root held kept
    /// its extraneous files.
    #[cfg(unix)]
    #[test]
    fn a_mirror_plan_is_made_of_the_root_held_whatever_its_path_names_after_the_check() {
        for &(way, off) in crate::copy::EACH_WAY {
            for a_link in [false, true] {
                let case = format!("{way}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (dst_root, outside) = (root.join("dst"), root.join("outside"));
                std::fs::create_dir_all(dst_root.join("sub")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(dst_root.join("keep.txt"), b"kept").unwrap();
                std::fs::write(dst_root.join("extra.txt"), b"extraneous").unwrap();
                std::fs::write(dst_root.join("sub/extra.txt"), b"extraneous").unwrap();
                let canonical = crate::path_safety::canonical_dest_root(&dst_root).unwrap();
                let within = crate::copy::Within::hold(canonical.clone());
                let _seam = {
                    let (dst_root, outside) = (dst_root.clone(), outside.clone());
                    once_before_a_plan_is_walked(&dst_root.clone(), move || {
                        give_the_path_away_after_the_check(&dst_root, &outside, a_link)
                    })
                };
                let deleted = mirror_delete_pass_keeping(
                    &dst_root,
                    &HashSet::from(["keep.txt".to_string()]),
                    &[],
                    &HashSet::new(),
                    &[],
                    &crate::fs_enum::FileFilter::default(),
                    &[],
                    &crate::not_carried::Protection::default(),
                    false,
                    Some(&canonical),
                    Some(&within),
                    &AtomicBool::new(false),
                    true,
                    &mut |_, _| {},
                    &crate::claims::DestinationClaims::new(),
                )
                .unwrap_or_else(|error| panic!("{case}: the pass runs: {error:#}"));
                assert_eq!(deleted, (2, 1), "{case}: extra.txt, sub/extra.txt and sub");
                assert_the_plan_was_of_the_root_held(
                    &case, &dst_root, &outside, a_link, "keep.txt",
                );
                assert!(
                    !root.join("dst.held/sub").exists(),
                    "{case}: the root held's extraneous directory goes"
                );
            }
        }
    }

    /// TREE_FIDELITY D10 (slice 2): the same with the root's path given to
    /// another directory IN THE MIDDLE of the plan's walk — as it is about to
    /// enter `sub` — and put back after: the walk goes on beneath the
    /// directories it holds, so the plan is all of the root held, and
    /// nothing of what was at the path meanwhile. Walked by path, the walk
    /// entered the other directory's `sub` and planned its file there.
    #[cfg(unix)]
    #[test]
    fn a_mirror_plan_walked_while_its_roots_path_is_given_away_is_of_the_root_held() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (dst_root, other) = (root.join("dst"), root.join("other"));
        std::fs::create_dir_all(dst_root.join("sub")).unwrap();
        std::fs::write(dst_root.join("keep.txt"), b"kept").unwrap();
        std::fs::write(dst_root.join("extra.txt"), b"extraneous").unwrap();
        std::fs::write(dst_root.join("sub/extra.txt"), b"extraneous").unwrap();
        std::fs::create_dir_all(other.join("sub")).unwrap();
        std::fs::write(other.join("sub/intruder.txt"), b"other").unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst_root).unwrap();
        let within = crate::copy::Within::hold(canonical.clone());
        let saved = root.join("dst.held");
        let _given = {
            let (dst_root, other, saved) = (dst_root.clone(), other.clone(), saved.clone());
            let once = std::sync::Once::new();
            crate::held::before_entering_under(&dst_root.clone(), move |entering| {
                if entering == dst_root.join("sub") {
                    once.call_once(|| {
                        std::fs::rename(&dst_root, &saved).unwrap();
                        std::fs::rename(&other, &dst_root).unwrap();
                    });
                }
            })
        };
        let mut removed = Vec::new();
        let deleted = mirror_delete_pass_keeping(
            &dst_root,
            &HashSet::from(["keep.txt".to_string()]),
            &[],
            &HashSet::new(),
            &[],
            &crate::fs_enum::FileFilter::default(),
            &[],
            &crate::not_carried::Protection::default(),
            false,
            Some(&canonical),
            Some(&within),
            &AtomicBool::new(false),
            true,
            &mut |target, _| removed.push(target.to_path_buf()),
            &crate::claims::DestinationClaims::new(),
        )
        .expect("the pass runs");
        assert!(saved.is_dir(), "the seam ran");
        removed.sort();
        assert_eq!(
            removed,
            [
                dst_root.join("extra.txt"),
                dst_root.join("sub"),
                dst_root.join("sub/extra.txt")
            ],
            "the plan is of the root held, whole"
        );
        assert_eq!(deleted, (2, 1));
        assert!(!saved.join("extra.txt").exists() && !saved.join("sub").exists());
        assert!(saved.join("keep.txt").exists());
        assert_eq!(
            std::fs::read(dst_root.join("sub/intruder.txt")).unwrap(),
            b"other",
            "nothing of what was at the path is planned or deleted"
        );
    }

    /// TREE_FIDELITY D10 and TRANSFER_RULINGS T2 (slice 2): the look that
    /// keeps a file the run claimed is taken beneath the root held, of the
    /// file the removal would take. The root held has `report.txt`, which
    /// the source does not name but the run claimed (it vouched for it under
    /// another name); after the check its path is given to another directory
    /// holding a `report.txt` of its own, unclaimed. The claimed file stays,
    /// and the root held's other extraneous file goes. Looked at by its
    /// path, the other directory's file answered, and the claimed file was
    /// deleted.
    #[cfg(unix)]
    #[test]
    fn a_file_the_run_claimed_is_looked_at_beneath_the_root_held() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (dst_root, outside) = (root.join("dst"), root.join("outside"));
        std::fs::create_dir_all(&dst_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dst_root.join("report.txt"), b"vouched for").unwrap();
        std::fs::write(dst_root.join("extra.txt"), b"extraneous").unwrap();
        let claims = crate::claims::DestinationClaims::new();
        let found = std::fs::symlink_metadata(dst_root.join("report.txt")).unwrap();
        claims
            .claim(
                Some((found.dev(), found.ino())),
                &crate::entry_name::EntryName::text("Report.txt"),
            )
            .unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst_root).unwrap();
        let within = crate::copy::Within::hold(canonical.clone());
        let _seam = {
            let (dst_root, outside) = (dst_root.clone(), outside.clone());
            once_before_a_plan_is_walked(&dst_root.clone(), move || {
                give_the_path_away_after_the_check(&dst_root, &outside, false);
                std::fs::write(dst_root.join("report.txt"), b"unclaimed").unwrap();
            })
        };
        let deleted = mirror_delete_pass_keeping(
            &dst_root,
            &HashSet::new(),
            &[],
            &HashSet::new(),
            &[],
            &crate::fs_enum::FileFilter::default(),
            &[],
            &crate::not_carried::Protection::default(),
            false,
            Some(&canonical),
            Some(&within),
            &AtomicBool::new(false),
            true,
            &mut |_, _| {},
            &claims,
        )
        .expect("the pass runs");
        let held = root.join("dst.held");
        assert!(held.is_dir(), "the seam ran");
        assert_eq!(
            std::fs::read(held.join("report.txt")).ok().as_deref(),
            Some(&b"vouched for"[..]),
            "a file the run claimed is not deleted"
        );
        assert!(!held.join("extra.txt").exists(), "the extraneous file goes");
        assert_eq!(deleted, (1, 0));
        assert_eq!(
            std::fs::read(dst_root.join("report.txt")).unwrap(),
            b"unclaimed"
        );
    }

    /// TREE_FIDELITY D10 (slice 2): the pairing a filesystem makes of a
    /// source name with a destination entry of another spelling asks the
    /// root held — beneath it, by name — never what took its path. The
    /// source keeps `dir/é.txt`, which the root held does not have, and the
    /// root held has an extraneous `dir/other.txt`; after the check the path
    /// is given to a directory where `dir/é.txt` and `dir/other.txt` are one
    /// file (two names of it). `dir/other.txt` of the root held is deleted:
    /// nothing in the root held pairs with the source's name. Asked of the
    /// path, the other directory paired them, and the extraneous file was
    /// kept.
    #[cfg(unix)]
    #[test]
    fn a_mirror_pairs_names_by_what_the_root_held_holds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical tempdir");
        let (dst_root, outside) = (root.join("dst"), root.join("outside"));
        std::fs::create_dir_all(dst_root.join("dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(dst_root.join("dir/other.txt"), b"extraneous").unwrap();
        let canonical = crate::path_safety::canonical_dest_root(&dst_root).unwrap();
        let within = crate::copy::Within::hold(canonical.clone());
        let _seam = {
            let (dst_root, outside) = (dst_root.clone(), outside.clone());
            once_before_a_plan_is_walked(&dst_root.clone(), move || {
                give_the_path_away_after_the_check(&dst_root, &outside, false);
                std::fs::create_dir_all(dst_root.join("dir")).unwrap();
                std::fs::write(dst_root.join("dir/\u{e9}.txt"), b"one file").unwrap();
                std::fs::hard_link(
                    dst_root.join("dir/\u{e9}.txt"),
                    dst_root.join("dir/other.txt"),
                )
                .unwrap();
            })
        };
        let deleted = mirror_delete_pass_keeping(
            &dst_root,
            &HashSet::from(["dir/\u{e9}.txt".to_string()]),
            &[],
            &HashSet::new(),
            &[],
            &crate::fs_enum::FileFilter::default(),
            &[],
            &crate::not_carried::Protection::default(),
            false,
            Some(&canonical),
            Some(&within),
            &AtomicBool::new(false),
            true,
            &mut |_, _| {},
            &crate::claims::DestinationClaims::new(),
        )
        .expect("the pass runs");
        let held = root.join("dst.held");
        assert!(held.is_dir(), "the seam ran");
        assert!(
            !held.join("dir/other.txt").exists(),
            "nothing in the root held pairs with the source's name: its extraneous file goes"
        );
        assert_eq!(deleted.0, 1);
        assert!(dst_root.join("dir/other.txt").exists());
    }

    /// TREE_FIDELITY D10 (slice 2), each way a destination reaches a place —
    /// a push to a fixed root and a pull (both initiator roles), a served
    /// push (its resolver's hold), a destination given its caller's hold (a
    /// daemon pulling from another) and a local `mirror` — each way a path
    /// is given away (another directory, a link out): the root's path given
    /// away after the pass found it to be the root held and before its plan
    /// is walked. The run's file lands in the root held, its plan is of that
    /// root — its own extraneous file goes — and nothing in what took the
    /// path, nor outside, is deleted; the run is a mirror made. Walked from
    /// the path again, the plan was of the other directory or of what the
    /// link led to, and the root held kept its extraneous file.
    #[cfg(unix)]
    #[tokio::test]
    async fn every_route_plans_its_mirror_of_the_root_it_holds() {
        for route in ["push", "pull", "served", "held", "local"] {
            for a_link in [false, true] {
                let case = format!("{route}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let (src_root, module, outside) =
                    (root.join("src"), root.join("module"), root.join("outside"));
                let dst_root = module.join("dst");
                std::fs::create_dir_all(&src_root).unwrap();
                std::fs::create_dir_all(&dst_root).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                std::fs::write(dst_root.join("extra.txt"), b"extraneous").unwrap();
                let _seam = {
                    let (dst_root, outside) = (dst_root.clone(), outside.clone());
                    once_before_a_plan_is_walked(&dst_root.clone(), move || {
                        give_the_path_away_after_the_check(&dst_root, &outside, a_link)
                    })
                };
                let open = |initiator_role: TransferRole| SessionOpen {
                    initiator_role: initiator_role as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    mirror_enabled: true,
                    mirror_kind: MirrorMode::All as i32,
                    ..Default::default()
                };
                let made: Result<(), String> = match route {
                    "push" | "pull" => {
                        let role = if route == "push" {
                            TransferRole::Source
                        } else {
                            TransferRole::Destination
                        };
                        let (source, destination) = run_in_stream_session(
                            open(role),
                            Arc::new(FsTransferSource::new(src_root.clone())),
                            &dst_root,
                        )
                        .await;
                        source
                            .map(drop)
                            .and(destination.map(drop))
                            .map_err(|error| format!("{error:#}"))
                    }
                    "served" => {
                        let resolver: Box<OpenResolver> = {
                            let (dst_root, module) = (dst_root.clone(), module.clone());
                            Box::new(move |_open: &SessionOpen| {
                                let (dst_root, module) = (dst_root.clone(), module.clone());
                                Box::pin(async move {
                                    let held =
                                        crate::copy::Within::reach_within(&dst_root, &module)
                                            .expect("held");
                                    Ok(ResolvedEndpoint {
                                        root: dst_root,
                                        read_only: false,
                                        source_root: None,
                                        destination_root: Some(Arc::new(held)),
                                    })
                                })
                            })
                        };
                        let (initiator_transport, responder_transport) =
                            transport::in_process_pair();
                        let responder = run_responder(
                            HelloConfig::default(),
                            responder_transport,
                            SourceResponderTarget::Fixed(Arc::new(FsTransferSource::new(
                                PathBuf::new(),
                            ))),
                            DestinationTarget::Resolve(resolver),
                            ResponderInstruments::default(),
                            ResponderPolicy::default(),
                        );
                        let cfg = SourceSessionConfig {
                            hello: HelloConfig::default(),
                            endpoint: SessionEndpoint::initiator(open(TransferRole::Source)),
                            plan_options: PlanOptions::default(),
                            data_plane_host: None,
                            instruments: SourceInstruments::default(),
                        };
                        let (source, responder) = tokio::join!(
                            run_source(
                                cfg,
                                initiator_transport,
                                Arc::new(FsTransferSource::new(src_root.clone())),
                            ),
                            responder
                        );
                        source
                            .map(drop)
                            .and(responder.map(drop))
                            .map_err(|error| format!("{error:#}"))
                    }
                    "held" => {
                        let held =
                            crate::copy::Within::reach_within(&dst_root, &module).expect("held");
                        let (initiator_transport, responder_transport) =
                            transport::in_process_pair();
                        let responder = run_responder(
                            HelloConfig::default(),
                            responder_transport,
                            SourceResponderTarget::Fixed(Arc::new(FsTransferSource::new(
                                src_root.clone(),
                            ))),
                            DestinationTarget::Fixed(PathBuf::new()),
                            ResponderInstruments::default(),
                            ResponderPolicy::default(),
                        );
                        let cfg = DestinationSessionConfig {
                            hello: HelloConfig::default(),
                            endpoint: SessionEndpoint::initiator(open(TransferRole::Destination)),
                            data_plane_host: None,
                            receiver_capacity: None,
                            instruments: Default::default(),
                            local_apply: None,
                        };
                        let (destination, responder) = tokio::join!(
                            run_destination(
                                cfg,
                                initiator_transport,
                                DestinationTarget::Held(dst_root.clone(), Arc::new(held)),
                            ),
                            responder
                        );
                        destination
                            .map(drop)
                            .and(responder.map(drop))
                            .map_err(|error| format!("{error:#}"))
                    }
                    _ => local::run_local_session(
                        &src_root,
                        &dst_root,
                        local::LocalMirrorOptions {
                            mirror: true,
                            perf_history: false,
                            ..local::LocalMirrorOptions::default()
                        },
                    )
                    .await
                    .map(drop)
                    .map_err(|error| format!("{error:#}")),
                };
                made.unwrap_or_else(|error| panic!("{case}: a mirror made: {error}"));
                assert_the_plan_was_of_the_root_held(&case, &dst_root, &outside, a_link, "f.txt");
            }
        }
    }

    /// TREE_FIDELITY D12 (slice 2): a DESTINATION initiator given a root its
    /// caller judged and held ([`DestinationTarget::Held`] — a daemon pulling
    /// from another daemon) writes beneath that hold, never beneath what the
    /// path names when the session begins — each way a destination reaches a
    /// place, for a root that is there and for one two names of which are not
    /// there yet. Once it is held, the part that stood is moved aside and its
    /// path given either a link out of the module — nothing is written
    /// outside — or another directory, into which nothing is written. Held
    /// from the path when the destination was made, the files went through
    /// the link out of the module, and into the other directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_pulled_destination_writes_beneath_the_root_its_caller_held() {
        for &(way, off) in crate::copy::EACH_WAY {
            for (missing, a_link) in [(false, false), (true, false), (false, true), (true, true)] {
                let case = format!("{way}, missing {missing}, a link {a_link}");
                let tmp = tempfile::tempdir().expect("tempdir");
                let root = tmp.path().canonicalize().expect("canonical tempdir");
                let _switched = crate::copy::kernel_walk_switched(&root, off);
                let (src_root, module, outside) =
                    (root.join("src"), root.join("module"), root.join("outside"));
                std::fs::create_dir_all(src_root.join("sub")).unwrap();
                std::fs::create_dir_all(module.join("dst")).unwrap();
                std::fs::create_dir_all(&outside).unwrap();
                std::fs::write(src_root.join("f.txt"), b"inside").unwrap();
                std::fs::write(src_root.join("sub/g.txt"), b"below").unwrap();
                let dst_root = if missing {
                    module.join("dst/new/deeper")
                } else {
                    module.join("dst")
                };
                let held = crate::copy::Within::reach_within(&dst_root, &module).expect("held");
                std::fs::rename(module.join("dst"), module.join("dst.held")).unwrap();
                if a_link {
                    std::os::unix::fs::symlink(&outside, module.join("dst")).unwrap();
                } else {
                    std::fs::create_dir(module.join("dst")).unwrap();
                }
                let open = SessionOpen {
                    initiator_role: TransferRole::Destination as i32,
                    compare_mode: ComparisonMode::SizeMtime as i32,
                    in_stream_bytes: true,
                    ..Default::default()
                };
                let (initiator_transport, responder_transport) = transport::in_process_pair();
                let responder = run_responder(
                    HelloConfig::default(),
                    responder_transport,
                    SourceResponderTarget::Fixed(Arc::new(FsTransferSource::new(src_root.clone()))),
                    DestinationTarget::Fixed(PathBuf::new()),
                    ResponderInstruments::default(),
                    ResponderPolicy::default(),
                );
                let cfg = DestinationSessionConfig {
                    hello: HelloConfig::default(),
                    endpoint: SessionEndpoint::initiator(open),
                    data_plane_host: None,
                    receiver_capacity: None,
                    instruments: Default::default(),
                    local_apply: None,
                };
                let (initiator, responder) = tokio::join!(
                    run_destination(
                        cfg,
                        initiator_transport,
                        DestinationTarget::Held(dst_root.clone(), Arc::new(held)),
                    ),
                    responder
                );
                let _ = responder;
                assert_eq!(
                    std::fs::read_dir(&outside).unwrap().count(),
                    0,
                    "{case}: nothing is written outside the module: {initiator:?}"
                );
                if !a_link {
                    assert_eq!(
                        std::fs::read_dir(module.join("dst")).unwrap().count(),
                        0,
                        "{case}: nothing in the directory put at its path: {initiator:?}"
                    );
                }
            }
        }
    }

    /// One served session over the in-process transport: `run_responder`
    /// under `policy`, its transport's connection arriving on
    /// `responder_local` (`None`: no address known), against an initiator
    /// of `initiator_role`, which dials the loopback when granted a data
    /// plane. Data direction is fixed, `src_root` → `dst_root`. Returns the
    /// session's summary, which both ends must agree on.
    async fn run_served_session(
        initiator_role: TransferRole,
        policy: ResponderPolicy,
        responder_local: Option<std::net::SocketAddr>,
        src_root: &Path,
        dst_root: &Path,
    ) -> TransferSummary {
        let open = SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: ComparisonMode::SizeMtime as i32,
            ..Default::default()
        };
        let (initiator_transport, responder_transport) = transport::in_process_pair();
        let responder_transport = responder_transport.with_local_addr(responder_local);
        let source: Arc<dyn TransferSource> =
            Arc::new(FsTransferSource::new(src_root.to_path_buf()));
        let responder = run_responder(
            HelloConfig::default(),
            responder_transport,
            SourceResponderTarget::Fixed(Arc::clone(&source)),
            DestinationTarget::Fixed(dst_root.to_path_buf()),
            ResponderInstruments::default(),
            policy,
        );
        let session = async {
            match initiator_role {
                TransferRole::Source => {
                    let cfg = SourceSessionConfig {
                        hello: HelloConfig::default(),
                        endpoint: SessionEndpoint::initiator(open),
                        plan_options: PlanOptions::default(),
                        data_plane_host: Some("127.0.0.1".into()),
                        instruments: Default::default(),
                    };
                    let (initiator, responder) =
                        tokio::join!(run_source(cfg, initiator_transport, source), responder);
                    let summary = initiator.expect("source initiator succeeds");
                    match responder.expect("destination responder succeeds") {
                        ResponderOutcome::Destination(outcome) => {
                            assert_eq!(outcome.summary, summary)
                        }
                        ResponderOutcome::Source(_) => panic!("the responder must receive"),
                    }
                    summary
                }
                TransferRole::Destination => {
                    let cfg = DestinationSessionConfig {
                        hello: HelloConfig::default(),
                        endpoint: SessionEndpoint::initiator(open),
                        data_plane_host: Some("127.0.0.1".into()),
                        receiver_capacity: None,
                        instruments: Default::default(),
                        local_apply: None,
                    };
                    let (initiator, responder) = tokio::join!(
                        run_destination(
                            cfg,
                            initiator_transport,
                            DestinationTarget::Fixed(dst_root.to_path_buf())
                        ),
                        responder
                    );
                    let outcome = initiator.expect("destination initiator succeeds");
                    match responder.expect("source responder succeeds") {
                        ResponderOutcome::Source(summary) => assert_eq!(summary, outcome.summary),
                        ResponderOutcome::Destination(_) => panic!("the responder must send"),
                    }
                    outcome.summary
                }
                TransferRole::Unspecified => unreachable!("fixture picks a role"),
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), session)
            .await
            .expect("served session timed out")
    }

    /// data-plane-binds-all-addresses: a responder whose data plane cannot
    /// open where its session arrived — that address will not bind, or no
    /// address is known — grants none, and the session completes over the
    /// in-stream carrier, in both layouts. The loopback case is the control:
    /// the same session with an address that binds rides the data plane.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_responder_that_cannot_open_its_data_plane_carries_the_session_in_stream() {
        use std::net::{Ipv4Addr, SocketAddr};
        // TEST-NET-1 (RFC 5737): no machine owns it, so it will not bind.
        let unowned = Ipv4Addr::new(192, 0, 2, 1);
        let unbindable = std::net::TcpListener::bind((unowned, 0)).is_err();
        if !unbindable {
            eprintln!(
                "SKIPPED (bind-failure case only): this machine binds {unowned}, \
                 so it cannot stand for an address that will not bind"
            );
        }
        let cases = [
            (
                "loopback (control)",
                Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
                false,
            ),
            (
                "an address that will not bind",
                Some(SocketAddr::from((unowned, 9031))),
                true,
            ),
            ("no address", None, true),
        ];
        for (label, data_plane_addr, expect_in_stream) in cases {
            if label.starts_with("an address") && !unbindable {
                continue;
            }
            for initiator_role in [TransferRole::Source, TransferRole::Destination] {
                let src = tempfile::tempdir().unwrap();
                let dst = tempfile::tempdir().unwrap();
                std::fs::write(src.path().join("a.txt"), b"alpha").unwrap();
                std::fs::create_dir_all(src.path().join("sub")).unwrap();
                std::fs::write(src.path().join("sub/b.txt"), b"beta beta").unwrap();
                let summary = run_served_session(
                    initiator_role,
                    ResponderPolicy::default(),
                    data_plane_addr,
                    src.path(),
                    dst.path(),
                )
                .await;
                assert_eq!(
                    summary.in_stream_carrier_used, expect_in_stream,
                    "{label}, initiator {initiator_role:?}: carrier"
                );
                assert_eq!(summary.files_transferred, 2, "{label}, {initiator_role:?}");
                assert_eq!(
                    std::fs::read(dst.path().join("a.txt")).unwrap(),
                    b"alpha",
                    "{label}, {initiator_role:?}"
                );
                assert_eq!(
                    std::fs::read(dst.path().join("sub/b.txt")).unwrap(),
                    b"beta beta",
                    "{label}, {initiator_role:?}"
                );
            }
        }
    }

    /// A source that wedges once it is asked for bytes: every payload's
    /// preparation waits forever — as a read from a hung disk would —
    /// while its scan, its manifest and its control stream are healthy.
    struct WedgedPayloadSource {
        inner: FsTransferSource,
    }

    #[async_trait::async_trait]
    impl TransferSource for WedgedPayloadSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            std::future::pending().await
        }

        async fn open_file(&self, _header: &FileHeader) -> Result<OpenedSourceFile> {
            std::future::pending().await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-r46-3: a source that wedges owing bytes — asked for its files,
    /// it never begins a record — while its control stream stays open.
    /// The destination's receive workers give their sockets up at the
    /// stall limit, and the session ends with that failure (structured:
    /// the stall's `TimedOut`) instead of waiting on the control stream
    /// for a frame that never comes — under either initiator; the source
    /// is told, and every receive task has stopped. Without the fix the
    /// session hung (bounded here by `run_short_stall_session`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_source_that_wedges_owing_bytes_fails_the_session_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            for index in 0..3 {
                std::fs::write(src_root.join(format!("w{index}.txt")), format!("{index}")).unwrap();
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let source = Arc::new(WedgedPayloadSource {
                inner: FsTransferSource::new(src_root),
            });
            let (source_result, destination_result, events) =
                run_short_stall_session(open, source, dst_root, None, None).await;
            let destination = destination_result.expect_err(&format!(
                "a wedged source cannot complete the session under {initiator_role:?}"
            ));
            let fault = destination
                .downcast_ref::<SessionFault>()
                .unwrap_or_else(|| panic!("an unstructured failure: {destination:#}"));
            assert_eq!(
                fault.io_kind,
                Some(std::io::ErrorKind::TimedOut),
                "the destination ends with its receive worker's stall under \
                 {initiator_role:?}: {destination:#}"
            );
            let source = source_result.expect_err("the wedged source does not succeed");
            let told = source
                .downcast_ref::<SessionFault>()
                .unwrap_or_else(|| panic!("an unstructured failure: {source:#}"));
            assert!(
                told.peer_notified && told.code == fault.code,
                "the source ends with the destination's fault under {initiator_role:?}: \
                 {source:#}"
            );
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    /// A source whose own send worker fails: every payload's preparation
    /// is refused, as a source that cannot read what it was asked for.
    struct PipelineFaultSource {
        inner: FsTransferSource,
    }

    #[async_trait::async_trait]
    impl TransferSource for PipelineFaultSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            Err(eyre::eyre!("injected send worker fault"))
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-r46-3: the destination now notices the socket a failing source
    /// worker gave up while the control stream is open, and waits for the
    /// source's reason; the source, whose break is its own, must not wait
    /// for the destination in turn. Both ends end with the source's cause,
    /// promptly — under either initiator. With the destination's wake and
    /// the source waiting on every break, both ended with the destination's
    /// symptom (`early eof`); before the wake, with the cause, a stall
    /// limit later.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_source_whose_own_send_worker_fails_is_named_at_both_ends_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            for index in 0..3 {
                std::fs::write(src_root.join(format!("p{index}.txt")), format!("{index}")).unwrap();
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let started = std::time::Instant::now();
            let (source_result, destination_result, events) = run_short_stall_session(
                open,
                Arc::new(PipelineFaultSource {
                    inner: FsTransferSource::new(src_root),
                }),
                dst_root,
                None,
                None,
            )
            .await;
            for (end, result) in [
                ("source", source_result.err()),
                ("destination", destination_result.err()),
            ] {
                let error = result
                    .unwrap_or_else(|| panic!("the {end} cannot succeed under {initiator_role:?}"));
                let fault = error
                    .downcast_ref::<SessionFault>()
                    .unwrap_or_else(|| panic!("an unstructured failure: {error:#}"));
                assert_eq!(
                    fault.code,
                    session_error::Code::DataPlaneFailed,
                    "the {end} ends with the source's cause under {initiator_role:?}: {error:#}"
                );
                assert!(
                    format!("{error:#}").contains("injected send worker fault"),
                    "the {end} names the source's cause under {initiator_role:?}: {error:#}"
                );
            }
            assert!(
                started.elapsed() < SHORT_STALL_LIMIT * 10,
                "no end waited out a window: {:?}",
                started.elapsed()
            );
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    /// A source whose walk pauses (as [`PausingScanSource`]) and whose
    /// own send worker fails on the first payload it is asked for.
    struct PausingFaultSource {
        walk: PausingScanSource,
    }

    #[async_trait::async_trait]
    impl TransferSource for PausingFaultSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.walk.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            Err(eyre::eyre!("injected send worker fault"))
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.walk.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.walk.root()
        }
    }

    /// cr-r46-3, the source's side: needs answered while the walk goes on
    /// (an ordinary copy over TCP), the source's send worker fails, and the
    /// walk then pauses for three stall limits. The source ends the session
    /// with its own cause at once instead of walking on until the next need
    /// or the walk's end; the destination, which noticed the socket given up
    /// and waits for the source's reason, ends with it too — under either
    /// initiator. Without the source's wake its walk went on, the
    /// destination's wait ran out, and both ended with the destination's
    /// symptom (`early eof`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_send_worker_that_fails_during_the_walk_is_named_at_both_ends_in_both_layouts() {
        const FILES: u64 = DEST_DIFF_CHUNK as u64 + 2;
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            for index in 0..FILES {
                std::fs::write(
                    src_root.join(format!("f{index:03}.txt")),
                    format!("{index}"),
                )
                .unwrap();
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let source = Arc::new(PausingFaultSource {
                walk: PausingScanSource {
                    inner: FsTransferSource::new(src_root),
                    // The destination grants a chunk of this many entries
                    // while the walk is paused after it.
                    after: DEST_DIFF_CHUNK as u64,
                    pause: SHORT_STALL_LIMIT * 3,
                },
            });
            let started = std::time::Instant::now();
            let (source_result, destination_result, events) =
                run_short_stall_session(open, source, dst_root, None, None).await;
            for (end, result) in [
                ("source", source_result.err()),
                ("destination", destination_result.err()),
            ] {
                let error = result
                    .unwrap_or_else(|| panic!("the {end} cannot succeed under {initiator_role:?}"));
                assert!(
                    format!("{error:#}").contains("injected send worker fault"),
                    "the {end} names the source's cause under {initiator_role:?}: {error:#}"
                );
            }
            assert!(
                started.elapsed() < SHORT_STALL_LIMIT * 3,
                "the source did not walk on: {:?}",
                started.elapsed()
            );
            assert_destination_receive_tasks_stopped(&events);
        }
    }

    // ----- cr-r49-3: a failed worker ends every wait the session makes. Each
    // guard holds one end in a wait the old code made without watching its
    // workers, and fails by its own bound (`within`) without the fix. -----

    /// The destination's checks of one guard's ending: it ends with its
    /// receive worker's stall (structured: `TimedOut`), the source is told,
    /// and every receive task has stopped.
    fn assert_ended_by_the_receive_stall(
        source_result: Result<TransferSummary>,
        destination_result: Result<DestinationOutcome>,
        events: &[crate::remote::transfer::session_phase::SessionPhaseEvent],
        initiator_role: TransferRole,
    ) {
        let destination = destination_result.expect_err(&format!(
            "a wedged source cannot complete the session under {initiator_role:?}"
        ));
        let fault = destination
            .downcast_ref::<SessionFault>()
            .unwrap_or_else(|| panic!("an unstructured failure: {destination:#}"));
        assert_eq!(
            fault.io_kind,
            Some(std::io::ErrorKind::TimedOut),
            "the destination ends with its receive worker's stall under \
             {initiator_role:?}: {destination:#}"
        );
        let source = source_result.expect_err("the wedged source does not succeed");
        let told = source
            .downcast_ref::<SessionFault>()
            .unwrap_or_else(|| panic!("an unstructured failure: {source:#}"));
        assert!(
            told.peer_notified && told.code == fault.code,
            "the source ends with the destination's fault under {initiator_role:?}: {source:#}"
        );
        assert_destination_receive_tasks_stopped(events);
    }

    /// `files` small files at a fresh source, an empty destination.
    fn small_tree(files: usize) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).unwrap();
        std::fs::create_dir_all(&dst_root).unwrap();
        for index in 0..files {
            std::fs::write(
                src_root.join(format!("a{index:03}.txt")),
                format!("{index}"),
            )
            .unwrap();
        }
        (tmp, src_root, dst_root)
    }

    fn tcp_open(initiator_role: TransferRole, compare_mode: ComparisonMode) -> SessionOpen {
        SessionOpen {
            initiator_role: initiator_role as i32,
            compare_mode: compare_mode as i32,
            in_stream_bytes: false,
            ..Default::default()
        }
    }

    /// cr-r49-3, the reviewer's case: the destination's `NeedComplete`
    /// send is held — a source that has stopped reading its control lane —
    /// while the source, asked for its files, wedges owing them. The
    /// receive workers give their sockets up at the stall limit, and the
    /// session ends with that stall although the destination is still in
    /// its send — under either initiator. Without the fix it waited in the
    /// send for ever (bounded here by `within`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_need_complete_send_does_not_outlast_a_receive_stall_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let (_tmp, src_root, dst_root) = small_tree(3);
            let held = Arc::new(tokio::sync::Notify::new());
            let (source_result, destination_result, events) = run_stall_session(
                tcp_open(initiator_role, ComparisonMode::SizeMtime),
                Arc::new(WedgedPayloadSource {
                    inner: FsTransferSource::new(src_root),
                }),
                dst_root,
                StallSessionHooks {
                    destination_tx: Some(HoldFrameTx::wrap(
                        |frame| matches!(frame, Some(Frame::NeedComplete(_))),
                        0,
                        &held,
                    )),
                    within: Some(SHORT_STALL_LIMIT * 10),
                    ..Default::default()
                },
            )
            .await;
            tokio::time::timeout(std::time::Duration::from_secs(1), held.notified())
                .await
                .expect("the destination's NeedComplete send was held");
            assert_ended_by_the_receive_stall(
                source_result,
                destination_result,
                &events,
                initiator_role,
            );
        }
    }

    /// cr-r49-3: a send blocked because the source stopped reading —
    /// the destination's last `NeedBatch`, held — after an earlier batch
    /// asked for bytes a wedged source never begins. The session ends with
    /// the receive workers' stall although the destination is still in the
    /// send — under either initiator. Without the fix it waited in the
    /// send for ever (bounded by `within`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_need_batch_send_does_not_outlast_a_receive_stall_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let (_tmp, src_root, dst_root) = small_tree(DEST_DIFF_CHUNK + 1);
            let held = Arc::new(tokio::sync::Notify::new());
            let (source_result, destination_result, events) = run_stall_session(
                tcp_open(initiator_role, ComparisonMode::SizeMtime),
                Arc::new(WedgedPayloadSource {
                    inner: FsTransferSource::new(src_root),
                }),
                dst_root,
                StallSessionHooks {
                    // The first chunk's batch leaves; the manifest's last
                    // chunk's is held.
                    destination_tx: Some(HoldFrameTx::wrap(
                        |frame| matches!(frame, Some(Frame::NeedBatch(_))),
                        1,
                        &held,
                    )),
                    within: Some(SHORT_STALL_LIMIT * 10),
                    ..Default::default()
                },
            )
            .await;
            tokio::time::timeout(std::time::Duration::from_secs(1), held.notified())
                .await
                .expect("the destination's last NeedBatch send was held");
            assert_ended_by_the_receive_stall(
                source_result,
                destination_result,
                &events,
                initiator_role,
            );
        }
    }

    /// A source whose walk gives its entries in name order — so a test
    /// knows which chunk of the destination's diff each falls in — and
    /// whose every payload's preparation waits for ever, as a read from a
    /// hung disk would (its files can still be opened, for the checksums
    /// its walk takes under `--checksum`).
    struct OrderedWedgedSource {
        inner: FsTransferSource,
    }

    #[async_trait::async_trait]
    impl TransferSource for OrderedWedgedSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut walked, mut walk) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(16);
            let task = tokio::spawn(async move {
                let mut headers = Vec::new();
                while let Some(header) = walked.recv().await {
                    headers.push(header);
                }
                walk.finish().await?;
                headers.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
                let sent = headers.len() as u64;
                for header in headers {
                    if tx.send(header).await.is_err() {
                        break;
                    }
                }
                Ok(sent)
            });
            (rx, SourceScan::new(task))
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            std::future::pending().await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-r49-3: a long step of the destination's own — its diff hashing a
    /// file of the manifest's last chunk under `--checksum` — after an
    /// earlier chunk asked for bytes a wedged source never begins. The
    /// session ends with the receive workers' stall, and the hash is cut
    /// short — under either initiator. Without the fix it waited for the
    /// hash (thirty seconds here; bounded by `within`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_long_diff_hash_does_not_outlast_a_receive_stall_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            // The first chunk: files the destination lacks, asked for while
            // the walk goes on. The last: one file it holds alike, hashed.
            let (_tmp, src_root, dst_root) = small_tree(DEST_DIFF_CHUNK);
            std::fs::write(src_root.join("b-hashed.bin"), b"alike").unwrap();
            let hashed = dst_root.join("b-hashed.bin");
            std::fs::write(&hashed, b"alike").unwrap();
            let cut_short = Arc::new(AtomicBool::new(false));
            let saw = Arc::clone(&cut_short);
            DIFF_HASH_HOOKS.lock().unwrap().push((
                hashed.clone(),
                Arc::new(move |_path: &Path, abort: &AtomicBool| {
                    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while std::time::Instant::now() < until {
                        if abort.load(Ordering::Acquire) {
                            saw.store(true, Ordering::Release);
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }),
            ));
            let (source_result, destination_result, events) = run_stall_session(
                tcp_open(initiator_role, ComparisonMode::Checksum),
                Arc::new(OrderedWedgedSource {
                    inner: FsTransferSource::new(src_root),
                }),
                dst_root,
                StallSessionHooks {
                    within: Some(SHORT_STALL_LIMIT * 10),
                    ..Default::default()
                },
            )
            .await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !cut_short.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            DIFF_HASH_HOOKS
                .lock()
                .unwrap()
                .retain(|(at, _)| at != &hashed);
            assert!(
                cut_short.load(Ordering::Acquire),
                "the hash under way was cut short under {initiator_role:?}"
            );
            assert_ended_by_the_receive_stall(
                source_result,
                destination_result,
                &events,
                initiator_role,
            );
        }
    }

    /// A source whose walk holds after `after` entries until `walk` is
    /// released, and whose every payload's preparation waits for a permit
    /// of `prepare` and then fails — a source that cannot read what it was
    /// asked for.
    struct HeldWalkFaultSource {
        inner: FsTransferSource,
        after: u64,
        walk: Arc<DialTerminalTestGate>,
        prepare: Arc<PayloadGate>,
    }

    #[async_trait::async_trait]
    impl TransferSource for HeldWalkFaultSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            let (mut walked, mut walk) = self.inner.scan(filter, unreadable_paths);
            let (tx, rx) = mpsc::channel(16);
            let after = self.after;
            let gate = Arc::clone(&self.walk);
            let task = tokio::spawn(async move {
                let mut sent = 0u64;
                while let Some(header) = walked.recv().await {
                    if tx.send(header).await.is_err() {
                        break;
                    }
                    sent += 1;
                    if sent == after {
                        gate.hold().await;
                    }
                }
                drop(walked);
                walk.finish().await?;
                Ok(sent)
            });
            (rx, SourceScan::new(task))
        }

        async fn prepare_payload(&self, _payload: TransferPayload) -> Result<PreparedPayload> {
            self.prepare.entered.fetch_add(1, Ordering::SeqCst);
            self.prepare.changed.notify_waiters();
            self.prepare
                .permits
                .acquire()
                .await
                .map_err(|_| eyre::eyre!("payload test gate closed"))?
                .forget();
            Err(eyre::eyre!("injected send worker fault"))
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// Both ends of one guard end with the source's own cause.
    fn assert_both_ends_name_the_source_worker(
        source_result: Result<TransferSummary>,
        destination_result: Result<DestinationOutcome>,
        initiator_role: TransferRole,
    ) {
        for (end, result) in [
            ("source", source_result.err()),
            ("destination", destination_result.err()),
        ] {
            let error = result
                .unwrap_or_else(|| panic!("the {end} cannot succeed under {initiator_role:?}"));
            let fault = error
                .downcast_ref::<SessionFault>()
                .unwrap_or_else(|| panic!("an unstructured failure: {error:#}"));
            assert_eq!(
                fault.code,
                session_error::Code::DataPlaneFailed,
                "the {end} ends with the source's cause under {initiator_role:?}: {error:#}"
            );
            assert!(
                format!("{error:#}").contains("injected send worker fault"),
                "the {end} names the source's cause under {initiator_role:?}: {error:#}"
            );
        }
    }

    /// cr-r49-3, the source's side: a control send the destination is not
    /// reading — the next manifest entry, held — while needs answered
    /// during the walk are being prepared; the source's send worker then
    /// fails. The source ends at once with its own cause though it is still
    /// in the send, and the destination, which noticed the socket given up
    /// and waits for the source's reason, ends with it too — under either
    /// initiator. Without the fix the source waited in the send for ever
    /// (bounded by `within`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_manifest_send_does_not_outlast_a_send_worker_failure_in_both_layouts() {
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let (_tmp, src_root, dst_root) = small_tree(DEST_DIFF_CHUNK + 2);
            let walk = DialTerminalTestGate::new();
            let prepare = PayloadGate::new();
            let held = Arc::new(tokio::sync::Notify::new());
            let session = tokio::spawn(run_stall_session(
                tcp_open(initiator_role, ComparisonMode::SizeMtime),
                Arc::new(HeldWalkFaultSource {
                    inner: FsTransferSource::new(src_root),
                    after: DEST_DIFF_CHUNK as u64,
                    walk: Arc::clone(&walk),
                    prepare: Arc::clone(&prepare),
                }),
                dst_root,
                StallSessionHooks {
                    // The first chunk's entries leave; the next is held.
                    source_tx: Some(HoldFrameTx::wrap(
                        |frame| matches!(frame, Some(Frame::ManifestEntry(_))),
                        DEST_DIFF_CHUNK,
                        &held,
                    )),
                    within: Some(SHORT_STALL_LIMIT * 10),
                    ..Default::default()
                },
            ));
            // The first chunk is asked for while the walk holds; a send
            // worker takes its first payload.
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                prepare.wait_for_entered(1),
            )
            .await
            .expect("a send worker is preparing a payload");
            walk.release();
            tokio::time::timeout(std::time::Duration::from_secs(10), held.notified())
                .await
                .expect("the source's next manifest entry is held");
            let failed_at = std::time::Instant::now();
            prepare.release(1024);
            let (source_result, destination_result, _events) =
                session.await.expect("session task panicked");
            assert!(
                failed_at.elapsed() < SHORT_STALL_LIMIT * 5,
                "the source did not wait in its send: {:?}",
                failed_at.elapsed()
            );
            assert_both_ends_name_the_source_worker(
                source_result,
                destination_result,
                initiator_role,
            );
        }
    }

    /// A source whose payloads are held in preparation by `gate` (as
    /// [`GatedTransferSource`]), and whose `late` file's preparation waits
    /// for `late` and then fails.
    struct LateFaultSource {
        inner: FsTransferSource,
        gate: Arc<PayloadGate>,
        late: Arc<PayloadGate>,
        late_name: &'static str,
    }

    #[async_trait::async_trait]
    impl TransferSource for LateFaultSource {
        fn scan(
            &self,
            filter: Option<crate::fs_enum::FileFilter>,
            unreadable_paths: Arc<StdMutex<Vec<crate::remote::transfer::source::Unreadable>>>,
        ) -> (mpsc::Receiver<FileHeader>, SourceScan) {
            self.inner.scan(filter, unreadable_paths)
        }

        async fn prepare_payload(&self, payload: TransferPayload) -> Result<PreparedPayload> {
            self.gate.entered.fetch_add(1, Ordering::SeqCst);
            self.gate.changed.notify_waiters();
            let late = matches!(
                &payload,
                TransferPayload::File(header) if header.relative_path == self.late_name
            );
            if late {
                self.late.entered.fetch_add(1, Ordering::SeqCst);
                self.late.changed.notify_waiters();
                self.late
                    .permits
                    .acquire()
                    .await
                    .map_err(|_| eyre::eyre!("late test gate closed"))?
                    .forget();
                return Err(eyre::eyre!("injected send worker fault"));
            }
            self.gate
                .permits
                .acquire()
                .await
                .map_err(|_| eyre::eyre!("payload test gate closed"))?
                .forget();
            self.inner.prepare_payload(payload).await
        }

        async fn open_file(&self, header: &FileHeader) -> Result<OpenedSourceFile> {
            self.inner.open_file(header).await
        }

        fn root(&self) -> &Path {
            self.inner.root()
        }
    }

    /// cr-r49-3, the reviewer's other case: the payload queue is sealed
    /// with a resize's acknowledgement pending (the destination's, held)
    /// when a send worker fails. The source ends at once with its own
    /// cause instead of waiting for the acknowledgement, and the
    /// destination, which noticed the socket given up and waits for the
    /// source's reason, ends with it too. Without the fix the source
    /// waited until the destination gave up waiting for that reason — a
    /// stall limit, thirty seconds here (bounded by the guard's own limit).
    async fn run_resize_pending_when_a_send_worker_fails(initiator_role: TransferRole) {
        const LATE: &str = "payload-15.bin";
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(&src_root).expect("source dir");
        std::fs::create_dir_all(&dst_root).expect("destination dir");
        let content = vec![0x6b; 129 * 1024];
        for index in 0..16 {
            std::fs::write(src_root.join(format!("payload-{index:02}.bin")), &content)
                .expect("write fixture");
        }
        let open = tcp_open(initiator_role, ComparisonMode::SizeMtime);
        let (source_endpoint, dest_endpoint, source_host, dest_host) = match initiator_role {
            TransferRole::Source => (
                SessionEndpoint::initiator(open),
                SessionEndpoint::Responder,
                Some("127.0.0.1".to_string()),
                None,
            ),
            TransferRole::Destination => (
                SessionEndpoint::Responder,
                SessionEndpoint::initiator(open),
                None,
                Some("127.0.0.1".to_string()),
            ),
            TransferRole::Unspecified => unreachable!(),
        };
        let events: Arc<StdMutex<Vec<crate::remote::transfer::session_phase::SessionPhaseEvent>>> =
            Arc::default();
        let captured_events = Arc::clone(&events);
        let phase_trace = SessionPhaseTrace::capture("resize-pending-fault", move |event| {
            captured_events.lock().unwrap().push(event);
        });
        let (sample_tx, sample_rx) = mpsc::unbounded_channel();
        let payload_gate = PayloadGate::new();
        let late = PayloadGate::new();
        let source: Arc<dyn TransferSource> = Arc::new(LateFaultSource {
            inner: FsTransferSource::new(src_root),
            gate: Arc::clone(&payload_gate),
            late: Arc::clone(&late),
            late_name: LATE,
        });
        let source_cfg = SourceSessionConfig {
            hello: HelloConfig::default(),
            endpoint: source_endpoint,
            plan_options: PlanOptions::default(),
            data_plane_host: source_host,
            instruments: SourceInstruments {
                session_phase_trace: phase_trace.clone(),
                dial_test_samples: Some(Arc::new(StdMutex::new(Some(sample_rx)))),
                ..Default::default()
            },
        };
        let dest_cfg = DestinationSessionConfig {
            hello: HelloConfig::default(),
            endpoint: dest_endpoint,
            data_plane_host: dest_host,
            receiver_capacity: Some(constrained_profile(17)),
            instruments: DestinationInstruments {
                session_phase_trace: phase_trace,
                ..Default::default()
            },
            local_apply: None,
        };
        // The acknowledgement is held for good: the resize stays pending.
        let ack_gate = ResizeAckGate::new();
        let (source_transport, destination_transport) = loopback_pair();
        let (destination_tx, destination_rx) = destination_transport.split();
        let destination_transport = FrameTransport::new(
            Box::new(ResizeAckGateTx {
                inner: destination_tx,
                gate: Arc::clone(&ack_gate),
            }),
            destination_rx,
        )
        .with_local_addr(loopback());
        let session = tokio::spawn(async move {
            tokio::join!(
                run_source(source_cfg, source_transport, source),
                run_destination(
                    dest_cfg,
                    destination_transport,
                    DestinationTarget::Fixed(dst_root)
                ),
            )
        });

        payload_gate.wait_for_entered(4).await;
        for _ in 0..3 {
            let observed = submit_dial_sample(&sample_tx, 1024, 0.0).await;
            assert_eq!(observed.proposal, None);
        }
        let (reply, _pending_reply) = tokio::sync::oneshot::channel();
        sample_tx
            .send(DialTestSample {
                delta_bytes: 1024,
                blocked_ratio: 0.0,
                reply,
            })
            .expect("test tuner remains alive");
        ack_gate.wait_until_entered().await;
        payload_gate.release(64);
        wait_for_captured_phase(&events, SessionPhaseRole::Source, "membership_sealed").await;
        tokio::time::timeout(std::time::Duration::from_secs(10), late.wait_for_entered(1))
            .await
            .expect("the late payload is being prepared");
        let failed_at = std::time::Instant::now();
        late.release(1);

        let (source_result, destination_result) =
            tokio::time::timeout(SHORT_STALL_LIMIT * 10, session)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "session timed out under {initiator_role:?}: the source waited for the \
                         resize's acknowledgement after its send worker failed"
                    )
                })
                .expect("resize-pending session task panicked");
        assert!(
            failed_at.elapsed() < SHORT_STALL_LIMIT * 5,
            "the source did not wait for the acknowledgement: {:?}",
            failed_at.elapsed()
        );
        assert_both_ends_name_the_source_worker(source_result, destination_result, initiator_role);
        drop(sample_tx);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_send_worker_that_fails_while_a_resize_settles_ends_the_session_in_both_layouts() {
        for role in [TransferRole::Source, TransferRole::Destination] {
            run_resize_pending_when_a_send_worker_fails(role).await;
        }
    }

    /// cr-r46-2, end to end (the reviewer's reproduction): the
    /// destination's first `NeedBatch` leaves three stall limits after its
    /// needs were granted. They are not owed before the request has gone
    /// out, so no receive worker gives its socket up while it waits, and
    /// every file lands — under either initiator. Without the fix the
    /// needs were owed from their grant and the source, asked at last,
    /// wrote into a closed socket (`Broken pipe`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_need_is_not_owed_before_its_request_has_gone_out_in_both_layouts() {
        const FILES: usize = 3;
        for initiator_role in [TransferRole::Source, TransferRole::Destination] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src_root = tmp.path().join("src");
            let dst_root = tmp.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            for index in 0..FILES {
                std::fs::write(src_root.join(format!("n{index}.txt")), format!("{index}")).unwrap();
            }
            let open = SessionOpen {
                initiator_role: initiator_role as i32,
                compare_mode: ComparisonMode::SizeMtime as i32,
                in_stream_bytes: false,
                ..Default::default()
            };
            let (source_result, destination_result, events) = run_short_stall_session(
                open,
                Arc::new(FsTransferSource::new(src_root)),
                dst_root.clone(),
                None,
                Some(SHORT_STALL_LIMIT * 3),
            )
            .await;
            let source_summary = source_result
                .unwrap_or_else(|e| panic!("source failed under {initiator_role:?}: {e:#}"));
            let destination = destination_result
                .unwrap_or_else(|e| panic!("destination failed under {initiator_role:?}: {e:#}"));
            assert_eq!(source_summary, destination.summary);
            assert_eq!(source_summary.files_transferred, FILES as u64);
            assert_eq!(source_summary.files_failed, 0);
            for index in 0..FILES {
                assert_eq!(
                    std::fs::read_to_string(dst_root.join(format!("n{index}.txt"))).unwrap(),
                    format!("{index}")
                );
            }
            assert_destination_receive_tasks_stopped(&events);
        }
    }
}

#[cfg(test)]
mod own_incomplete_copy_tests {
    use super::*;

    fn header(name: &str, size: u64) -> FileHeader {
        FileHeader {
            relative_path: name.into(),
            size,
            mtime_seconds: 1_700_000_000,
            permissions: 0,
            checksum: Vec::new(),
            windows_metadata: None,
            raw_relative_path: None,
            kind: Default::default(),
            link: None,
        }
    }

    fn repair(left_listed: bool) -> AttributeRepair {
        AttributeRepair {
            enabled: true,
            repaired: AtomicU64::new(0),
            left_listed,
            kept: std::sync::Mutex::new(Vec::new()),
            uncompared: std::sync::Mutex::new(Vec::new()),
            phase_probe: LocalPhaseProbe::disabled(),
            claims: Arc::default(),
            clashes: std::sync::Mutex::new(Vec::new()),
            link_clashes: std::sync::Mutex::new(Vec::new()),
            retry_places: None,
            refused: std::sync::Mutex::new(Vec::new()),
            folds: None,
            containment: Default::default(),
        }
    }

    /// cr-ecm13-1: under `ignore_existing`, at a path where the run left
    /// its own incomplete copy, NOTHING that stands there is written over
    /// — not a copy one byte longer than the source, not one of the
    /// source's own length and time, not one carrying the time cr-ecm12-2
    /// stamped such copies with. Each is kept and reported. A path with
    /// nothing there is copied to. Any other list keeps a file and says
    /// nothing; and without the option the list is not asked.
    #[test]
    fn nothing_is_written_over_where_an_incomplete_copy_was_left() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name: &str, body: &[u8], seconds: i64| {
            std::fs::write(tmp.path().join(name), body).unwrap();
            std::fs::set_times(
                tmp.path().join(name),
                std::fs::FileTimes::new()
                    .set_modified(crate::wire_metadata::system_time_of(seconds)),
            )
            .unwrap();
        };
        at("longer.bin", b"parti\0", 1_600_000_000);
        at("same.bin", b"whole", 1_700_000_000);
        at("stamped.bin", b"parti\0", 487_368_674);
        at("theirs.bin", b"someone's", 1_650_000_000);
        let existing = ["longer.bin", "same.bin", "stamped.bin", "theirs.bin"];

        let ignoring = CompareOptions {
            ignore_existing: true,
            ..CompareOptions::default()
        };
        let verdict = |name: &str, opts: &CompareOptions, repair: &AttributeRepair| {
            destination_needs(
                &header(name, 5),
                tmp.path(),
                None,
                opts,
                &AtomicBool::new(false),
                repair,
                &dir_stat::DirStatCache::default(),
            )
            .unwrap()
        };
        let kept = |repair: &AttributeRepair| -> Vec<String> {
            let mut kept: Vec<String> = repair
                .kept
                .lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            kept.sort();
            kept
        };

        let listed = repair(true);
        for name in existing {
            assert_eq!(
                verdict(name, &ignoring, &listed),
                NeedVerdict::Skip,
                "{name}"
            );
        }
        assert_eq!(kept(&listed), existing);
        assert!(matches!(
            verdict("gone.bin", &ignoring, &listed),
            NeedVerdict::Transfer { .. }
        ));
        assert_eq!(
            kept(&listed),
            existing,
            "a path with nothing there is no failure"
        );

        // Any other list: the option keeps every file, and says nothing.
        let unlisted = repair(false);
        for name in existing {
            assert_eq!(
                verdict(name, &ignoring, &unlisted),
                NeedVerdict::Skip,
                "{name}"
            );
        }
        assert!(kept(&unlisted).is_empty());

        // Without the option nothing is kept for being there, and the
        // list is not asked.
        let comparing = CompareOptions::default();
        let asked = repair(true);
        assert!(matches!(
            verdict("theirs.bin", &comparing, &asked),
            NeedVerdict::Transfer { .. }
        ));
        assert!(kept(&asked).is_empty());
    }

    /// cr-ecm14-2: a link standing at a path is something that exists,
    /// whatever it points to. Under `ignore_existing` a link to nothing,
    /// to a directory and to a file are each kept — the reviewer's case
    /// is the first: looked through, it read as an empty place and was
    /// written through. Where the run left its own incomplete copy the
    /// link is reported as well. Without the option nothing changes.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_path_is_kept_like_a_file_whatever_it_points_to() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        std::fs::write(tmp.path().join("file"), b"whole").unwrap();
        for (name, to) in [
            ("dangling", "nowhere"),
            ("to_dir", "dir"),
            ("to_file", "file"),
        ] {
            std::os::unix::fs::symlink(to, tmp.path().join(name)).unwrap();
        }
        let links = ["dangling", "to_dir", "to_file"];
        let ignoring = CompareOptions {
            ignore_existing: true,
            ..CompareOptions::default()
        };
        let verdict = |name: &str, opts: &CompareOptions, repair: &AttributeRepair| {
            destination_needs(
                &header(name, 5),
                tmp.path(),
                None,
                opts,
                &AtomicBool::new(false),
                repair,
                &dir_stat::DirStatCache::default(),
            )
            .unwrap()
        };
        let kept = |repair: &AttributeRepair| -> Vec<String> {
            let mut kept: Vec<String> = repair
                .kept
                .lock()
                .unwrap()
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            kept.sort();
            kept
        };
        // A plain run that keeps what exists: kept, and nothing said.
        let unlisted = repair(false);
        for name in links {
            assert_eq!(
                verdict(name, &ignoring, &unlisted),
                NeedVerdict::Skip,
                "{name}"
            );
        }
        assert!(kept(&unlisted).is_empty());
        // The retry of the run's own incomplete copies: kept, and told.
        let listed = repair(true);
        for name in links {
            assert_eq!(
                verdict(name, &ignoring, &listed),
                NeedVerdict::Skip,
                "{name}"
            );
        }
        assert_eq!(kept(&listed), links);
        // Nothing there at all is still an empty place.
        assert!(matches!(
            verdict("absent", &ignoring, &listed),
            NeedVerdict::Transfer { .. }
        ));
        // Without the option the link is not asked about.
        let comparing = CompareOptions::default();
        let asked = repair(true);
        assert!(matches!(
            verdict("dangling", &comparing, &asked),
            NeedVerdict::Transfer { .. }
        ));
        assert!(kept(&asked).is_empty());
        assert!(!tmp.path().join("nowhere").exists());
    }

    /// cr-uv5-2: a move's account holds each file on the manifest AS THE
    /// WALK SAW IT — the look the manifest's size and time came from,
    /// before a byte of the file was read or hashed. Whatever is done to a
    /// file after that look, it is no longer the file the account holds:
    /// rewritten with as many bytes and its time put back (which a second
    /// look, at the manifest's end, took for the file that was sent — the
    /// reviewer's case), grown, given another time, gone, a link or
    /// another file put in its place. A file the walk saw and the
    /// manifest does not list is not in the account; a name that is not
    /// text is held by its bytes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_moves_account_holds_each_file_as_the_walk_saw_it() {
        use crate::moved::Version;
        use crate::remote::transfer::source::FsTransferSource;
        use std::os::unix::ffi::OsStrExt as _;

        /// What a walk of `root` puts on a manifest — all but `unlisted`,
        /// as a filter would leave one out — and what it saw.
        async fn walked(root: &Path) -> (Arc<crate::moved::Sightings>, Vec<u128>) {
            let source = FsTransferSource::new(root.to_path_buf());
            let (mut headers, mut scan) = source.scan_seeing(None, Arc::default(), true);
            let sightings = scan
                .sightings()
                .expect("a walk of a disk records what it sees");
            let mut listed = Vec::new();
            while let Some(header) = headers.recv().await {
                if header.relative_path != "unlisted" {
                    listed.push(crate::moved::name_key(own_name(&header)));
                }
            }
            scan.finish().await.expect("the walk");
            (sightings, listed)
        }
        let held_of = |account: crate::moved::Account| {
            let ticket = crate::moved::keep(account);
            crate::moved::confirm(&ticket, &[]);
            crate::moved::held(&[ticket])
                .expect("kept")
                .pop()
                .expect("one")
        };
        let now = |at: &Path| Version::of(&std::fs::symlink_metadata(at).unwrap());

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("src");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let raw_name = std::ffi::OsStr::from_bytes(b"bad\xff.bin");
        for name in [
            "same",
            "rewritten",
            "grown",
            "touched",
            "gone",
            "linked",
            "replaced",
            "sub/deep",
            "unlisted",
        ] {
            std::fs::write(root.join(name), b"1234").unwrap();
        }
        // ci-macos-eilseq: a name that is not text only where the filesystem
        // takes one — APFS refuses it (`Illegal byte sequence`).
        let raw = crate::raw_name::destination_can_store_raw_names();
        if raw {
            std::fs::write(root.join(raw_name), b"1234").unwrap();
        }
        let (sightings, listed) = walked(&root).await;
        // TREE_FIDELITY slice 3: and the manifest's two directories, `sub`
        // and the source's own root.
        assert_eq!(listed.len(), if raw { 11 } else { 10 });

        // Since the walk read them — and more than a tick of any system's
        // clock later, so that the time a file was last changed moves
        // wherever that time is kept coarsely.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let written = |name: &str| {
            std::fs::metadata(root.join(name))
                .unwrap()
                .modified()
                .unwrap()
        };
        let was = written("rewritten");
        std::fs::write(root.join("rewritten"), b"4321").unwrap();
        std::fs::set_times(
            root.join("rewritten"),
            std::fs::FileTimes::new().set_modified(was),
        )
        .unwrap();
        std::fs::write(root.join("grown"), b"12345").unwrap();
        std::fs::set_times(
            root.join("touched"),
            std::fs::FileTimes::new()
                .set_modified(crate::wire_metadata::system_time_of(1_000_000_000)),
        )
        .unwrap();
        std::fs::remove_file(root.join("gone")).unwrap();
        std::fs::remove_file(root.join("linked")).unwrap();
        std::os::unix::fs::symlink("same", root.join("linked")).unwrap();
        let was = written("replaced");
        std::fs::write(root.join("another"), b"1234").unwrap();
        std::fs::set_times(
            root.join("another"),
            std::fs::FileTimes::new().set_modified(was),
        )
        .unwrap();
        std::fs::rename(root.join("another"), root.join("replaced")).unwrap();

        let account = sightings.account(&root, &listed);
        assert_eq!(
            account.len(),
            if raw { 9 } else { 8 },
            "each file on the manifest, as seen"
        );
        let account = held_of(account);
        assert!(account.is_of(&root));
        assert!(account.holds(b"same", &now(&root.join("same"))));
        assert!(account.holds(b"sub/deep", &now(&root.join("sub/deep"))));
        if raw {
            assert!(account.holds(b"bad\xff.bin", &now(&root.join(raw_name))));
            assert!(!account.holds("bad\u{fffd}.bin".as_bytes(), &now(&root.join(raw_name))));
        }
        for changed in [
            "rewritten",
            "grown",
            "touched",
            "linked",
            "replaced",
            "unlisted",
        ] {
            assert!(
                !account.holds(changed.as_bytes(), &now(&root.join(changed))),
                "{changed}"
            );
        }

        // A source that is itself the file is held under no name.
        let one = tmp.path().join("one.txt");
        std::fs::write(&one, b"x").unwrap();
        let (sightings, listed) = walked(&one).await;
        let sole = sightings.account(&one, &listed);
        assert_eq!(sole.len(), 1);
        assert!(held_of(sole).holds(b"", &now(&one)));
    }

    /// cr-uv7-1: a move's walk reads what a file with several names holds,
    /// under each of its names, and nothing of a file with one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_moves_walk_reads_a_file_with_several_names() {
        use crate::remote::transfer::source::FsTransferSource;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a"), b"one file").unwrap();
        std::fs::hard_link(root.join("a"), root.join("b")).unwrap();
        std::fs::write(root.join("alone"), b"another").unwrap();
        let content = *blake3::hash(b"one file").as_bytes();
        let alone = *blake3::hash(b"another").as_bytes();
        let source = FsTransferSource::new(root.clone());
        let (mut headers, mut scan) = source.scan_seeing(None, Arc::default(), true);
        let mut listed = Vec::new();
        while let Some(header) = headers.recv().await {
            listed.push(crate::moved::name_key(own_name(&header)));
        }
        scan.finish().await.expect("the walk");
        let account = scan.sightings().expect("recorded").account(&root, &listed);
        let ticket = crate::moved::keep(account);
        crate::moved::confirm(&ticket, &[]);
        let account = crate::moved::held(&[ticket])
            .expect("kept")
            .pop()
            .expect("one");
        assert!(account.holds_content(b"a", &content));
        assert!(account.holds_content(b"b", &content));
        assert!(
            !account.holds_content(b"alone", &alone),
            "a file of one name is not read"
        );
    }

    /// cr-ecm20-2: hashing a wire resume's partial changes nothing — its
    /// mode, its name, the time it was last changed — for the source may
    /// send nothing after it. A file of mode 644 is hashed as it stands;
    /// for a source more private than it, it is not hashed at all, and
    /// every block will come into a fresh partial.
    #[cfg(unix)]
    #[tokio::test]
    async fn hashing_a_resume_partial_changes_nothing() {
        use crate::remote::transfer::sink::ResumeBaseline;
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        let before = std::fs::metadata(&at).unwrap();
        let unchanged = || {
            let now = std::fs::metadata(&at).unwrap();
            assert_eq!(now.mode() & 0o777, 0o644);
            assert_eq!(now.ino(), before.ino());
            assert_eq!(
                (now.ctime(), now.ctime_nsec()),
                (before.ctime(), before.ctime_nsec()),
                "nothing about it changed"
            );
        };
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o644), 1024)
                .await
                .unwrap();
        assert_eq!(hashes.len(), 5);
        assert!(
            matches!(baseline, ResumeBaseline::Hashed(_)),
            "{baseline:?}"
        );
        unchanged();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o600), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty());
        assert!(baseline.is_whole(), "{baseline:?}");
        unchanged();
        // cr-ecm22-4: a source of mode 0000 is more private still; one that
        // carries no mode — a Windows source — is not asked.
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty(), "0000 is a mode");
        assert!(baseline.is_whole(), "{baseline:?}");
        let (hashes, _) = compute_resume_block_hashes(&root, None, "r.bin", None, None, 1024)
            .await
            .unwrap();
        assert_eq!(hashes.len(), 5, "no mode to ask");
        unchanged();
    }

    /// cr-ecm25-3: a read that fails while a destination is hashed — on its
    /// second block — sends that file whole, and nothing ends: its unfinished
    /// hashes are dropped. The error ended the transfer.
    #[tokio::test]
    async fn a_read_that_fails_while_hashing_sends_the_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        HASH_READ_FAULTS.lock().unwrap().push((at.clone(), 1));
        let hashed =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024).await;
        HASH_READ_FAULTS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        let (hashes, baseline) = hashed.unwrap();
        assert!(hashes.is_empty(), "its unfinished hashes dropped");
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// Where `at` leads, as the hold resolves it.
    #[cfg(unix)]
    fn place_of(at: &Path) -> crate::copy::Place {
        crate::copy::resolve_destination(at, None)
            .unwrap()
            .place()
            .unwrap()
    }

    /// cr-ecm33-3: a resume whose destination's directory is gone by its
    /// hashing — the diff saw the file — justifies no write: it is sent
    /// `Unjustified`. Taken for a directory not made yet, it carried no
    /// place, and the hold wrote wherever its own resolution led.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_resume_whose_directory_is_gone_justifies_no_write() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "gone/r.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty());
        assert_eq!(
            baseline,
            crate::remote::transfer::sink::ResumeBaseline::Unjustified
        );
    }

    /// cr-ecm32-1: a resume whose comparison cannot look at where its name
    /// leads — a link through a file (`ENOTDIR`) — justifies no write: it is
    /// sent `Unjustified`, and fails at its hold. Sent as unknown, the hold
    /// looked for itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_look_that_fails_justifies_no_write() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("file.bin"), b"a file").unwrap();
        std::os::unix::fs::symlink("file.bin/inner", root.join("through.bin")).unwrap();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "through.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty());
        assert_eq!(
            baseline,
            crate::remote::transfer::sink::ResumeBaseline::Unjustified
        );
    }

    /// cr-ecm31-1: a hashing that fails part-way — a read on the second
    /// block, or the look after the last — sends the file whole with what
    /// it found, the file as it stood (the name itself being that file), for
    /// the hold to replace that and nothing else. Sent as unknown, the hold
    /// looked for itself, and a file come to the name meanwhile was
    /// replaced.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hashing_that_fails_part_way_keeps_what_it_found() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        for (name, block) in [("read.bin", 1), ("after.bin", usize::MAX)] {
            let at = root.join(name);
            std::fs::write(&at, vec![3u8; 5000]).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
            let found = crate::moved::Version::of(&std::fs::metadata(&at).unwrap());
            HASH_READ_FAULTS.lock().unwrap().push((at.clone(), block));
            let hashed =
                compute_resume_block_hashes(&root, None, name, None, Some(0o100600), 1024).await;
            HASH_READ_FAULTS
                .lock()
                .unwrap()
                .retain(|(path, _)| path != &at);
            let (hashes, baseline) = hashed.unwrap();
            assert!(hashes.is_empty(), "{name}");
            assert_eq!(
                baseline,
                crate::remote::transfer::sink::ResumeBaseline::WholeOf {
                    leaf: Some(found),
                    end: Some(found),
                    place: Some(place_of(&at)),
                },
                "{name}: what it found"
            );
        }
    }

    /// cr-ecm26-3: the look after a destination's hashes, failing, sends the
    /// file whole and nothing ends: the hashes cannot be verified. It ended
    /// the transfer, every other file with it.
    #[tokio::test]
    async fn a_failed_look_after_hashing_sends_the_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        HASH_READ_FAULTS
            .lock()
            .unwrap()
            .push((at.clone(), usize::MAX));
        let hashed =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024).await;
        HASH_READ_FAULTS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        let (hashes, baseline) = hashed.unwrap();
        assert!(hashes.is_empty(), "unverified hashes dropped");
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-ecm27-2: the first looks at a destination, failing, send the file
    /// whole and nothing ends — a folder on its way become a file
    /// (`ENOTDIR`), and the first look at the file opened. Each ended the
    /// transfer, every other file with it.
    #[tokio::test]
    async fn a_failed_first_look_sends_the_file_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("album"), b"a file now").unwrap();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "album/photo", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty(), "a folder become a file");
        assert!(baseline.is_whole(), "{baseline:?}");

        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        HASH_READ_FAULTS
            .lock()
            .unwrap()
            .push((at.clone(), usize::MAX - 1));
        let hashed =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024).await;
        HASH_READ_FAULTS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        let (hashes, baseline) = hashed.unwrap();
        assert!(hashes.is_empty(), "the opened file's look failed");
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-ecm28-5: a destination with a second name is not hashed for reuse:
    /// every block comes, into a fresh partial. Another name would read what
    /// the blocks write.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_destination_with_a_second_name_is_sent_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::hard_link(&at, root.join("alias")).unwrap();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty(), "two names: not reused");
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-ecm30-1: a whole-file resume decided by a look carries what that
    /// look found — the file as it stood, or nothing — for the hold to
    /// replace that and nothing else.
    #[cfg(unix)]
    #[tokio::test]
    async fn what_decided_a_whole_resume_goes_with_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("wide.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (_, baseline) =
            compute_resume_block_hashes(&root, None, "wide.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        let found = crate::moved::Version::of(&std::fs::metadata(&at).unwrap());
        assert_eq!(
            baseline,
            crate::remote::transfer::sink::ResumeBaseline::WholeOf {
                leaf: Some(found),
                end: Some(found),
                place: Some(place_of(&at)),
            },
            "the file as it stood"
        );
        let (_, baseline) =
            compute_resume_block_hashes(&root, None, "absent.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert_eq!(
            baseline,
            crate::remote::transfer::sink::ResumeBaseline::WholeOf {
                leaf: None,
                end: None,
                place: Some(place_of(&root.join("absent.bin"))),
            },
            "nothing"
        );
        // cr-ecm31-2: a link to nothing: the link itself, and nothing at
        // its end.
        let linked = root.join("linked.bin");
        std::os::unix::fs::symlink("nowhere.bin", &linked).unwrap();
        let (_, baseline) =
            compute_resume_block_hashes(&root, None, "linked.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert_eq!(
            baseline,
            crate::remote::transfer::sink::ResumeBaseline::WholeOf {
                leaf: Some(crate::moved::Version::of(
                    &std::fs::symlink_metadata(&linked).unwrap()
                )),
                end: None,
                place: Some(place_of(&linked)),
            },
            "the link, and nothing at its end"
        );
    }

    /// cr-ecm29-4: the checksum comparison's open of a destination does not
    /// wait on a FIFO there — put in a same-size file's place after the
    /// diff's look — and finds no checksum in it: the file is sent. Opened
    /// to be read, it waited for a writer, and the transfer with it.
    #[cfg(unix)]
    #[test]
    fn the_checksum_comparison_does_not_wait_on_a_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("r.bin");
        let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
        let (done, waited) = std::sync::mpsc::channel();
        {
            let at = at.clone();
            std::thread::spawn(move || {
                let abort = std::sync::atomic::AtomicBool::new(false);
                let _ = done.send(hash_file_abortable(&at, &abort).is_err());
            });
        }
        let Ok(refused) = waited.recv_timeout(std::time::Duration::from_secs(20)) else {
            // A writer lets the waiting open go, so the test can end.
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the checksum's open waited on the FIFO");
        };
        assert!(refused, "a FIFO has no checksum");
    }

    /// cr-ecm28-1: a FIFO put in a destination's place after the hashing's
    /// look does not hold the hashing: it is opened without waiting, found
    /// no regular file, and the file comes whole. Opened to be read, it
    /// waited for a writer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_put_in_a_hashed_files_place_does_not_hold_the_hashing() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        {
            let at = at.clone();
            AFTER_THE_HASHED_LOOK_HOOKS.lock().unwrap().push((
                at.clone(),
                Arc::new(move |_: &Path| {
                    std::fs::remove_file(&at).unwrap();
                    let name = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
                    // SAFETY: `name` is a NUL-terminated path that outlives the call.
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);
                }),
            ));
        }
        let hashed = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024),
        )
        .await;
        AFTER_THE_HASHED_LOOK_HOOKS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        let Ok(hashed) = hashed else {
            // A writer lets the waiting open go, so the test can end.
            let _ = std::fs::OpenOptions::new().write(true).open(&at);
            panic!("the hashing waited on the FIFO");
        };
        let (hashes, baseline) = hashed.unwrap();
        assert!(hashes.is_empty());
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-ecm24-4: a destination this run cannot read is sent whole and the
    /// transfer goes on — one whose mode says it is not reused (0004, for a
    /// 0600 source), and one that would be (its own, 0200) but cannot be
    /// read. Opened to be hashed first, each ended the transfer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_destination_this_run_cannot_read_is_sent_whole() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        for (name, mode) in [("others.bin", 0o004), ("own.bin", 0o200)] {
            let at = root.join(name);
            std::fs::write(&at, vec![3u8; 5000]).unwrap();
            if std::fs::metadata(&at).unwrap().uid() == 0 {
                // Root reads any file: nothing to show.
                return;
            }
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
            let (hashes, baseline) =
                compute_resume_block_hashes(&root, None, name, None, Some(0o100600), 1024)
                    .await
                    .unwrap_or_else(|error| panic!("{name}: {error:#}"));
            assert!(hashes.is_empty(), "{name}");
            assert!(baseline.is_whole(), "{name}: {baseline:?}");
        }
    }

    /// cr-ecm23-4: a wire resume reuses only a file this run's user owns —
    /// a run as root too: a file another owns is not hashed, and every block
    /// comes into a fresh partial. Root reused any file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wire_resume_reuses_only_a_file_this_run_owns() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 5000]).unwrap();
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).unwrap();
        if std::fs::metadata(&at).unwrap().uid() == 0 {
            // Run as root, the file is root's own: nothing to model.
            return;
        }
        let (hashes, _) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024)
                .await
                .unwrap();
        assert_eq!(hashes.len(), 5, "its own: reused");
        crate::copy::RUN_AS.lock().unwrap().push((at.clone(), 0));
        let hashed =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o100600), 1024).await;
        crate::copy::RUN_AS
            .lock()
            .unwrap()
            .retain(|(path, _)| path != &at);
        let (hashes, baseline) = hashed.unwrap();
        assert!(hashes.is_empty(), "another's, to a run as root");
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-ecm23-5: a source's mode is known by the mode its header carries —
    /// a Unix file of mode 0000 included, its type bits sent with it — and a
    /// header that carries none has none, its Windows metadata dropped or
    /// not. Told by the Windows metadata alone, a Windows source without it
    /// counted as mode 0000, and every block was sent again.
    #[test]
    fn a_source_mode_is_known_by_the_mode_its_header_carries() {
        let header = |permissions: u32, windows: bool| FileHeader {
            relative_path: "r.bin".to_string(),
            permissions,
            windows_metadata: windows.then(Default::default),
            ..Default::default()
        };
        assert_eq!(wire_source_mode(&header(0o100644, false)), Some(0o100644));
        assert_eq!(
            wire_source_mode(&header(0o100000, false)),
            Some(0o100000),
            "a Unix file of mode 0000"
        );
        assert_eq!(
            wire_source_mode(&header(0, false)),
            None,
            "a Windows source, its metadata dropped"
        );
        assert_eq!(wire_source_mode(&header(0, true)), None, "a Windows source");
    }

    /// cr-ecm22-5: a resume record the source closes failed on the control
    /// lane goes to the sink as that, so it lets go of the partial it holds.
    /// It was reported failed here, and the sink never told.
    #[tokio::test]
    async fn a_failed_close_on_the_control_lane_reaches_the_sink() {
        struct Fails(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait::async_trait]
        impl TransferSink for Fails {
            async fn write_payload(
                &self,
                _payload: PreparedPayload,
            ) -> Result<crate::remote::transfer::SinkOutcome> {
                Ok(crate::remote::transfer::SinkOutcome::default())
            }
            async fn fail_resume_record(
                &self,
                path: &crate::entry_name::EntryName,
                reason: &str,
            ) -> Result<crate::remote::transfer::SinkOutcome> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(crate::remote::transfer::SinkOutcome::failed(path, reason))
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let (mut peer, mut transport) = super::transport::in_process_pair();
        peer.send(frame(Frame::BlockComplete(
            crate::generated::BlockTransferComplete {
                relative_path: "r.bin".to_string(),
                total_bytes: 8,
                windows_metadata: None,
                ok: false,
                reason: "source: read error".to_string(),
                raw_relative_path: None,
            },
        )))
        .await
        .unwrap();
        let sink = Fails(std::sync::atomic::AtomicUsize::new(0), PathBuf::new());
        let header = FileHeader {
            relative_path: "r.bin".to_string(),
            size: 8,
            ..Default::default()
        };
        let outcome = receive_block_record(
            &mut transport,
            &sink,
            &header,
            crate::generated::BlockTransfer {
                relative_path: "r.bin".to_string(),
                offset: 0,
                content: b"1234".to_vec(),
                raw_relative_path: None,
            },
        )
        .await
        .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(sink.0.load(Ordering::SeqCst), 1, "the sink is told");
    }

    /// cr-ecm23-6: a resume record the source closes failed before its
    /// first block goes to the sink as that, so it lets go of what it noted
    /// for the file. It was reported failed here, and the sink never told.
    #[tokio::test]
    async fn a_failed_close_with_no_block_reaches_the_sink() {
        struct Fails(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait::async_trait]
        impl TransferSink for Fails {
            async fn write_payload(
                &self,
                _payload: PreparedPayload,
            ) -> Result<crate::remote::transfer::SinkOutcome> {
                Ok(crate::remote::transfer::SinkOutcome::default())
            }
            async fn fail_resume_record(
                &self,
                path: &crate::entry_name::EntryName,
                reason: &str,
            ) -> Result<crate::remote::transfer::SinkOutcome> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(crate::remote::transfer::SinkOutcome::failed(path, reason))
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let sink = Fails(std::sync::atomic::AtomicUsize::new(0), PathBuf::new());
        let header = FileHeader {
            relative_path: "r.bin".to_string(),
            size: 8,
            ..Default::default()
        };
        let outcome = close_zero_block_record(
            &sink,
            &header,
            &crate::generated::BlockTransferComplete {
                relative_path: "r.bin".to_string(),
                total_bytes: 8,
                windows_metadata: None,
                ok: false,
                reason: "source: cannot open".to_string(),
                raw_relative_path: None,
            },
        )
        .await
        .unwrap();
        assert!(outcome.file_failed("r.bin"), "{outcome:?}");
        assert_eq!(sink.0.load(Ordering::SeqCst), 1, "the sink is told");
    }

    /// cr-ecm25-6: a file the source skips on the control lane closes its
    /// need and goes to the sink, to forget what it noted for it. Settled in
    /// the ledger alone, the sink kept the file's baseline.
    #[test]
    fn a_skip_on_the_control_lane_reaches_the_sink() {
        struct Forgets(std::sync::atomic::AtomicUsize, PathBuf);
        #[async_trait::async_trait]
        impl TransferSink for Forgets {
            async fn write_payload(
                &self,
                _payload: PreparedPayload,
            ) -> Result<crate::remote::transfer::SinkOutcome> {
                Ok(crate::remote::transfer::SinkOutcome::default())
            }
            fn forget_resume(&self, _path: &crate::entry_name::EntryName) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn root(&self) -> &Path {
                &self.1
            }
        }
        let ledger: need_ledger::SharedNeedLedger = Arc::default();
        ledger.lock().unwrap().grant(
            FileHeader {
                relative_path: "r.bin".to_string(),
                size: 8,
                ..Default::default()
            },
            true,
        );
        let sink = Forgets(std::sync::atomic::AtomicUsize::new(0), PathBuf::new());
        close_skipped_record(&sink, &ledger, &EntryName::from("r.bin")).unwrap();
        assert_eq!(sink.0.load(Ordering::SeqCst), 1, "the sink forgets");
        assert!(
            close_skipped_record(&sink, &ledger, &EntryName::from("r.bin")).is_err(),
            "a second skip is a violation"
        );
    }

    /// cr-ecm21-2: a block written once it was hashed — as many bytes, the
    /// time put back — leaves no hash sent: the hashes were paired with the
    /// version the file had after, the writer found it unchanged, and the
    /// source skipped the block.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_partial_written_while_it_is_hashed_is_sent_whole() {
        use crate::remote::transfer::sink::ResumeBaseline;
        use std::os::unix::fs::FileExt as _;
        struct Unhooked(PathBuf);
        impl Drop for Unhooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = BETWEEN_HASHED_BLOCKS_HOOKS.lock() {
                    hooks.retain(|(at, _)| at != &self.0);
                }
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let at = root.join("r.bin");
        std::fs::write(&at, vec![3u8; 3072]).unwrap();
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o644), 1024)
                .await
                .unwrap();
        assert_eq!(hashes.len(), 3);
        assert!(matches!(baseline, ResumeBaseline::Hashed(_)));
        let _unhooked = {
            let target = at.clone();
            let written = std::sync::atomic::AtomicBool::new(false);
            BETWEEN_HASHED_BLOCKS_HOOKS.lock().unwrap().push((
                at.clone(),
                Arc::new(move |_: &Path| {
                    if !written.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let was = std::fs::metadata(&target).unwrap().modified().unwrap();
                        let file = std::fs::OpenOptions::new()
                            .write(true)
                            .open(&target)
                            .unwrap();
                        file.write_at(&[9u8; 16], 0).unwrap();
                        std::fs::set_times(&target, std::fs::FileTimes::new().set_modified(was))
                            .unwrap();
                    }
                }),
            ));
            Unhooked(at.clone())
        };
        let (hashes, baseline) =
            compute_resume_block_hashes(&root, None, "r.bin", None, Some(0o644), 1024)
                .await
                .unwrap();
        assert!(hashes.is_empty(), "{} hashes", hashes.len());
        assert!(baseline.is_whole(), "{baseline:?}");
    }

    /// cr-uv8-1: and it reads only the file it SAW. Another file put at a
    /// name between the walk's look and its read — of the same bytes and
    /// time — or the file rewritten there, as many bytes, its time put
    /// back, is not what the look saw: nothing of what it holds is
    /// recorded for that name, and its later names stay.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_moves_walk_reads_only_the_file_it_saw() {
        use crate::remote::transfer::source::{FsTransferSource, BEFORE_A_CONTENT_IS_OPENED_HOOKS};
        struct Unhooked(Vec<PathBuf>);
        impl Drop for Unhooked {
            fn drop(&mut self) {
                if let Ok(mut hooks) = BEFORE_A_CONTENT_IS_OPENED_HOOKS.lock() {
                    hooks.retain(|(at, _)| !self.0.contains(at));
                }
            }
        }
        let mtime_of = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().unwrap();
        let root = top.join("src");
        std::fs::create_dir_all(&root).unwrap();
        for name in ["swapped", "rewritten"] {
            std::fs::write(root.join(name), b"one file").unwrap();
            std::fs::hard_link(root.join(name), root.join(format!("{name}.link"))).unwrap();
        }
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _unhooked = {
            let (swapped, rewritten) = (root.join("swapped"), root.join("rewritten"));
            let scratch = top.join("somebody else's");
            let mut hooks = BEFORE_A_CONTENT_IS_OPENED_HOOKS.lock().unwrap();
            let once = Arc::clone(&fired);
            hooks.push((
                swapped.clone(),
                Arc::new(move |at: &Path| {
                    std::fs::write(&scratch, b"one file").unwrap();
                    std::fs::set_times(
                        &scratch,
                        std::fs::FileTimes::new().set_modified(mtime_of(at)),
                    )
                    .unwrap();
                    std::fs::rename(&scratch, at).unwrap();
                    once.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            ));
            let once = Arc::clone(&fired);
            hooks.push((
                rewritten.clone(),
                Arc::new(move |at: &Path| {
                    let was = mtime_of(at);
                    std::fs::write(at, b"two file").unwrap();
                    std::fs::set_times(at, std::fs::FileTimes::new().set_modified(was)).unwrap();
                    once.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }),
            ));
            Unhooked(vec![swapped, rewritten])
        };
        let source = FsTransferSource::new(root.clone());
        let (mut headers, mut scan) = source.scan_seeing(None, Arc::default(), true);
        let mut listed = Vec::new();
        while let Some(header) = headers.recv().await {
            listed.push(crate::moved::name_key(own_name(&header)));
        }
        scan.finish().await.expect("the walk");
        drop(_unhooked);
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 2);
        let account = scan.sightings().expect("recorded").account(&root, &listed);
        let ticket = crate::moved::keep(account);
        crate::moved::confirm(&ticket, &[]);
        let account = crate::moved::held(&[ticket])
            .expect("kept")
            .pop()
            .expect("one");
        for name in ["swapped", "rewritten"] {
            for held in [b"one file", b"two file"] {
                assert!(
                    !account.holds_content(name.as_bytes(), blake3::hash(held).as_bytes()),
                    "{name}"
                );
            }
        }
    }

    /// cr-uv6-4: what a walk saw is that SCAN's. Two scans of one source
    /// — a source the caller shares between sessions — each keep their
    /// own record: the first walk's account holds a file as the first walk
    /// saw it, after a second walk saw it changed. They were kept on the
    /// source, and the second walk cleared the first one's record and
    /// wrote its own over it — one move's account then held a file as
    /// another walk had seen it. A scan not asked to record keeps nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn two_scans_of_one_source_keep_their_own_record() {
        use crate::moved::Version;
        use crate::remote::transfer::source::FsTransferSource;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f"), b"first").unwrap();
        let source: Arc<dyn TransferSource> = Arc::new(FsTransferSource::new(root.clone()));
        let walk = |source: Arc<dyn TransferSource>| async move {
            let (mut headers, mut scan) = source.scan_seeing(None, Arc::default(), true);
            let mut listed = Vec::new();
            while let Some(header) = headers.recv().await {
                listed.push(crate::moved::name_key(own_name(&header)));
            }
            scan.finish().await.expect("the walk");
            (scan.sightings().expect("recorded"), listed)
        };
        let now = || Version::of(&std::fs::symlink_metadata(root.join("f")).unwrap());
        let held = |account: crate::moved::Account| {
            let ticket = crate::moved::keep(account);
            crate::moved::confirm(&ticket, &[]);
            crate::moved::held(&[ticket])
                .expect("kept")
                .pop()
                .expect("one")
        };

        let (first, first_listed) = walk(Arc::clone(&source)).await;
        let as_first_saw = now();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        std::fs::write(root.join("f"), b"second, and longer").unwrap();
        let (second, second_listed) = walk(Arc::clone(&source)).await;
        let as_second_saw = now();
        assert_ne!(as_first_saw, as_second_saw);

        let first = held(first.account(&root, &first_listed));
        assert!(first.holds(b"f", &as_first_saw), "the first walk's own");
        assert!(!first.holds(b"f", &as_second_saw), "not the second walk's");
        let second = held(second.account(&root, &second_listed));
        assert!(second.holds(b"f", &as_second_saw));
        assert!(!second.holds(b"f", &as_first_saw));

        // A plain scan records nothing.
        let (mut headers, mut scan) = source.scan(None, Arc::default());
        while headers.recv().await.is_some() {}
        scan.finish().await.expect("the walk");
        assert!(scan.sightings().is_none());
    }

    /// cr-uv6-4: a scan asked to record what it sees asks it of the
    /// source beneath each wrapper a session puts round it — the filter,
    /// the checksum, the one that drops Windows metadata — and the record
    /// comes back through them. A wrapper that scanned its inner source
    /// the plain way left a move with no account, and it removed nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn every_wrapper_passes_the_request_to_record_on() {
        use crate::remote::transfer::source::{
            ChecksummingSource, FilteredSource, FsTransferSource, WindowsMetadataDroppingSource,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("src");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f"), b"one file").unwrap();
        let disk = || -> Arc<dyn TransferSource> { Arc::new(FsTransferSource::new(root.clone())) };
        let wrapped: [(&str, Arc<dyn TransferSource>); 4] = [
            (
                "filtered",
                Arc::new(FilteredSource::new(
                    disk(),
                    crate::fs_enum::FileFilter::default(),
                )),
            ),
            ("checksumming", Arc::new(ChecksummingSource::new(disk()))),
            (
                "dropping Windows metadata",
                Arc::new(WindowsMetadataDroppingSource::new(disk())),
            ),
            (
                "all three",
                Arc::new(WindowsMetadataDroppingSource::new(Arc::new(
                    ChecksummingSource::new(Arc::new(FilteredSource::new(
                        disk(),
                        crate::fs_enum::FileFilter::default(),
                    ))),
                ))),
            ),
        ];
        let now = crate::moved::Version::of(&std::fs::symlink_metadata(root.join("f")).unwrap());
        for (what, source) in wrapped {
            let (mut headers, mut scan) = source.scan_seeing(None, Arc::default(), true);
            let mut listed = Vec::new();
            while let Some(header) = headers.recv().await {
                listed.push(crate::moved::name_key(own_name(&header)));
            }
            scan.finish().await.expect("the walk");
            let sightings = scan
                .sightings()
                .unwrap_or_else(|| panic!("{what}: no record"));
            let ticket = crate::moved::keep(sightings.account(&root, &listed));
            crate::moved::confirm(&ticket, &[]);
            let account = crate::moved::held(&[ticket])
                .expect("kept")
                .pop()
                .expect("one");
            assert!(account.holds(b"f", &now), "{what}");
        }
    }

    /// cr-uv4-1, cr-uv5-4: what a destination's summary says did not land
    /// — ONE identity for each failed path: its bytes where the summary
    /// gives them at its place, its text otherwise — and nothing at all
    /// when the summary cannot say: its list cut short, or shorter than
    /// its count of failures.
    #[test]
    fn what_did_not_land_is_one_identity_a_failed_path_or_nothing() {
        // `a.txt` failed; and the name that is not text, shown as the
        // text of ANOTHER file, which landed.
        let summary = TransferSummary {
            files_failed: 2,
            failed_paths: vec!["a.txt".into(), "dup\u{fffd}".into()],
            failed_paths_raw: vec![Vec::new(), b"dup\xff".to_vec()],
            ..TransferSummary::default()
        };
        assert_eq!(
            not_landed(&summary),
            Some(vec![b"a.txt".to_vec(), b"dup\xff".to_vec()]),
            "the file whose name IS that text is not struck"
        );
        // The other way round: the name that is text was the one refused,
        // and is given by its own bytes.
        let refused = TransferSummary {
            files_failed: 1,
            failed_paths: vec!["dup\u{fffd}".into()],
            failed_paths_raw: vec!["dup\u{fffd}".as_bytes().to_vec()],
            ..TransferSummary::default()
        };
        assert_eq!(
            not_landed(&refused),
            Some(vec!["dup\u{fffd}".as_bytes().to_vec()])
        );
        // Every name text: no list of bytes at all.
        let plain = TransferSummary {
            files_failed: 1,
            failed_paths: vec!["a.txt".into()],
            ..TransferSummary::default()
        };
        assert_eq!(not_landed(&plain), Some(vec![b"a.txt".to_vec()]));
        assert_eq!(not_landed(&TransferSummary::default()), Some(Vec::new()));
        // A list that is not whole says nothing.
        assert_eq!(
            not_landed(&TransferSummary {
                failed_paths_truncated: true,
                ..summary.clone()
            }),
            None
        );
        // Two names of one text that both failed are one entry: the
        // count says two, and the list cannot say which of them it is.
        assert_eq!(
            not_landed(&TransferSummary {
                files_failed: 2,
                ..refused
            }),
            None
        );
        // Failures counted and not named at all.
        assert_eq!(
            not_landed(&TransferSummary {
                files_failed: 3,
                ..TransferSummary::default()
            }),
            None
        );
    }
}
